//! The connection to the printer: its own MQTT, over TLS, signed in with the access code.
//!
//! **What is trusted.** The printer shows a certificate that no public authority issued for
//! its address, so the usual check can't pass. Instead:
//! - the handshake's signature is always checked against the certificate, so whoever answers
//!   holds that certificate's key;
//! - with a fingerprint to expect (typed into the settings, or remembered from the last time
//!   the access code was accepted), only that certificate is taken, and the access code is not
//!   sent to anything else;
//! - with none, on the very first connection, the certificate shown is taken as it is. As soon
//!   as the printer accepts the access code, that certificate is the one to expect: every
//!   reconnect in the same run checks against it, and `lib.rs` remembers it for the next run.
//!
//! Whether Bambu Lab issued the certificate, and whether it names this printer's serial
//! number, is not checked.
//!
//! Real network I/O lives only here. `lib.rs` sees [`LinkEvent`]s.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rumqttc::{
    AsyncClient, ConnectReturnCode, ConnectionError, Event, MqttOptions, Packet, QoS, StateError,
    TlsConfiguration, Transport,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::settings::Settings;

/// The largest message taken from the printer. A whole status is a few tens of kilobytes; a
/// bigger message drops the connection, since the MQTT library can't skip one.
pub const MOST_MESSAGE: usize = 256 * 1024;

/// Asks the printer for its whole status. Printers that only send what changed need it once
/// per connection; it changes nothing on the printer.
const PUSHALL: &str = r#"{"pushing":{"sequence_id":"0","command":"pushall"}}"#;

/// How long to wait before connecting again.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// After the first failure, doubled after each one that follows soon.
    pub first: Duration,
    /// The longest wait, and the wait after a refusal that trying again can't fix.
    pub longest: Duration,
    /// How long a connection has to hold for the wait to go back to `first`.
    pub steady: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(1),
            longest: Duration::from_secs(60),
            steady: Duration::from_secs(30),
        }
    }
}

/// Why there is no connection, in words for the extension's card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Down {
    Unreachable(String),
    WrongCode,
    /// The printer showed another certificate than expected: this one's fingerprint.
    WrongCertificate(String),
    TooBig(usize),
}

impl fmt::Display for Down {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Down::Unreachable(error) => write!(
                f,
                "the printer cannot be reached ({error}); check its address, and that its access code is still the one in the settings"
            ),
            Down::WrongCode => f.write_str(
                "the printer rejected the access code; enter the code that its screen shows",
            ),
            Down::WrongCertificate(shown) => write!(
                f,
                "the printer's address answered with a different certificate than expected, so the access code was not sent. If the printer was reset or replaced, enter the new certificate's fingerprint in the settings to trust it: {shown}"
            ),
            Down::TooBig(size) => write!(
                f,
                "the printer sent a message of {size} bytes, over the {MOST_MESSAGE} this takes"
            ),
        }
    }
}

#[derive(Debug)]
pub enum LinkEvent {
    /// The access code was accepted, by a printer showing the certificate with this fingerprint.
    /// From now on it is the only one taken.
    Connected {
        certificate: Option<String>,
    },
    /// A message on the printer's report topic.
    Report(Vec<u8>),
    Down(Down),
}

/// A certificate's fingerprint: SHA-256 of its DER, as lowercase hex.
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The certificate to expect, and what the last handshake showed. Shared by the verifier and
/// the connection task, so a certificate learned on one connection holds for every later one.
#[derive(Debug, Default)]
struct Trust {
    /// The only certificate taken, when there is one.
    expect: Option<String>,
    /// The certificate the last handshake showed.
    shown: Option<String>,
    /// The last handshake was refused for showing another certificate than `expect`.
    refused: bool,
}

impl Trust {
    /// The printer accepted the access code on this connection: the certificate it showed is
    /// the one to expect from now on, unless one is expected already. Returns that certificate.
    fn accepted(&mut self) -> Option<String> {
        if self.expect.is_none() {
            self.expect.clone_from(&self.shown);
        }
        self.shown.clone()
    }
}

#[derive(Debug)]
struct Pinned {
    provider: Arc<rustls::crypto::CryptoProvider>,
    trust: Arc<Mutex<Trust>>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let print = fingerprint(end_entity.as_ref());
        let mut trust = self.trust.lock().expect("not poisoned");
        let refused = trust.expect.as_ref().is_some_and(|expect| *expect != print);
        trust.shown = Some(print);
        trust.refused = refused;
        if refused {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        signed_by(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        signed_by(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Checks that `dss` signs `message` with the public key in `cert`.
///
/// rustls's own `verify_tls12_signature` reads the certificate with webpki, which takes only
/// X.509 version 3, and the printers show a version 1 certificate (`UnsupportedCertVersion`).
/// Only the public key is needed here, so it is read from the certificate directly.
fn signed_by(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &rustls::DigitallySignedStruct,
    algorithms: &rustls::crypto::WebPkiSupportedAlgorithms,
) -> Result<HandshakeSignatureValid, rustls::Error> {
    let (key_algorithm, key) = public_key(cert.as_ref()).ok_or(
        rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding),
    )?;
    let candidates = algorithms
        .mapping
        .iter()
        .find(|(scheme, _)| *scheme == dss.scheme)
        .map(|(_, candidates)| *candidates)
        .ok_or(rustls::Error::PeerMisbehaved(
            rustls::PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme,
        ))?;
    let signed = candidates.iter().any(|algorithm| {
        algorithm.public_key_alg_id().as_ref() == key_algorithm
            && algorithm
                .verify_signature(key, message, dss.signature())
                .is_ok()
    });
    if signed {
        Ok(HandshakeSignatureValid::assertion())
    } else {
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::BadSignature,
        ))
    }
}

/// One DER element: its tag, its contents, and what follows it.
fn element(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let (bytes, rest) = rest.split_at(count);
        let length = bytes
            .iter()
            .fold(0usize, |length, byte| (length << 8) | usize::from(*byte));
        (length, rest)
    };
    (rest.len() >= length).then(|| (tag, &rest[..length], &rest[length..]))
}

/// A certificate's public key, of any X.509 version: the contents of its algorithm identifier
/// and the key's bits.
fn public_key(cert: &[u8]) -> Option<(&[u8], &[u8])> {
    const SEQUENCE: u8 = 0x30;
    let (SEQUENCE, certificate, _) = element(cert)? else {
        return None;
    };
    let (SEQUENCE, mut fields, _) = element(certificate)? else {
        return None;
    };
    // `[0] version`, left out in a version 1 certificate.
    if let Some((0xa0, _, rest)) = element(fields) {
        fields = rest;
    }
    // The serial number, signature algorithm, issuer, validity and subject.
    for _ in 0..5 {
        fields = element(fields)?.2;
    }
    let (SEQUENCE, key_info, _) = element(fields)? else {
        return None;
    };
    let (SEQUENCE, algorithm, rest) = element(key_info)? else {
        return None;
    };
    let (0x03, [0, key @ ..], _) = element(rest)? else {
        return None;
    };
    Some((algorithm, key))
}

/// TLS 1.2 only: the public client for these printers notes a firmware that never answers a
/// TLS 1.3 hello.
fn tls(trust: Arc<Mutex<Trust>>) -> Result<rustls::ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(Pinned {
        provider: Arc::clone(&provider),
        trust,
    });
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS12])
        .map_err(|error| error.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

/// Handle to the background MQTT connection, used to publish commands and stop the task.
pub struct Link {
    client: AsyncClient,
    request_topic: String,
    sequence: AtomicU64,
    task: tokio::task::JoinHandle<()>,
}

impl Link {
    /// Publishes one command payload to `device/<serial>/request`.
    pub async fn publish(&self, payload: String) -> Result<(), String> {
        self.client
            .publish(self.request_topic.as_str(), QoS::AtMostOnce, false, payload)
            .await
            .map_err(|error| error.to_string())
    }

    /// The next `sequence_id` for a command (0 is reserved for `pushall`).
    pub fn next_sequence(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed)
    }

    /// Stops the background connection task.
    pub fn abort(&self) {
        self.task.abort();
    }
}

/// Connects and keeps connecting, in the background, until the receiver is dropped or the task
/// is aborted. `expect` is the only certificate taken, by fingerprint, when there is one; with
/// none, the first one the printer accepts the access code behind is expected from then on.
pub fn connect(
    settings: &Settings,
    expect: Option<String>,
    timing: Timing,
) -> Result<(mpsc::Receiver<LinkEvent>, Link), String> {
    let trust = Arc::new(Mutex::new(Trust {
        expect,
        ..Trust::default()
    }));
    let client_id = client_id();
    let mut options = MqttOptions::new(client_id, settings.host.clone(), settings.port);
    options.set_keep_alive(Duration::from_secs(30));
    options.set_max_packet_size(MOST_MESSAGE, 4096);
    options.set_credentials("bblp", settings.access_code.expose());
    let config = tls(Arc::clone(&trust))?;
    options.set_transport(Transport::tls_with_config(TlsConfiguration::Rustls(
        Arc::new(config),
    )));
    let report = format!("device/{}/report", settings.serial);
    let request = format!("device/{}/request", settings.serial);

    let (client, mut event_loop) = AsyncClient::new(options, 16);
    let sender = client.clone();
    let request_topic = request.clone();
    let (tx, rx) = mpsc::channel(64);
    let handle = tokio::spawn(async move {
        let mut connected_at: Option<Instant> = None;
        let mut retry: Option<Duration> = None;
        loop {
            let event = match event_loop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    connected_at = Some(Instant::now());
                    // The `try_` forms: only this task empties the request queue, so it can't
                    // wait on it. Both go out on the next polls.
                    let asked = client
                        .try_subscribe(report.as_str(), QoS::AtMostOnce)
                        .and_then(|()| {
                            client.try_publish(request.as_str(), QoS::AtMostOnce, false, PUSHALL)
                        });
                    if let Err(error) = asked {
                        tracing::warn!(%error, "could not ask the printer for its status");
                    }
                    // Learned here, before anything else can happen: the next handshake, after a
                    // drop, already checks against it.
                    let certificate = trust.lock().expect("not poisoned").accepted();
                    LinkEvent::Connected { certificate }
                }
                Ok(Event::Incoming(Packet::Publish(publish))) if publish.topic == report => {
                    LinkEvent::Report(publish.payload.to_vec())
                }
                Ok(_) => continue,
                Err(error) => {
                    let down = why(&error, &trust);
                    let steady = connected_at
                        .take()
                        .is_some_and(|since| since.elapsed() >= timing.steady);
                    let pause = match (&down, retry) {
                        (Down::WrongCode | Down::WrongCertificate(_), _) => timing.longest,
                        (_, Some(last)) if !steady => (last * 2).min(timing.longest),
                        _ => timing.first,
                    };
                    retry = Some(pause);
                    tracing::warn!(retry_in = ?pause, "no connection to the printer: {down}");
                    if tx.send(LinkEvent::Down(down)).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(pause).await;
                    continue;
                }
            };
            if tx.send(event).await.is_err() {
                return; // the protocol stopped
            }
        }
    });
    let link = Link {
        client: sender,
        request_topic,
        sequence: AtomicU64::new(1),
        task: handle,
    };
    Ok((rx, link))
}

/// A client id of its own for this run. The printer drops a connection when another signs in
/// with the same id, so a process id, which two homes can share, isn't enough. 22 characters:
/// MQTT 3.1.1 only promises 23.
pub(crate) fn client_id() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        // Not expected; the time still tells two homes apart far better than a process id.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        bytes = (nanos as u64 ^ u64::from(std::process::id())).to_le_bytes();
    }
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("irori-{hex}")
}

fn why(error: &ConnectionError, trust: &Mutex<Trust>) -> Down {
    let mut trust = trust.lock().expect("not poisoned");
    if std::mem::take(&mut trust.refused) {
        return Down::WrongCertificate(trust.shown.clone().unwrap_or_default());
    }
    match error {
        ConnectionError::ConnectionRefused(
            ConnectReturnCode::BadUserNamePassword | ConnectReturnCode::NotAuthorized,
        ) => Down::WrongCode,
        ConnectionError::MqttState(StateError::Deserialization(
            rumqttc::mqttbytes::Error::PayloadSizeLimitExceeded(size),
        )) => Down::TooBig(*size),
        other => Down::Unreachable(other.to_string()),
    }
}
