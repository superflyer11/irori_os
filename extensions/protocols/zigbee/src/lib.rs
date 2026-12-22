//! Zigbee devices, through a Zigbee2MQTT instance this extension installs and manages itself
//! (`docs/specs/protocols.md` §11 — HA discovery, and everything about how Z2M itself is set
//! up, is entirely this protocol's own business).
//!
//! On start: provision Node.js and Zigbee2MQTT if they aren't already there (`provision`), write
//! Zigbee2MQTT's `configuration.yaml` (`config`), start an embedded broker purely for Zigbee2MQTT
//! to publish into (`broker`), and spawn Zigbee2MQTT itself (`supervisor`). From there this
//! extension is its own MQTT client to that broker, consuming HA Discovery exactly like
//! `irori-protocol-mqtt` does against a real one — the describe/apply/route shape below
//! deliberately mirrors that crate's `lib.rs`; the two could share a run loop in
//! `irori-ha-discovery` if a third protocol ever needed the same shape, but weren't factored out
//! for two, to avoid guessing at an abstraction neither has proven yet.
//!
//! If Zigbee2MQTT's own process exits, `run` returns an error — the same as any other crash —
//! so the core's own restart-with-backoff (`docs/specs/protocols.md` §3) is what brings it back,
//! rather than a second retry loop duplicating that logic inside this extension.

mod broker;
mod config;
mod network;
mod provision;
pub mod settings;
mod supervisor;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use irori_ha_discovery::discovery::{AvailabilityTopic, EntityTopics};
use irori_ha_discovery::{bridge, discovery, map, state, topic};
use irori_protocol::{
    AvailabilityTarget, Health, IncomingAction, IncomingCall, IncomingUnpair, Protocol,
    ProtocolContext, ProtocolError, ServiceError,
};
use irori_types::{Availability, State, StateReport, UniqueId};

use crate::broker::{BrokerEvent, Connectivity, Message, Publisher};
use crate::settings::Settings;

/// Zigbee2MQTT's own base topic — fixed, not a setting: there's no reason for a Zigbee2MQTT this
/// extension installs itself to use anything but its own default.
const BASE_TOPIC: &str = "zigbee2mqtt";
/// HA Discovery's own default prefix, same reasoning.
const DISCOVERY_PREFIX: &str = "homeassistant";
/// Zigbee2MQTT's own state directory — its `configuration.yaml`, and the database holding the
/// network key and every device it has paired.
///
/// Under `IRORI_EXTENSION_DATA` (`docs/specs/protocols.md` §5), never inside this package's own
/// directory: uninstalling deletes the package whole, and putting the network's identity there
/// would mean an uninstall — which is also how an upgrade happens today — silently strands every
/// paired device and makes them all need re-pairing by hand. Falls back to the working directory
/// only for a host too old to set it, where the old behaviour is still better than refusing to
/// start.
fn data_dir() -> std::path::PathBuf {
    match std::env::var_os("IRORI_EXTENSION_DATA") {
        Some(given) => std::path::PathBuf::from(given).join("z2m-data"),
        None => std::path::PathBuf::from("z2m-data"),
    }
}
/// The action that opens the network to new devices (`irori-extension.toml`).
const PERMIT_JOIN: &str = "permit_join";
/// The action that asks every router who it hears, on the network map (`irori-extension.toml`).
const SCAN_NETWORK: &str = "scan_network";
/// How long a scan is given to answer before another may be asked for. Zigbee2MQTT asks each
/// router in turn, and a sleepy mesh of a hundred devices takes a couple of minutes.
const SCAN_LONGEST: Duration = Duration::from_secs(300);
/// The first scan, once Zigbee2MQTT is up: long enough for routers to have found their
/// neighbours again after a restart.
const FIRST_SCAN: Duration = Duration::from_secs(60);
/// Scans after that. A scan is busy on the radio, and links change slowly.
const SCAN_EVERY: Duration = Duration::from_secs(6 * 3600);
/// How long that action opens the network for, in seconds. The manifest says the same.
const PERMIT_JOIN_SECONDS: u32 = 60;
/// Zigbee2MQTT's own longest window, for when it says the network is open but not until when.
const LONGEST_JOIN: Duration = Duration::from_secs(254);
/// How long an unpair nobody answered is kept. Zigbee2MQTT gives up on a silent device well
/// inside this and says so, so this only clears up after a Zigbee2MQTT that never answered.
const UNPAIR_KEPT_FOR: Duration = Duration::from_secs(120);

/// The Zigbee protocol.
#[derive(Debug)]
pub struct Zigbee;

impl Protocol for Zigbee {
    type Config = Settings;
    const MANIFEST: &'static str = include_str!("../irori-extension.toml");
    const ICON: Option<&'static str> = Some(include_str!("../icon.svg"));

    async fn run(settings: Settings, ctx: ProtocolContext) -> Result<(), ProtocolError> {
        run(settings, ctx).await
    }
}

#[derive(Debug, Clone)]
struct Entity {
    /// The device it belongs to, so unpairing the device takes its entities with it.
    device: Option<UniqueId>,
    topics: EntityTopics,
    /// The last state successfully decoded for this entity, if any — see the matching field in
    /// `irori-protocol-mqtt`'s own `lib.rs` for why (`irori_ha_discovery::state::decode`'s
    /// `previous` parameter).
    last_state: Option<State>,
    /// The last state it reported while on, for a `turn_on` that goes back to it (a
    /// thermostat's mode).
    last_on: Option<State>,
}

#[derive(Debug, Default)]
struct Registry {
    /// What the broker's discovery configs offer that Irori has no entity kind for yet, listed
    /// on their devices (`docs/specs/protocols.md` §6.7).
    unmodeled: irori_ha_discovery::unmodeled::Tracker,
    entities: BTreeMap<UniqueId, Entity>,
    config_topics: BTreeMap<String, UniqueId>,
    state_topics: BTreeMap<String, Vec<UniqueId>>,
    /// By topic: every entity listening on it, each with its own pair of payload words
    /// (`irori_ha_discovery::discovery::Listener` says why the pair isn't the topic's).
    availability_topics: BTreeMap<String, Vec<discovery::Listener>>,
    /// Whether Zigbee2MQTT's own bridge/info has been seen yet — `permit_join` is only declared
    /// available once it has, since that's the confirmation Zigbee2MQTT itself is up and
    /// connected, not just that our embedded broker is.
    bridge_seen: bool,
    /// Whether the network was last said to be taking new devices, to notice it closing.
    join_open: bool,
    /// Unpairs sent to Zigbee2MQTT and not answered yet, by the transaction each was sent with.
    unpairs: BTreeMap<String, Unpairing>,
    /// Counts unpairs, so each has a transaction of its own.
    unpairs_sent: u64,
    /// What the network map is drawn from.
    network: network::Known,
    /// The map last sent, so it's sent again only when it changes.
    drawn: Option<irori_types::Network>,
    /// When the scan under way was asked for, and the transaction its answer will carry.
    scanning: Option<(std::time::Instant, String)>,
    /// Counts scans, so each has a transaction of its own.
    scans_sent: u64,
}

/// An unpair waiting on Zigbee2MQTT's answer.
#[derive(Debug)]
struct Unpairing {
    device: UniqueId,
    incoming: IncomingUnpair,
    asked: std::time::Instant,
}

async fn run(settings: Settings, mut ctx: ProtocolContext) -> Result<(), ProtocolError> {
    ctx.set_health(Health::Degraded(
        "installing Node.js and Zigbee2MQTT".to_owned(),
    ))
    .await;
    provision::ensure_node().await.map_err(ProtocolError::new)?;
    provision::ensure_zigbee2mqtt(settings.zigbee2mqtt_version.as_deref())
        .await
        .map_err(ProtocolError::new)?;

    let data_dir = data_dir();
    let config_path = data_dir.join("configuration.yaml");
    // Zigbee2MQTT persists its own generated `network_key`/`pan_id` back into this same file
    // when neither is configured — read whatever's there before overwriting it, so regenerating
    // below doesn't silently erase that generated identity on every restart.
    let existing_advanced = tokio::fs::read_to_string(&config_path)
        .await
        .ok()
        .and_then(|text| config::existing_advanced_block(&text));
    let yaml = config::generate(
        &settings,
        settings.broker_port,
        BASE_TOPIC,
        existing_advanced.as_deref(),
    )
    .map_err(ProtocolError::new)?;
    tokio::fs::create_dir_all(&data_dir)
        .await
        .map_err(|e| ProtocolError::new(format!("could not create {}: {e}", data_dir.display())))?;
    write_atomically(&config_path, &yaml)
        .await
        .map_err(|e| ProtocolError::new(format!("could not write configuration.yaml: {e}")))?;

    broker::start_embedded(settings.broker_port).map_err(ProtocolError::new)?;
    // Long enough for the embedded broker's own thread to actually be listening before anything
    // tries to connect to it — both Zigbee2MQTT and our own client below would just retry
    // otherwise, but there's no reason to make them.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Zigbee2MQTT is spawned with its own `current_dir`, so every path handed to it has to be
    // absolute — `provision::node_binary` already is (see its own note there).
    let node = provision::node_binary();
    let entry = absolute(provision::zigbee2mqtt_entry());
    let data_dir = absolute(data_dir);
    let mut spawned = supervisor::spawn(&node, &entry, &data_dir).map_err(ProtocolError::new)?;

    let (client, mut events, broker_task) = broker::connect(settings.broker_port);
    client
        .subscribe(&format!("{DISCOVERY_PREFIX}/+/+/config"))
        .await
        .map_err(ProtocolError::new)?;
    client
        .subscribe(&format!("{DISCOVERY_PREFIX}/+/+/+/config"))
        .await
        .map_err(ProtocolError::new)?;
    client
        .subscribe(&bridge::info_topic(BASE_TOPIC))
        .await
        .map_err(ProtocolError::new)?;
    client
        .subscribe(&bridge::remove_response_topic(BASE_TOPIC))
        .await
        .map_err(ProtocolError::new)?;
    client
        .subscribe(&bridge::devices_topic(BASE_TOPIC))
        .await
        .map_err(ProtocolError::new)?;
    client
        .subscribe(&bridge::network_map_response_topic(BASE_TOPIC))
        .await
        .map_err(ProtocolError::new)?;

    let mut registry = Registry {
        network: network::Known::new(network::Cable::of(&settings.serial_port)),
        ..Registry::default()
    };
    redraw(&mut registry, &ctx).await;
    let mut scans = tokio::time::interval_at(tokio::time::Instant::now() + FIRST_SCAN, SCAN_EVERY);
    scans.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ctx.set_health(Health::Degraded("starting Zigbee2MQTT".to_owned()))
        .await;

    // Set when Zigbee2MQTT's own process ends. The error is built after the loop, once its
    // log has been drained — see the note there.
    let mut zigbee_exit = None;
    let outcome = loop {
        tokio::select! {
            // An action has to be answered even when discovery messages are waiting. Otherwise
            // permit-join sits behind the bridge's own configs until the 10 second call times out.
            biased;
            incoming = ctx.next() => {
                match incoming {
                    Some(irori_protocol::Incoming::Call(incoming)) => {
                        route(incoming, &registry, &client).await;
                    }
                    Some(irori_protocol::Incoming::Action(incoming)) => {
                        act(incoming, &mut registry, &client, &ctx).await;
                    }
                    Some(irori_protocol::Incoming::Unpair(incoming)) => {
                        unpair(incoming, &mut registry, &client).await;
                    }
                    Some(irori_protocol::Incoming::Picture(asked)) => {
                        asked.reply(Err("Zigbee devices have no cameras".into()));
                    }
                    Some(irori_protocol::Incoming::Live(live)) => {
                        live.feed.end(Some("Zigbee devices have no cameras".into()));
                    }
                    Some(irori_protocol::Incoming::Talk(talk)) => {
                        talk.line.end(Some("Zigbee devices have no cameras".into()));
                    }
                    Some(irori_protocol::Incoming::History(history)) => {
                        history.reply(Err("Zigbee keeps no history of its own".into()));
                    }
                    Some(irori_protocol::Incoming::Ask(ask)) => {
                        ask.reply(Err("Zigbee answers no questions".into()));
                    }
                    // Never sent: its manifest doesn't say `tidies_up`.
                    Some(irori_protocol::Incoming::Removing(removing)) => removing.reply(Ok(())),
                    None => break Ok(()),
                }
            }
            event = events.recv() => {
                match event {
                    Some(BrokerEvent::Message(message)) => {
                        apply(message, &mut registry, &client, &ctx).await;
                    }
                    Some(BrokerEvent::Connectivity(Connectivity::Connected)) => {
                        // Not `Health::Running` yet: this only means our own client reached our
                        // own embedded broker, not that Zigbee2MQTT itself is up and talking to
                        // the radio. `apply` sets `Running` once Zigbee2MQTT's own `bridge/info`
                        // confirms that — the same signal `permit_join` availability waits for.
                    }
                    Some(BrokerEvent::Connectivity(Connectivity::Disconnected)) => {
                        ctx.set_health(Health::Degraded("disconnected from Zigbee2MQTT".to_owned())).await;
                        handle_disconnect(&mut registry, &ctx).await;
                    }
                    None => break Err(ProtocolError::new("stopped listening to the embedded broker")),
                }
            }
            _ = scans.tick() => {
                if registry.bridge_seen
                    && let Err(why) = scan(&mut registry, &client, &ctx).await
                {
                    tracing::debug!(%why, "could not ask for the network map");
                }
            }
            status = spawned.child.wait() => {
                // Not turned into the error yet. The line that says why is often still in the
                // pipe, and `last_error` only sees it once `drain_logs` has run.
                zigbee_exit = Some(status);
                break Ok(());
            }
        }
    };

    drop(events);
    broker_task.abort();
    let _ = spawned.child.start_kill();
    // After the wait, before the error is built: Zigbee2MQTT logs its reason and then exits,
    // so the line can still be sitting in the pipe when `wait` returns. Draining is what reads
    // it, and this process's own `main` can exit as soon as `run` returns — the tasks have to
    // have finished by then.
    let said = spawned.drain_logs().await;
    match zigbee_exit {
        Some(status) => Err(ProtocolError::new(match (status, said) {
            (Ok(status), Some(said)) => format!("Zigbee2MQTT stopped: {said} ({status})"),
            (Ok(status), None) => format!("Zigbee2MQTT exited: {status}"),
            (Err(e), _) => format!("Zigbee2MQTT: {e}"),
        })),
        None => outcome,
    }
}

/// Writes `contents` to `path` by writing a sibling temp file and renaming it over `path`, rather
/// than truncating `path` in place (`tokio::fs::write`'s own approach). Zigbee2MQTT persists the
/// network's generated identity in this same file (the `existing_advanced` note above) — a crash
/// or full disk mid-write of an in-place truncate could leave a half-written file with no usable
/// `advanced` block, and the next start would read nothing back and generate (and persist) a
/// brand new identity, dropping every paired device. A rename is atomic on the same filesystem,
/// which the temp file always is: it's written next to `path`, inside the same data directory.
async fn write_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .expect("configuration.yaml always has a file name")
            .to_string_lossy()
    ));
    tokio::fs::write(&tmp, contents).await?;
    tokio::fs::rename(&tmp, path).await
}

fn absolute(path: std::path::PathBuf) -> std::path::PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// Losing the broker connection means Zigbee2MQTT's own `bridge/info` is stale until it
/// reconnects and republishes it — `permit_join` shouldn't stay offered as if the bridge were
/// still confirmed up.
async fn handle_disconnect(registry: &mut Registry, ctx: &ProtocolContext) {
    if registry.bridge_seen {
        registry.bridge_seen = false;
        ctx.set_available_actions(vec![]).await;
    }
    if registry.join_open {
        registry.join_open = false;
        ctx.set_action_open(PERMIT_JOIN, None).await;
    }
    // Its answer would have come over the connection that's gone.
    if registry.scanning.take().is_some() {
        ctx.set_action_open(SCAN_NETWORK, None).await;
    }
}

/// An action pressed: a scan of the network, or anything else `handle_action` answers.
async fn act(
    incoming: IncomingAction,
    registry: &mut Registry,
    client: &impl Publisher,
    ctx: &ProtocolContext,
) {
    if incoming.action_id != SCAN_NETWORK {
        handle_action(incoming, client).await;
        return;
    }
    if incoming.stop {
        incoming.reply(Err(
            "a scan cannot be stopped once it is under way".to_owned()
        ));
        return;
    }
    let answer = scan(registry, client, ctx).await;
    incoming.reply(answer);
}

/// Asks Zigbee2MQTT for its network map, unless a scan is already under way. Its answer comes
/// later, on the response topic, and `apply` draws it. The action stays open until then, so the
/// map can say it's scanning.
async fn scan(
    registry: &mut Registry,
    client: &impl Publisher,
    ctx: &ProtocolContext,
) -> Result<(), String> {
    if registry
        .scanning
        .as_ref()
        .is_some_and(|(asked, _)| asked.elapsed() < SCAN_LONGEST)
    {
        return Ok(());
    }
    registry.scans_sent += 1;
    let transaction = format!("irori-scan-{}", registry.scans_sent);
    let publish = bridge::network_map(BASE_TOPIC, &transaction);
    client
        .publish(&publish.topic, publish.payload, false)
        .await?;
    registry.scanning = Some((std::time::Instant::now(), transaction));
    ctx.set_action_open(SCAN_NETWORK, Some(SCAN_LONGEST)).await;
    Ok(())
}

/// Draws the network again, and sends it when it isn't the map last sent.
async fn redraw(registry: &mut Registry, ctx: &ProtocolContext) {
    let drawn = network::draw(&registry.network);
    if registry.drawn.as_ref() != Some(&drawn) {
        ctx.set_network(drawn.clone()).await;
        registry.drawn = Some(drawn);
    }
}

async fn handle_action(incoming: IncomingAction, client: &impl Publisher) {
    if incoming.action_id != PERMIT_JOIN {
        let action_id = incoming.action_id.clone();
        incoming.reply(Err(format!("no `{action_id}` action")));
        return;
    }
    // Stopping is the same request for no time at all. Whether it took is read off
    // Zigbee2MQTT's `bridge/info`, which it publishes again once the network opens or closes.
    let seconds = if incoming.stop {
        0
    } else {
        PERMIT_JOIN_SECONDS
    };
    let publish = bridge::permit_join(BASE_TOPIC, seconds);
    let result = client.publish(&publish.topic, publish.payload, false).await;
    incoming.reply(result);
}

/// Asks Zigbee2MQTT to take a device off the network. The answer comes later, on its response
/// topic, and `unpaired` finishes the job: until then the device stays exactly as it was.
async fn unpair(incoming: IncomingUnpair, registry: &mut Registry, client: &impl Publisher) {
    registry
        .unpairs
        .retain(|_, waiting| waiting.asked.elapsed() < UNPAIR_KEPT_FOR);
    let ieee = match bridge::ieee_address(incoming.unique_id.as_str()) {
        Ok(ieee) => ieee.to_owned(),
        Err(why) => {
            // The controller, or a group: not something that paired, so there's nothing to
            // unpair and nothing to refuse. Answered as done without it being removed here,
            // which leaves removing it what it always was: out of the home, and found again.
            tracing::debug!(device = %incoming.unique_id, %why, "nothing to unpair");
            incoming.reply(Ok(()));
            return;
        }
    };
    registry.unpairs_sent += 1;
    let transaction = format!("irori-{}", registry.unpairs_sent);
    let publish = bridge::remove_device(BASE_TOPIC, &ieee, incoming.force, &transaction);
    if let Err(why) = client.publish(&publish.topic, publish.payload, false).await {
        incoming.reply(Err(why));
        return;
    }
    registry.unpairs.insert(
        transaction,
        Unpairing {
            device: incoming.unique_id.clone(),
            incoming,
            asked: std::time::Instant::now(),
        },
    );
}

/// Zigbee2MQTT answered an unpair. If it let the device go, the device and its entities leave
/// here and the core before the answer is passed on — Zigbee2MQTT clears their discovery
/// configs next, but those only name entities, and a device left with none would sit among
/// what was found with nothing to offer.
async fn unpaired(response: bridge::Response, registry: &mut Registry, ctx: &ProtocolContext) {
    let Some(waiting) = response
        .transaction
        .and_then(|transaction| registry.unpairs.remove(&transaction))
    else {
        return;
    };
    if let Err(why) = response.outcome {
        waiting.incoming.reply(Err(format!(
            "The Zigbee network could not let it go: {why}. A battery device is asleep most of \
             the time; press its button to wake it and try again."
        )));
        return;
    }
    let owned: Vec<UniqueId> = registry
        .entities
        .iter()
        .filter(|(_, entity)| entity.device.as_ref() == Some(&waiting.device))
        .map(|(unique_id, _)| unique_id.clone())
        .collect();
    for unique_id in owned {
        if let Some(old) = registry.entities.remove(&unique_id) {
            deindex(&unique_id, &old.topics, registry);
        }
    }
    if let Err(e) = ctx.remove_device(waiting.device.clone()).await {
        tracing::warn!(device = %waiting.device, error = %e, "could not remove an unpaired device");
    }
    waiting.incoming.reply(Ok(()));
}

/// This machine's clock in milliseconds since 1970 — the clock Zigbee2MQTT's `permit_join_end`
/// is on, since it runs beside this process.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Applies one incoming broker message: Zigbee2MQTT's own bridge status, a discovery config, a
/// state report, or an availability change — whichever it matches, if any.
async fn apply(
    message: Message,
    registry: &mut Registry,
    client: &impl Publisher,
    ctx: &ProtocolContext,
) {
    if message.topic == bridge::info_topic(BASE_TOPIC) {
        if !registry.bridge_seen && bridge::is_bridge_info(&message.payload) {
            registry.bridge_seen = true;
            // This, not our own broker connecting, is what "ready to use" means: Zigbee2MQTT
            // itself confirmed up, not just our embedded broker having a socket open.
            ctx.set_health(Health::Running).await;
            ctx.set_available_actions(vec![PERMIT_JOIN.to_owned(), SCAN_NETWORK.to_owned()])
                .await;
        }
        if let Some(info) = network::info(&message.payload) {
            registry.network.info = info;
            redraw(registry, ctx).await;
        }
        // Every one of these is read, not just the first: Zigbee2MQTT publishes it again when
        // the network opens or closes, whoever asked — Irori's button, the bridge's own
        // "Permit join" switch, or the minute running out.
        match bridge::join_window(&message.payload, now_ms()) {
            Some(bridge::JoinWindow::Open(left)) => {
                registry.join_open = true;
                ctx.set_action_open(PERMIT_JOIN, Some(left.unwrap_or(LONGEST_JOIN)))
                    .await;
            }
            Some(bridge::JoinWindow::Closed) if registry.join_open => {
                registry.join_open = false;
                ctx.set_action_open(PERMIT_JOIN, None).await;
            }
            Some(bridge::JoinWindow::Closed) | None => {}
        }
        return;
    }
    if message.topic == bridge::devices_topic(BASE_TOPIC) {
        if let Some(devices) = network::devices(&message.payload) {
            registry.network.devices = devices;
            redraw(registry, ctx).await;
        }
        return;
    }
    if message.topic == bridge::network_map_response_topic(BASE_TOPIC) {
        // Someone else may have asked too (Zigbee2MQTT's own frontend does): a map of links is
        // news whoever asked for it, but only the answer to Irori's own request ends its scan.
        let ours = bridge::response(&message.payload).is_some_and(|answer| {
            answer.transaction.is_some()
                && answer.transaction.as_deref()
                    == registry.scanning.as_ref().map(|(_, sent)| sent.as_str())
        });
        let at = irori_types::Timestamp::from_second(i64::try_from(now_ms() / 1000).unwrap_or(0));
        match at.map(|at| network::scan(&message.payload, at)) {
            Some(Ok(scan)) => {
                registry.network.scan = Some(scan);
                redraw(registry, ctx).await;
            }
            Some(Err(why)) if ours => tracing::info!(%why, "the network scan did not finish"),
            Some(Err(_)) | None => {}
        }
        if ours {
            registry.scanning = None;
            ctx.set_action_open(SCAN_NETWORK, None).await;
        }
        return;
    }
    if message.topic == bridge::remove_response_topic(BASE_TOPIC) {
        if let Some(response) = bridge::response(&message.payload) {
            unpaired(response, registry, ctx).await;
        }
        return;
    }
    if let Some(component) = topic::unsupported_component(&message.topic, DISCOVERY_PREFIX) {
        if registry
            .unmodeled
            .apply(&message.topic, component, &message.payload)
        {
            ctx.set_unmodeled(registry.unmodeled.list()).await;
        }
        return;
    }
    if let Some(discovered) = topic::parse(&message.topic, DISCOVERY_PREFIX) {
        describe(discovered, &message, registry, client, ctx).await;
        return;
    }
    if let Some(listeners) = registry.availability_topics.get(&message.topic) {
        let text = String::from_utf8_lossy(&message.payload);
        // Two entities can share this topic and read its payloads differently, so each is
        // judged by its own words and the two answers are sent separately.
        let (available, unavailable) = discovery::resolve(listeners, text.trim());
        if !available.is_empty() {
            let _ = ctx
                .set_availability(
                    AvailabilityTarget::Entities(available),
                    Availability::Available,
                )
                .await;
        }
        if !unavailable.is_empty() {
            let _ = ctx
                .set_availability(
                    AvailabilityTarget::Entities(unavailable),
                    Availability::Unavailable,
                )
                .await;
        }
        return;
    }
    if let Some(unique_ids) = registry.state_topics.get(&message.topic).cloned() {
        for unique_id in unique_ids {
            let Some(entity) = registry.entities.get_mut(&unique_id) else {
                continue;
            };
            match state::decode(
                &entity.topics,
                &message.topic,
                &message.payload,
                entity.last_state.as_ref(),
            ) {
                Some(Ok(new_state)) => {
                    entity.last_state = Some(new_state.clone());
                    if state::is_on(&new_state) {
                        entity.last_on = Some(new_state.clone());
                    }
                    ctx.report_state(StateReport {
                        unique_id,
                        state: Some(new_state),
                        attributes: state::attributes(&entity.topics),
                        caused_by: None,
                        replayed: message.retained,
                    });
                }
                Some(Err(why)) => {
                    tracing::debug!(%unique_id, %why, "could not read a state report");
                }
                None => {}
            }
        }
    }
}

async fn describe(
    discovered: topic::DiscoveryTopic,
    message: &Message,
    registry: &mut Registry,
    client: &impl Publisher,
    ctx: &ProtocolContext,
) {
    if message.payload.is_empty() {
        if registry.unmodeled.forget(&message.topic) {
            ctx.set_unmodeled(registry.unmodeled.list()).await;
        }
        if let Some(unique_id) = registry.config_topics.remove(&message.topic) {
            if let Some(old) = registry.entities.remove(&unique_id) {
                deindex(&unique_id, &old.topics, registry);
            }
            if let Err(e) = ctx.remove_entity(unique_id.clone()).await {
                tracing::warn!(%unique_id, error = %e, "could not remove an entity");
            }
        }
        return;
    }
    let component = discovered.component.to_string();
    let parsed = match discovery::parse(discovered.component, &message.payload) {
        Ok(parsed) => parsed,
        Err(why) => {
            tracing::warn!(topic = %message.topic, %why, "skipping a discovery config Irori cannot use");
            // Listed on its device with why, rather than gone without a word.
            if registry
                .unmodeled
                .refuse(&message.topic, &component, &message.payload, &why)
            {
                ctx.set_unmodeled(registry.unmodeled.list()).await;
            }
            return;
        }
    };

    if let Some(device) = map::device(&parsed)
        && let Err(e) = ctx.describe_device(device).await
    {
        tracing::warn!(error = %e, "the core refused a device");
        return;
    }
    let unique_id = parsed.unique_id.clone();
    let device = parsed
        .device
        .as_ref()
        .map(|device| device.unique_id.clone());
    let entity_description = map::entity(&parsed, &discovered.object_id);
    if let Err(e) = ctx.describe_entity(entity_description).await {
        tracing::warn!(%unique_id, error = %e, "the core refused an entity");
        if registry
            .unmodeled
            .refuse(&message.topic, &component, &message.payload, &e.to_string())
        {
            ctx.set_unmodeled(registry.unmodeled.list()).await;
        }
        return;
    }
    // Used now: if it was listed as refused, it isn't any more.
    if registry.unmodeled.forget(&message.topic) {
        ctx.set_unmodeled(registry.unmodeled.list()).await;
    }

    // A redescribe (the same entity's discovery config firing again, e.g. Zigbee2MQTT
    // republishing on its own restart) must drop this entity's old topic-index entries first —
    // otherwise a topic it no longer uses keeps reporting for it, and one it still uses ends up
    // listed twice.
    let (last_state, last_on) = if let Some(old) = registry.entities.remove(&unique_id) {
        deindex(&unique_id, &old.topics, registry);
        (old.last_state, old.last_on)
    } else {
        (None, None)
    };

    for (topic, _) in state::topics_of(&unique_id, &parsed.topics) {
        registry
            .state_topics
            .entry(topic.clone())
            .or_default()
            .push(unique_id.clone());
        let _ = client.subscribe(&topic).await;
    }
    for AvailabilityTopic {
        topic,
        payload_available,
        payload_not_available,
    } in parsed.availability
    {
        registry
            .availability_topics
            .entry(topic.clone())
            .or_default()
            .push(discovery::Listener {
                unique_id: unique_id.clone(),
                payload_available,
                payload_not_available,
            });
        let _ = client.subscribe(&topic).await;
    }
    registry
        .config_topics
        .insert(message.topic.clone(), unique_id.clone());
    registry.entities.insert(
        unique_id,
        Entity {
            device,
            topics: parsed.topics,
            last_state,
            last_on,
        },
    );
}

/// Drops `unique_id`'s entries from the topic indexes — shared by the redescribe and removal
/// paths in `describe`, so an entity that's redescribed or cleared always loses its old ones.
/// Left in place, a topic it no longer uses would keep reporting for it, and one it still uses
/// would end up listed (and so double-processed) twice.
///
/// `config_topics` is included, for the same reason as in `irori-protocol-mqtt`: a discovery
/// config can move to a new topic, and the old one's later empty payload must not delete the
/// entity now described by the new one.
fn deindex(unique_id: &UniqueId, old_topics: &EntityTopics, registry: &mut Registry) {
    for (topic, _) in state::topics_of(unique_id, old_topics) {
        if let Some(ids) = registry.state_topics.get_mut(&topic) {
            ids.retain(|id| id != unique_id);
            if ids.is_empty() {
                registry.state_topics.remove(&topic);
            }
        }
    }
    for listeners in registry.availability_topics.values_mut() {
        listeners.retain(|listener| &listener.unique_id != unique_id);
    }
    registry
        .availability_topics
        .retain(|_, listeners| !listeners.is_empty());
    registry.config_topics.retain(|_, id| id != unique_id);
}

async fn route(incoming: IncomingCall, registry: &Registry, client: &impl Publisher) {
    let Some(entity) = registry.entities.get(&incoming.call.unique_id) else {
        let why = format!(
            "`{}` belongs to a device that Irori is not tracking",
            incoming.call.unique_id
        );
        incoming.reply(Err(ServiceError::unavailable(why)));
        return;
    };
    let messages = match state::encode_with(
        &entity.topics,
        &incoming.call.service,
        entity.last_on.as_ref(),
    ) {
        Ok(messages) => messages,
        Err(why) => {
            incoming.reply(Err(ServiceError::failed(why)));
            return;
        }
    };
    for message in messages {
        if let Err(why) = client.publish(&message.topic, message.payload, false).await {
            incoming.reply(Err(ServiceError::unavailable(why)));
            return;
        }
    }
    incoming.reply(Ok(()));
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use irori_protocol::host;
    use irori_types::{LightTurnOn, Service, ServiceCall};

    use super::*;
    use irori_ha_discovery::discovery::LightTopics;

    type Published = (String, Vec<u8>, bool);

    #[derive(Debug, Default, Clone)]
    struct FakePublisher {
        published: Arc<Mutex<Vec<Published>>>,
        subscribed: Arc<Mutex<Vec<String>>>,
    }

    impl Publisher for FakePublisher {
        async fn publish(&self, topic: &str, payload: Vec<u8>, retain: bool) -> Result<(), String> {
            self.published
                .lock()
                .expect("not poisoned")
                .push((topic.to_owned(), payload, retain));
            Ok(())
        }

        async fn subscribe(&self, topic: &str) -> Result<(), String> {
            self.subscribed
                .lock()
                .expect("not poisoned")
                .push(topic.to_owned());
            Ok(())
        }
    }

    fn message(topic: &str, payload: &[u8]) -> Message {
        Message {
            topic: topic.to_owned(),
            payload: payload.to_vec(),
            retained: false,
        }
    }

    fn drain_ops(mut ops: tokio::sync::mpsc::Receiver<host::Op>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(op) = ops.recv().await {
                match op {
                    host::Op::DescribeDevice(_, reply)
                    | host::Op::DescribeEntity(_, reply)
                    | host::Op::RemoveDevice(_, reply)
                    | host::Op::RemoveEntity(_, reply)
                    | host::Op::SetAvailability(_, _, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    host::Op::SetHealth(_)
                    | host::Op::SetWaiting(_)
                    | host::Op::SetUnmodeled(_)
                    | host::Op::SuggestLayout(_)
                    | host::Op::SetNetworks(_)
                    | host::Op::SetActionOpen(_, _)
                    | host::Op::SetAvailableActions(_)
                    | host::Op::RecordHours(_, _, _) => {}
                    host::Op::Load(_, reply) => {
                        let _ = reply.send(Ok(None));
                    }
                    host::Op::Store(_, _, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        })
    }

    const Z2M_LIGHT: &[u8] = br#"{
        "unique_id": "0x0017880104e45520_light",
        "device": { "identifiers": ["0x0017880104e45520"], "name": "Living room lamp" },
        "schema": "json",
        "state_topic": "zigbee2mqtt/Living room lamp",
        "command_topic": "zigbee2mqtt/Living room lamp/set"
    }"#;

    #[tokio::test]
    async fn a_discovery_config_describes_a_device_and_entity() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();

        let config_topic = "homeassistant/light/0x0017880104e45520_light/config";
        let discovered = topic::parse(config_topic, DISCOVERY_PREFIX).expect("a discovery topic");
        describe(
            discovered,
            &message(config_topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        let unique_id = UniqueId::try_from("0x0017880104e45520_light").expect("valid");
        assert!(registry.entities.contains_key(&unique_id));
    }

    #[tokio::test]
    async fn redescribing_an_entity_doesnt_leave_duplicate_topic_index_entries() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let config_topic = "homeassistant/light/0x0017880104e45520_light/config";
        for _ in 0..2 {
            describe(
                topic::parse(config_topic, DISCOVERY_PREFIX).expect("valid"),
                &message(config_topic, Z2M_LIGHT),
                &mut registry,
                &publisher,
                &ctx,
            )
            .await;
        }

        assert_eq!(
            registry
                .state_topics
                .get("zigbee2mqtt/Living room lamp")
                .map(Vec::len),
            Some(1),
            "the same entity should not be indexed twice under the same topic"
        );
    }

    #[tokio::test]
    async fn an_empty_payload_on_a_known_config_topic_removes_the_entity_and_its_topic_index() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let config_topic = "homeassistant/light/0x0017880104e45520_light/config";
        let discovered = topic::parse(config_topic, DISCOVERY_PREFIX).expect("a discovery topic");
        describe(
            discovered.clone(),
            &message(config_topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert_eq!(registry.entities.len(), 1);

        describe(
            discovered,
            &message(config_topic, b""),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        assert!(
            registry.entities.is_empty(),
            "removed once its config goes empty"
        );
        assert!(
            registry.state_topics.is_empty(),
            "a removed entity's state topics should not linger and double-report if reused: {:?}",
            registry.state_topics
        );
    }

    /// Same case as `irori-protocol-mqtt`: a retained discovery config can move topics, and the
    /// old topic going empty afterwards is the broker dropping what it replaced.
    #[tokio::test]
    async fn a_config_that_moves_topics_survives_the_old_topic_being_cleared() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let old_topic = "homeassistant/light/0x0017880104e45520_light/config";
        let new_topic = "homeassistant/light/living_room_lamp/config";
        let unique_id = UniqueId::try_from("0x0017880104e45520_light").expect("valid");

        describe(
            topic::parse(old_topic, DISCOVERY_PREFIX).expect("valid"),
            &message(old_topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        describe(
            topic::parse(new_topic, DISCOVERY_PREFIX).expect("valid"),
            &message(new_topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert!(
            !registry.config_topics.contains_key(old_topic),
            "the old topic must not still point at it: {:?}",
            registry.config_topics
        );

        describe(
            topic::parse(old_topic, DISCOVERY_PREFIX).expect("valid"),
            &message(old_topic, b""),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert!(
            registry.entities.contains_key(&unique_id),
            "clearing the topic it moved away from must not delete it"
        );
    }

    #[tokio::test]
    async fn a_brightness_only_report_keeps_the_previous_on_state() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let unique_id = UniqueId::try_from("some_dimmer").expect("valid");
        registry.entities.insert(
            unique_id.clone(),
            Entity {
                device: None,
                topics: EntityTopics::Light(LightTopics::Default {
                    state_topic: Some("t/POWER".to_owned()),
                    command_topic: "t/cmnd/POWER".to_owned(),
                    payload_on: "ON".to_owned(),
                    payload_off: "OFF".to_owned(),
                    brightness_state_topic: Some("t/RESULT".to_owned()),
                    brightness_command_topic: Some("t/cmnd/Dimmer".to_owned()),
                    brightness_scale: 100,
                }),
                last_state: None,
                last_on: None,
            },
        );
        registry
            .state_topics
            .insert("t/POWER".to_owned(), vec![unique_id.clone()]);
        registry
            .state_topics
            .insert("t/RESULT".to_owned(), vec![unique_id.clone()]);

        apply(message("t/POWER", b"ON"), &mut registry, &publisher, &ctx).await;
        host.reports.ready().await;
        let _ = host.reports.drain();

        // A brightness-only report shouldn't force the light on/off — it keeps the entity's own
        // last-known `on` from the earlier report on the separate on/off topic.
        apply(message("t/RESULT", b"50"), &mut registry, &publisher, &ctx).await;

        host.reports.ready().await;
        let reports = host.reports.drain();
        assert_eq!(reports.len(), 1);
        let State::Light(second) = reports[0].state.clone().expect("a light state") else {
            panic!("expected a light state");
        };
        assert!(second.on);
        assert_eq!(second.brightness, Some(128)); // 50/100 * 255, rounded
    }

    #[tokio::test]
    async fn losing_the_broker_disconnects_the_bridge_and_clears_actions() {
        let (ctx, host) = host::connect();
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&seen);
        let mut ops = host.ops;
        let _drain = tokio::spawn(async move {
            while let Some(op) = ops.recv().await {
                if let host::Op::SetAvailableActions(actions) = op
                    && actions.is_empty()
                {
                    counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
        let mut registry = Registry {
            bridge_seen: true,
            ..Registry::default()
        };

        handle_disconnect(&mut registry, &ctx).await;

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!registry.bridge_seen);
        assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn seeing_bridge_info_makes_permit_join_available() {
        let (ctx, host) = host::connect();
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&seen);
        let became_running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted_running = Arc::clone(&became_running);
        let mut ops = host.ops;
        let _drain = tokio::spawn(async move {
            while let Some(op) = ops.recv().await {
                match op {
                    host::Op::SetAvailableActions(actions)
                        if actions == vec![PERMIT_JOIN.to_owned(), SCAN_NETWORK.to_owned()] =>
                    {
                        counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    host::Op::SetHealth(Health::Running) => {
                        counted_running.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        });
        let mut registry = Registry::default();

        apply(
            message(
                "zigbee2mqtt/bridge/info",
                br#"{"version": "2.1.0", "commit": "abc"}"#,
            ),
            &mut registry,
            &FakePublisher::default(),
            &ctx,
        )
        .await;

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            became_running.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the bridge confirming itself up is what should report the extension as running, \
             not merely our own client reaching our own embedded broker"
        );
        assert!(registry.bridge_seen);
    }

    #[tokio::test]
    async fn write_atomically_replaces_the_files_contents_and_leaves_no_temp_file_behind() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("configuration.yaml");
        write_atomically(&path, "first\n").await.expect("writes");
        write_atomically(&path, "second\n").await.expect("writes");

        let contents = tokio::fs::read_to_string(&path).await.expect("readable");
        assert_eq!(contents, "second\n");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("readable")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(
            leftovers,
            vec![std::ffi::OsString::from("configuration.yaml")],
            "no .tmp file should be left behind: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn permit_join_publishes_to_the_bridge_request_topic() {
        let (incoming, answer) = host::incoming_action(PERMIT_JOIN.to_owned());
        let publisher = FakePublisher::default();

        handle_action(incoming, &publisher).await;

        let answered = answer.await.expect("answered rather than dropped");
        assert_eq!(answered, Ok(()));
        let published = publisher.published.lock().expect("not poisoned");
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].0, "zigbee2mqtt/bridge/request/permit_join");
        assert_eq!(published[0].1, br#"{"time":60,"value":true}"#);
    }

    /// The Tuya IH-K663 smart button, as Zigbee2MQTT 2.14 announces its presses with
    /// `experimental_event_entities` on: an event whose template is Zigbee2MQTT's own Jinja
    /// program over `value_json.action`.
    const IH_K663_ACTION: &[u8] = br#"{
        "unique_id": "0xa4c138f2b1c0d9e7_action_zigbee2mqtt",
        "object_id": "desk_button_action",
        "name": "Action",
        "icon": "mdi:gesture-double-tap",
        "device": {
            "identifiers": ["zigbee2mqtt_0xa4c138f2b1c0d9e7"],
            "name": "Desk button",
            "manufacturer": "Tuya",
            "model": "Smart button",
            "model_id": "IH-K663",
            "via_device": "zigbee2mqtt_bridge_0x00124b0001020304"
        },
        "state_topic": "zigbee2mqtt/Desk button",
        "event_types": ["single", "double"],
        "value_template": "{% set patterns = [] %}\n{% set action_value = value_json.action|default('') %}\n{% set ns = namespace(r=[('action', action_value)]) %}\n{{dict.from_keys(ns.r)|to_json}}",
        "availability": [{ "topic": "zigbee2mqtt/bridge/state", "value_template": "{{ value_json.state }}" }]
    }"#;

    #[tokio::test]
    async fn a_smart_buttons_presses_are_events_and_the_same_press_twice_is_two() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let config_topic = "homeassistant/event/0xa4c138f2b1c0d9e7/action/config";
        describe(
            topic::parse(config_topic, DISCOVERY_PREFIX).expect("valid"),
            &message(config_topic, IH_K663_ACTION),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        let unique_id = UniqueId::try_from("0xa4c138f2b1c0d9e7_action_zigbee2mqtt").expect("valid");
        assert!(
            registry.entities.contains_key(&unique_id),
            "the button's action is an entity Irori takes"
        );

        let mut presses = Vec::new();
        for body in [
            // A press, then Zigbee2MQTT clearing it, which is not a press.
            &br#"{"action": "single", "battery": 100, "voltage": 3000}"#[..],
            br#"{"action": "", "battery": 100, "voltage": 3000}"#,
            br#"{"action": "single", "battery": 100, "voltage": 3000}"#,
            br#"{"action": "double", "battery": 100, "voltage": 3000}"#,
        ] {
            apply(
                message("zigbee2mqtt/Desk button", body),
                &mut registry,
                &publisher,
                &ctx,
            )
            .await;
            // Taken after each one: a report still waiting is replaced by the next for the
            // same entity, and the point here is that each press is said.
            for report in host.reports.drain() {
                let Some(State::Event(event)) = report.state else {
                    panic!("an event");
                };
                assert!(!report.replayed);
                presses.push(event.event_type);
            }
        }
        assert_eq!(presses, ["single", "single", "double"]);
    }

    #[tokio::test]
    async fn stopping_permit_join_asks_for_no_time_at_all() {
        let (incoming, answer) = host::incoming_stop(PERMIT_JOIN.to_owned());
        let publisher = FakePublisher::default();

        handle_action(incoming, &publisher).await;

        assert_eq!(answer.await.expect("answered"), Ok(()));
        let published = publisher.published.lock().expect("not poisoned");
        assert_eq!(published[0].0, "zigbee2mqtt/bridge/request/permit_join");
        assert_eq!(published[0].1, br#"{"time":0,"value":false}"#);
    }

    /// Every op the protocol sends, in order, each answered as accepted.
    fn record_ops(mut ops: tokio::sync::mpsc::Receiver<host::Op>) -> Arc<Mutex<Vec<String>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Some(op) = ops.recv().await {
                let said = match op {
                    host::Op::RemoveDevice(unique_id, reply) => {
                        let _ = reply.send(Ok(()));
                        format!("remove_device {unique_id}")
                    }
                    host::Op::DescribeDevice(_, reply)
                    | host::Op::DescribeEntity(_, reply)
                    | host::Op::RemoveEntity(_, reply)
                    | host::Op::SetAvailability(_, _, reply) => {
                        let _ = reply.send(Ok(()));
                        continue;
                    }
                    host::Op::SetActionOpen(action, left) => {
                        format!("{action} open: {:?}", left.map(|left| left.as_secs()))
                    }
                    host::Op::SetNetworks(networks) => format!(
                        "network: {} links, {} measured",
                        networks.iter().map(|n| n.links.len()).sum::<usize>(),
                        networks
                            .iter()
                            .flat_map(|n| &n.links)
                            .filter(|link| link.quality.is_some())
                            .count()
                    ),
                    _ => continue,
                };
                recorded.lock().expect("not poisoned").push(said);
            }
        });
        seen
    }

    async fn unpair_request(
        unique_id: &str,
        force: bool,
        registry: &mut Registry,
        publisher: &FakePublisher,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (incoming, answer) =
            host::incoming_unpair(UniqueId::try_from(unique_id).expect("valid"), force);
        let (mut ctx, host) = host::connect();
        host.actions.send(incoming).await.expect("sent");
        let Some(irori_protocol::Incoming::Unpair(incoming)) = ctx.next().await else {
            panic!("an unpair arrives as an unpair");
        };
        unpair(incoming, registry, publisher).await;
        answer
    }

    const Z2M_LAMP: &[u8] = br#"{
        "unique_id": "0x0017880104e45520_light_zigbee2mqtt",
        "device": { "identifiers": ["zigbee2mqtt_0x0017880104e45520"], "name": "Lamp" },
        "schema": "json",
        "state_topic": "zigbee2mqtt/Lamp",
        "command_topic": "zigbee2mqtt/Lamp/set"
    }"#;

    #[tokio::test]
    async fn unpairing_asks_zigbee2mqtt_and_removes_the_device_once_it_agrees() {
        let (ctx, host) = host::connect();
        let ops = record_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let config_topic = "homeassistant/light/0x0017880104e45520/light/config";
        describe(
            topic::parse(config_topic, DISCOVERY_PREFIX).expect("valid"),
            &message(config_topic, Z2M_LAMP),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert_eq!(registry.entities.len(), 1);

        let mut answer = unpair_request(
            "zigbee2mqtt_0x0017880104e45520",
            false,
            &mut registry,
            &publisher,
        )
        .await;
        {
            let published = publisher.published.lock().expect("not poisoned");
            let (topic, payload, _) = published.last().expect("a request");
            assert_eq!(topic, "zigbee2mqtt/bridge/request/device/remove");
            assert_eq!(
                payload,
                br#"{"force":false,"id":"0x0017880104e45520","transaction":"irori-1"}"#
            );
        }
        assert!(
            answer.try_recv().is_err(),
            "not answered until Zigbee2MQTT has"
        );
        assert_eq!(
            registry.entities.len(),
            1,
            "and nothing is removed until then"
        );

        apply(
            message(
                "zigbee2mqtt/bridge/response/device/remove",
                br#"{"data":{"id":"0x0017880104e45520"},"status":"ok","transaction":"irori-1"}"#,
            ),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        assert_eq!(answer.await.expect("answered"), Ok(()));
        assert!(registry.entities.is_empty());
        assert!(registry.state_topics.is_empty());
        assert_eq!(
            *ops.lock().expect("not poisoned"),
            vec!["remove_device zigbee2mqtt_0x0017880104e45520".to_owned()],
            "the device itself goes, or it would be left among what was found with nothing in it"
        );
    }

    #[tokio::test]
    async fn a_device_that_does_not_answer_stays_and_says_why() {
        let (ctx, host) = host::connect();
        let ops = record_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();

        let answer = unpair_request(
            "zigbee2mqtt_0x0017880104e45520",
            false,
            &mut registry,
            &publisher,
        )
        .await;
        apply(
            message(
                "zigbee2mqtt/bridge/response/device/remove",
                br#"{"data":{},"status":"error","error":"Failed to remove device (no response)","transaction":"irori-1"}"#,
            ),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        let why = answer.await.expect("answered").expect_err("refused");
        assert!(why.contains("no response"), "{why}");
        assert!(ops.lock().expect("not poisoned").is_empty());

        // Asked again with force, it's a request of its own with force set.
        let _answer = unpair_request(
            "zigbee2mqtt_0x0017880104e45520",
            true,
            &mut registry,
            &publisher,
        )
        .await;
        let published = publisher.published.lock().expect("not poisoned");
        assert_eq!(
            published.last().expect("a request").1,
            br#"{"force":true,"id":"0x0017880104e45520","transaction":"irori-2"}"#
        );
    }

    #[tokio::test]
    async fn the_controller_has_nothing_to_unpair_and_zigbee2mqtt_is_not_asked() {
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();

        let answer = unpair_request(
            "zigbee2mqtt_bridge_0x00124b0001020304",
            false,
            &mut registry,
            &publisher,
        )
        .await;

        // Done, with nothing asked of the network: removing the controller from the home
        // must not be something that can never succeed.
        assert_eq!(answer.await.expect("answered"), Ok(()));
        assert!(publisher.published.lock().expect("not poisoned").is_empty());
    }

    #[tokio::test]
    async fn bridge_info_opens_and_closes_the_permit_join_window() {
        let (ctx, host) = host::connect();
        let ops = record_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let info = |body: String| message("zigbee2mqtt/bridge/info", body.as_bytes());
        let end = now_ms() + 60_000;

        apply(
            info(r#"{"version": "2.14.2", "permit_join": false}"#.to_owned()),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        // Whoever opened it: Irori's button and the bridge's own switch both end up here.
        apply(
            info(format!(
                r#"{{"version": "2.14.2", "permit_join": true, "permit_join_end": {end}}}"#
            )),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        apply(
            info(r#"{"version": "2.14.2", "permit_join": false}"#.to_owned()),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        tokio::time::sleep(Duration::from_millis(20)).await;
        // Only the window: the map drawn from the same bridge info is another test's.
        let seen: Vec<String> = ops
            .lock()
            .expect("not poisoned")
            .iter()
            .filter(|said| !said.starts_with("network:"))
            .cloned()
            .collect();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(
            seen[0] == "permit_join open: Some(59)" || seen[0] == "permit_join open: Some(60)",
            "{seen:?}"
        );
        assert_eq!(seen[1], "permit_join open: None");
    }

    /// "Scan network" asks Zigbee2MQTT for its map once, stays open while it scans, and its
    /// answer (not anyone else's) draws who hears whom and closes it.
    #[tokio::test]
    async fn a_scan_asks_once_and_its_answer_draws_the_links() {
        let (ctx, host) = host::connect();
        let seen = record_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        apply(
            message(
                "zigbee2mqtt/bridge/devices",
                br#"[{"ieee_address":"0x01","type":"Coordinator"},
                     {"ieee_address":"0x02","type":"Router","friendly_name":"Lamp"}]"#,
            ),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        let (incoming, answer) = host::incoming_action(SCAN_NETWORK.to_owned());
        act(incoming, &mut registry, &publisher, &ctx).await;
        assert_eq!(answer.await.expect("answered"), Ok(()));
        // A second press while it scans doesn't ask again.
        let (again, answer) = host::incoming_action(SCAN_NETWORK.to_owned());
        act(again, &mut registry, &publisher, &ctx).await;
        assert_eq!(answer.await.expect("answered"), Ok(()));
        {
            let published = publisher.published.lock().expect("not poisoned");
            assert_eq!(published.len(), 1, "{published:?}");
            assert_eq!(published[0].0, "zigbee2mqtt/bridge/request/networkmap");
        }

        // Zigbee2MQTT's own frontend asking for a picture of the map: not Irori's answer, so the
        // scan goes on.
        apply(
            message(
                "zigbee2mqtt/bridge/response/networkmap",
                br#"{"status":"ok","data":{"type":"graphviz","value":"digraph G {}"}}"#,
            ),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert!(registry.scanning.is_some());

        apply(
            message(
                "zigbee2mqtt/bridge/response/networkmap",
                br#"{"status":"ok","transaction":"irori-scan-1","data":{"value":{"links":[
                    {"source":{"ieeeAddr":"0x02"},"target":{"ieeeAddr":"0x01"},
                     "lqi":200,"relationship":1}]}}}"#,
            ),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert!(registry.scanning.is_none());

        tokio::time::sleep(Duration::from_millis(20)).await;
        let seen = seen.lock().expect("not poisoned").clone();
        assert_eq!(
            seen,
            vec![
                // Irori, the coordinator and the lamp hung off it unmeasured.
                "network: 2 links, 0 measured".to_owned(),
                "scan_network open: Some(300)".to_owned(),
                "network: 2 links, 1 measured".to_owned(),
                "scan_network open: None".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn a_scan_cant_be_stopped() {
        let (ctx, _host) = host::connect();
        let (mut incoming, answer) = host::incoming_action(SCAN_NETWORK.to_owned());
        incoming.stop = true;
        act(
            incoming,
            &mut Registry::default(),
            &FakePublisher::default(),
            &ctx,
        )
        .await;
        assert!(answer.await.expect("answered").is_err());
    }

    #[tokio::test]
    async fn an_unknown_action_is_refused() {
        let (incoming, answer) = host::incoming_action("not_a_real_action".to_owned());
        let publisher = FakePublisher::default();

        handle_action(incoming, &publisher).await;

        let answered = answer.await.expect("answered rather than dropped");
        assert!(answered.is_err_and(|e| e.contains("not_a_real_action")));
        assert!(publisher.published.lock().expect("not poisoned").is_empty());
    }

    #[tokio::test]
    async fn a_service_call_publishes_the_right_json_schema_command() {
        let mut registry = Registry::default();
        registry.entities.insert(
            UniqueId::try_from("0x0017880104e45520_light").expect("valid"),
            Entity {
                device: None,
                topics: EntityTopics::Light(LightTopics::Json {
                    state_topic: "zigbee2mqtt/Living room lamp".to_owned(),
                    command_topic: "zigbee2mqtt/Living room lamp/set".to_owned(),
                }),
                last_state: None,
                last_on: None,
            },
        );
        let publisher = FakePublisher::default();
        let (incoming, answer) = host::incoming_call(ServiceCall {
            unique_id: UniqueId::try_from("0x0017880104e45520_light").expect("valid"),
            service: Service::LightTurnOn(LightTurnOn {
                brightness: Some(128),
                color_temp_kelvin: None,
                rgb: None,
            }),
            context: irori_types::Context {
                id: irori_types::ContextId::try_from("01K5B2Q9A1B2C3D4E5F6G7H8J9").expect("valid"),
                parent_id: None,
                origin: irori_types::Origin::System,
            },
        });

        route(incoming, &registry, &publisher).await;

        let answered = answer.await.expect("answered rather than dropped");
        assert_eq!(answered, Ok(()));
        let published = publisher.published.lock().expect("not poisoned");
        assert_eq!(published[0].0, "zigbee2mqtt/Living room lamp/set");
    }
}
