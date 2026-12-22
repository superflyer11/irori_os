//! The protocol against a fake printer on loopback. Nothing here reaches the real network.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use irori_protocol::host::{self, Reports};
use irori_protocol::{Health, IncomingCall, ProtocolError, ServiceError, ServiceErrorCode};
use irori_types::{
    AttributeKey, Attributes, Availability, Context, ContextId, DeviceDescription,
    EntityDescription, LightTurnOn, NumberSetValue, Origin, SensorValue, Service, ServiceCall,
    State, UniqueId,
};
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::drive;
use crate::fake::{Fake, Version};
use crate::link::{MOST_MESSAGE, Timing};
use crate::settings::Settings;

/// Made up: no printer has it.
const SERIAL: &str = "00TEST0000000001";
const CODE: &str = "24681357";

fn settings(fake: &Fake, code: &str, certificate: Option<&str>) -> Settings {
    serde_json::from_value(json!({
        "host": "127.0.0.1", "port": fake.port, "serial": SERIAL,
        "access_code": code, "certificate": certificate,
    }))
    .expect("valid settings")
}

/// A print under way, with one filament unit: two filaments and an empty slot.
fn printing() -> serde_json::Value {
    json!({
        "gcode_state": "RUNNING", "mc_percent": 40, "mc_remaining_time": 75,
        "layer_num": 12, "total_layer_num": 120, "nozzle_temper": 219.5, "bed_temper": 60.0,
        "ams": { "ams": [{ "id": "0", "tray": [
            { "id": "0", "tray_type": "PLA", "tray_color": "00AE42FF", "remain": 80 },
            { "id": "1", "tray_type": "PETG", "tray_color": "FFFFFFFF", "remain": -1 },
            { "id": "2" },
        ]}]},
    })
}

#[derive(Debug, Default)]
struct Log {
    health: Vec<Health>,
    availability: Vec<Availability>,
    devices: Vec<DeviceDescription>,
    entities: Vec<EntityDescription>,
    removed_entities: Vec<UniqueId>,
    stored: Vec<serde_json::Value>,
}

struct World {
    calls: mpsc::Sender<IncomingCall>,
    reports: Reports,
    log: Arc<Mutex<Log>>,
    /// Kept so `next_call` doesn't see the stop channel close and end the run.
    _stop: watch::Sender<bool>,
    drive: tokio::task::JoinHandle<Result<(), ProtocolError>>,
}

/// Starts the protocol. `remembered` is the certificate its store already holds, if any.
async fn world(settings: Settings, remembered: Option<&str>) -> World {
    let (ctx, host) = irori_protocol::host::connect();
    let log = Arc::new(Mutex::new(Log::default()));
    let recorded = Arc::clone(&log);
    let kept = remembered.map(|print| json!({ "serial": SERIAL, "fingerprint": print }));
    let mut ops = host.ops;
    tokio::spawn(async move {
        while let Some(op) = ops.recv().await {
            let mut log = recorded.lock().expect("log");
            match op {
                host::Op::DescribeDevice(device, reply) => {
                    log.devices.push(device);
                    let _ = reply.send(Ok(()));
                }
                host::Op::DescribeEntity(entity, reply) => {
                    log.entities.push(entity);
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetAvailability(_, availability, reply) => {
                    log.availability.push(availability);
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetHealth(health) => log.health.push(health),
                host::Op::Load(_, reply) => {
                    let _ = reply.send(Ok(kept.clone()));
                }
                host::Op::Store(_, value, reply) => {
                    log.stored.extend(value);
                    let _ = reply.send(Ok(()));
                }
                host::Op::RemoveEntity(unique_id, reply) => {
                    log.removed_entities.push(unique_id);
                    let _ = reply.send(Ok(()));
                }
                host::Op::RemoveDevice(_, reply) => {
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetWaiting(_)
                | host::Op::SetUnmodeled(_)
                | host::Op::SuggestLayout(_)
                | host::Op::SetActionOpen(_, _)
                | host::Op::SetAvailableActions(_)
                | host::Op::SetNetworks(_) => {}
            }
        }
    });
    let timing = Timing {
        first: Duration::from_millis(20),
        longest: Duration::from_millis(100),
        steady: Duration::from_secs(30),
    };
    World {
        calls: host.calls,
        reports: host.reports,
        log,
        _stop: host.stop,
        drive: tokio::spawn(drive(settings, ctx, timing)),
    }
}

/// Waits until `check` holds, or fails after five seconds.
async fn until(what: &str, check: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

impl World {
    async fn until(&self, what: &str, check: impl Fn(&Log) -> bool) {
        until(what, || check(&self.log.lock().expect("log"))).await;
    }

    /// The last health said, once one holding `text` has been.
    async fn health(&self, text: &str) -> String {
        let said = |log: &Log| match log.health.last() {
            Some(Health::Degraded(why)) if why.contains(text) => Some(why.clone()),
            _ => None,
        };
        self.until(text, |log| said(log).is_some()).await;
        said(&self.log.lock().expect("log")).expect("just seen")
    }

    /// Collects reports until `id` has one, and returns every state reported on the way.
    async fn states(&self, id: &str) -> BTreeMap<String, Option<State>> {
        self.reports_until(id)
            .await
            .into_iter()
            .map(|(k, (state, _))| (k, state))
            .collect()
    }

    /// Collects reports (state and attributes) until `id` has one.
    async fn reports_until(&self, id: &str) -> BTreeMap<String, (Option<State>, Attributes)> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut seen = BTreeMap::new();
        loop {
            for report in self.reports.drain() {
                seen.insert(
                    report.unique_id.as_str().to_owned(),
                    (report.state, report.attributes),
                );
            }
            if seen.contains_key(&format!("{SERIAL}-{id}")) {
                return seen;
            }
            tokio::select! {
                _ = self.reports.ready() => {}
                _ = tokio::time::sleep_until(deadline) => panic!("no report for {id}; got {seen:?}"),
            }
        }
    }

    /// Sends a service call for `{SERIAL}-{suffix}` and awaits the protocol's reply.
    async fn call(&self, suffix: &str, service: Service) -> Result<(), ServiceError> {
        let (incoming, answer) = irori_protocol::host::incoming_call(ServiceCall {
            unique_id: UniqueId::try_from(format!("{SERIAL}-{suffix}")).expect("id"),
            service,
            context: Context {
                id: ContextId::try_from("01K5B2Q9A1B2C3D4E5F6G7H8J9").expect("context"),
                parent_id: None,
                origin: Origin::System,
            },
        });
        self.calls.send(incoming).await.expect("running");
        tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("in time")
            .expect("sent")
    }
}

fn binary(states: &BTreeMap<String, Option<State>>, id: &str) -> Option<bool> {
    match states.get(&format!("{SERIAL}-{id}"))? {
        Some(State::BinarySensor(sensor)) => Some(sensor.on),
        _ => None,
    }
}

fn light_on(states: &BTreeMap<String, Option<State>>, id: &str) -> Option<bool> {
    match states.get(&format!("{SERIAL}-{id}"))? {
        Some(State::Light(light)) => Some(light.on),
        _ => None,
    }
}

fn target_number(states: &BTreeMap<String, Option<State>>, id: &str) -> Option<f64> {
    match states.get(&format!("{SERIAL}-{id}"))? {
        Some(State::Number(number)) => Some(number.value),
        _ => None,
    }
}

fn number(states: &BTreeMap<String, Option<State>>, id: &str) -> Option<f64> {
    match states.get(&format!("{SERIAL}-{id}"))? {
        Some(State::Sensor(sensor)) => match sensor.value {
            SensorValue::Number(number) => Some(number),
            SensorValue::Text(_) => None,
        },
        _ => None,
    }
}

fn text(states: &BTreeMap<String, Option<State>>, id: &str) -> Option<String> {
    match states.get(&format!("{SERIAL}-{id}"))? {
        Some(State::Sensor(sensor)) => match &sensor.value {
            SensorValue::Text(text) => Some(text.clone()),
            SensorValue::Number(_) => None,
        },
        _ => None,
    }
}

#[tokio::test]
async fn a_printer_is_described_and_a_partial_report_changes_only_what_it_names() {
    let fake = Fake::start(SERIAL, CODE).await;
    let world = world(settings(&fake, CODE, None), None).await;
    // It signs in, listens to the printer's reports and asks for the whole status, once.
    until("the status request", || fake.requests() == 1).await;
    {
        let seen = fake.seen.lock().expect("seen");
        assert_eq!(seen.codes, [CODE]);
        assert_eq!(seen.subscribed, [format!("device/{SERIAL}/report")]);
        assert_eq!(seen.requests[0].0, format!("device/{SERIAL}/request"));
        assert!(seen.requests[0].1.contains(r#""command":"pushall""#));
    }

    fake.report(printing());
    let states = world.states("unit0-slot2").await;
    assert_eq!(text(&states, "state").as_deref(), Some("printing"));
    assert_eq!(number(&states, "progress"), Some(40.0));
    assert_eq!(number(&states, "remaining"), Some(75.0));
    assert_eq!(number(&states, "layer"), Some(12.0));
    assert_eq!(number(&states, "layers"), Some(120.0));
    assert_eq!(number(&states, "nozzle"), Some(219.5));
    assert_eq!(number(&states, "bed"), Some(60.0));
    assert_eq!(text(&states, "unit0-slot0").as_deref(), Some("PLA"));
    assert_eq!(text(&states, "unit0-slot1").as_deref(), Some("PETG"));
    assert_eq!(text(&states, "unit0-slot2").as_deref(), Some("empty"));
    {
        let log = world.log.lock().expect("log");
        assert_eq!(log.devices.len(), 1);
        assert_eq!(log.devices[0].unique_id.as_str(), SERIAL);
        // 20 printer-level entities + 4 unit0 environment/drying + 3 unit0 slots.
        assert_eq!(log.entities.len(), 27);
        assert_eq!(log.health, [Health::Running]);
        // The certificate it signed in with is remembered for next time.
        assert_eq!(
            log.stored,
            [json!({ "serial": SERIAL, "fingerprint": fake.fingerprint })]
        );
    }

    // The printer then says only what changed. The rest keeps what it had: nothing else is
    // reported, and nothing is reported as unknown.
    fake.report(json!({ "mc_percent": 41 }));
    fake.report(json!({ "layer_num": 13 }));
    let states = world.states("layer").await;
    assert_eq!(number(&states, "progress"), Some(41.0));
    assert_eq!(number(&states, "layer"), Some(13.0));
    assert_eq!(states.len(), 2, "{states:?}");
    assert_eq!(world.log.lock().expect("log").entities.len(), 27);
    world.drive.abort();
}

/// Real printers show an X.509 version 1 certificate, which webpki refuses to read. The
/// handshake is still checked against its key, and the printer is read as usual.
#[tokio::test]
async fn a_printer_showing_a_version_1_certificate_is_read() {
    let fake = Fake::start_with(SERIAL, CODE, Version::One).await;
    let world = world(settings(&fake, CODE, None), None).await;
    until("the status request", || fake.requests() == 1).await;
    fake.report(printing());
    let states = world.states("unit0-slot2").await;
    assert_eq!(text(&states, "state").as_deref(), Some("printing"));
    let log = world.log.lock().expect("log");
    assert_eq!(log.health, [Health::Running]);
    assert_eq!(
        log.stored,
        [json!({ "serial": SERIAL, "fingerprint": fake.fingerprint })]
    );
    drop(log);
    world.drive.abort();
}

#[tokio::test]
async fn a_different_certificate_gets_no_access_code() {
    let fake = Fake::start(SERIAL, CODE).await;
    let other = "00".repeat(32);
    // Another certificate was remembered for this printer.
    let first = world(settings(&fake, CODE, None), Some(&other)).await;
    let why = first.health("different certificate").await;
    assert!(why.contains(&fake.fingerprint), "{why}");
    assert!(!why.contains(CODE), "{why}");
    // Typing a fingerprint that isn't the printer's is refused the same way.
    let typed = world(settings(&fake, CODE, Some(&other)), None).await;
    typed.health("different certificate").await;
    assert!(fake.seen.lock().expect("seen").codes.is_empty());
    assert!(first.log.lock().expect("log").devices.is_empty());
    first.drive.abort();
    typed.drive.abort();

    // Typing the fingerprint it was shown takes the new certificate, and remembers it.
    let world = world(settings(&fake, CODE, Some(&fake.fingerprint)), Some(&other)).await;
    until("the status request", || fake.requests() == 1).await;
    world
        .until("the certificate kept", |log| !log.stored.is_empty())
        .await;
    let stored = world.log.lock().expect("log").stored.clone();
    assert_eq!(
        stored,
        [json!({ "serial": SERIAL, "fingerprint": fake.fingerprint })]
    );
    world.drive.abort();
}

/// Trust on first use holds for the rest of the run: once the printer took the access code,
/// only the certificate it showed then gets it, even when nothing was remembered before.
#[tokio::test]
async fn after_a_drop_a_different_certificate_gets_no_access_code() {
    let fake = Fake::start(SERIAL, CODE).await;
    // Nothing remembered and nothing typed: the first certificate shown is taken.
    let world = world(settings(&fake, CODE, None), None).await;
    until("the status request", || fake.requests() == 1).await;
    world
        .until("the certificate kept", |log| !log.stored.is_empty())
        .await;

    // Something else answers at the printer's address after the connection drops.
    let other = fake.new_certificate();
    fake.hang_up();
    let why = world.health("different certificate").await;
    assert!(why.contains(&other), "{why}");
    // Long enough for a few more tries, each refused before the access code goes out.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.seen.lock().expect("seen").codes, [CODE]);
    let log = world.log.lock().expect("log");
    assert_eq!(
        log.stored,
        [json!({ "serial": SERIAL, "fingerprint": fake.fingerprint })]
    );
    assert!(
        !log.health
            .iter()
            .skip(1)
            .any(|health| *health == Health::Running)
    );
    drop(log);
    world.drive.abort();
}

#[tokio::test]
async fn a_wrong_access_code_says_so_without_repeating_it() {
    let fake = Fake::start(SERIAL, CODE).await;
    let world = world(settings(&fake, "13572468", None), None).await;
    let why = world.health("rejected the access code").await;
    assert!(!why.contains("13572468"), "{why}");
    let log = world.log.lock().expect("log");
    assert!(log.devices.is_empty());
    // A certificate is only remembered once its printer took the access code.
    assert!(log.stored.is_empty());
    world.drive.abort();
}

#[tokio::test]
async fn a_dropped_connection_is_unavailable_until_the_printer_is_back() {
    let fake = Fake::start(SERIAL, CODE).await;
    let world = world(settings(&fake, CODE, None), None).await;
    until("the status request", || fake.requests() == 1).await;
    fake.report(printing());
    world.states("unit0-slot2").await;

    fake.hang_up();
    world
        .until("unavailable", |log| {
            log.availability == [Availability::Unavailable]
        })
        .await;
    world.health("cannot be reached").await;

    // It connects again by itself, and asks for the whole status again.
    until("the second status request", || fake.requests() == 2).await;
    fake.report(json!({ "gcode_state": "PAUSE" }));
    let states = world.states("unit0-slot2").await;
    assert_eq!(text(&states, "state").as_deref(), Some("paused"));
    // What the printer said before the drop is kept, and said again.
    assert_eq!(number(&states, "progress"), Some(40.0));
    let log = world.log.lock().expect("log");
    assert_eq!(
        log.availability,
        [Availability::Unavailable, Availability::Available]
    );
    assert_eq!(log.health.last(), Some(&Health::Running));
    assert_eq!(log.devices.len(), 1);
    world.drive.abort();
}

#[tokio::test]
async fn a_message_over_the_size_limit_is_said_and_the_connection_recovers() {
    let fake = Fake::start(SERIAL, CODE).await;
    let world = world(settings(&fake, CODE, None), None).await;
    until("the status request", || fake.requests() == 1).await;
    fake.raw(vec![b' '; MOST_MESSAGE + 1]);
    world.health("over the").await;
    until("the second status request", || fake.requests() == 2).await;
    world.drive.abort();
}

#[tokio::test]
async fn new_sensors_hms_and_ams_environment_are_reported() {
    let fake = Fake::start(SERIAL, CODE).await;
    let world = world(settings(&fake, CODE, None), None).await;
    until("the status request", || fake.requests() == 1).await;

    fake.report(json!({
        "gcode_state": "RUNNING",
        "stg_cur": 1,
        "chamber_temper": 37.5,
        "nozzle_target_temper": 220,
        "bed_target_temper": 60,
        "cooling_fan_speed": "15",
        "big_fan1_speed": "9",
        "big_fan2_speed": "3",
        "home_flag": 0x0080_0007u32,
        "lights_report": [{ "node": "chamber_light", "mode": "on" }],
        "hms": [{ "attr": 0x0300_0100u32, "code": 0x0001_0007u32 }],
        "ams": {
            "ams_exist_bits": "1",
            "ams": [{
                "id": "0",
                "humidity": "4",
                "humidity_raw": "32",
                "temp": "28.5",
                "dry_time": 90,
                "tray": [{ "id": "0", "tray_type": "PLA" }],
            }]
        }
    }));

    let reports = world.reports_until("unit0-slot0").await;
    let states: BTreeMap<String, Option<State>> = reports
        .iter()
        .map(|(k, (s, _))| (k.clone(), s.clone()))
        .collect();
    assert_eq!(text(&states, "stage").as_deref(), Some("auto_bed_leveling"));
    assert_eq!(number(&states, "chamber"), Some(37.5));
    assert_eq!(target_number(&states, "nozzle_target"), Some(220.0));
    assert_eq!(target_number(&states, "bed_target"), Some(60.0));
    assert_eq!(number(&states, "cooling_fan"), Some(100.0));
    assert_eq!(number(&states, "aux_fan"), Some(60.0));
    assert_eq!(number(&states, "chamber_fan"), Some(20.0));
    assert_eq!(binary(&states, "door"), Some(true));
    assert_eq!(binary(&states, "hms"), Some(true));
    assert_eq!(light_on(&states, "chamber_light"), Some(true));
    assert_eq!(number(&states, "unit0-temp"), Some(28.5));
    assert_eq!(number(&states, "unit0-humidity"), Some(32.0));
    assert_eq!(binary(&states, "unit0-drying"), Some(true));
    assert_eq!(number(&states, "unit0-dry_time"), Some(90.0));

    let hms_attrs = &reports[&format!("{SERIAL}-hms")].1;
    assert_eq!(
        hms_attrs.get(&AttributeKey::try_from("count").expect("key")),
        Some(&json!(1))
    );
    assert_eq!(
        hms_attrs.get(&AttributeKey::try_from("codes").expect("key")),
        Some(&json!(["HMS_0300-0100-0001-0007"]))
    );
    let humidity_attrs = &reports[&format!("{SERIAL}-unit0-humidity")].1;
    assert_eq!(
        humidity_attrs.get(&AttributeKey::try_from("index").expect("key")),
        Some(&json!(4))
    );

    // Clearing HMS errors and finishing drying updates the binary sensors to false.
    fake.report(json!({
        "hms": [],
        "home_flag": 0u32,
        "lights_report": [{ "node": "chamber_light", "mode": "off" }],
        "ams": { "ams": [{ "id": "0", "dry_time": 0 }] }
    }));
    let states = world.states("unit0-dry_time").await;
    assert_eq!(binary(&states, "hms"), Some(false));
    assert_eq!(binary(&states, "door"), Some(false));
    assert_eq!(light_on(&states, "chamber_light"), Some(false));
    assert_eq!(binary(&states, "unit0-drying"), Some(false));
    assert_eq!(number(&states, "unit0-dry_time"), Some(0.0));
    world.drive.abort();
}

#[tokio::test]
async fn controls_publish_expected_mqtt_payloads() {
    let fake = Fake::start(SERIAL, CODE).await;
    let world = world(settings(&fake, CODE, None), None).await;
    until("the status request", || fake.requests() == 1).await;
    world
        .until("running", |log| log.health.last() == Some(&Health::Running))
        .await;

    world
        .call("pause", Service::ButtonPress)
        .await
        .expect("pause");
    world
        .call("resume", Service::ButtonPress)
        .await
        .expect("resume");
    world
        .call("stop", Service::ButtonPress)
        .await
        .expect("stop");
    world
        .call(
            "chamber_light",
            Service::LightTurnOn(LightTurnOn::default()),
        )
        .await
        .expect("light on");
    world
        .call("chamber_light", Service::LightTurnOff)
        .await
        .expect("light off");
    world
        .call(
            "nozzle_target",
            Service::NumberSetValue(NumberSetValue { value: 220.0 }),
        )
        .await
        .expect("nozzle target");
    world
        .call(
            "bed_target",
            Service::NumberSetValue(NumberSetValue { value: 65.0 }),
        )
        .await
        .expect("bed target");

    until("all 7 commands published", || fake.requests() == 8).await;
    let topic = format!("device/{SERIAL}/request");
    let requests: Vec<(String, serde_json::Value)> = fake
        .seen
        .lock()
        .expect("seen")
        .requests
        .iter()
        .skip(1)
        .map(|(t, p)| (t.clone(), serde_json::from_str(p).expect("json")))
        .collect();
    assert_eq!(requests.len(), 7);
    for (t, _) in &requests {
        assert_eq!(t, &topic);
    }
    assert_eq!(requests[0].1["print"]["command"], "pause");
    assert_eq!(requests[0].1["print"]["sequence_id"], "1");
    assert_eq!(requests[1].1["print"]["command"], "resume");
    assert_eq!(requests[1].1["print"]["sequence_id"], "2");
    assert_eq!(requests[2].1["print"]["command"], "stop");
    assert_eq!(requests[2].1["print"]["sequence_id"], "3");
    assert_eq!(requests[3].1["system"]["command"], "ledctrl");
    assert_eq!(requests[3].1["system"]["led_node"], "chamber_light");
    assert_eq!(requests[3].1["system"]["led_mode"], "on");
    assert_eq!(requests[4].1["system"]["command"], "ledctrl");
    assert_eq!(requests[4].1["system"]["led_node"], "chamber_light");
    assert_eq!(requests[4].1["system"]["led_mode"], "off");
    assert_eq!(requests[5].1["print"]["command"], "gcode_line");
    assert_eq!(requests[5].1["print"]["param"], "M104 S220\n");
    assert_eq!(requests[6].1["print"]["command"], "gcode_line");
    assert_eq!(requests[6].1["print"]["param"], "M140 S65\n");
    world.drive.abort();
}

#[tokio::test]
async fn unsupported_out_of_bounds_and_disconnected_commands_are_refused() {
    let fake = Fake::start(SERIAL, CODE).await;
    // Wrong access code keeps the printer disconnected.
    let disconnected = world(settings(&fake, "13572468", None), None).await;
    disconnected.health("rejected the access code").await;
    let err = disconnected
        .call("pause", Service::ButtonPress)
        .await
        .expect_err("unavailable");
    assert_eq!(err.code, ServiceErrorCode::Unavailable);
    disconnected.drive.abort();

    let world = world(settings(&fake, CODE, None), None).await;
    until("the status request", || fake.requests() == 1).await;
    world
        .until("running", |log| log.health.last() == Some(&Health::Running))
        .await;

    let err = world
        .call("state", Service::SwitchTurnOff)
        .await
        .expect_err("unsupported");
    assert_eq!(err.code, ServiceErrorCode::Failed);

    let err = world
        .call(
            "nozzle_target",
            Service::NumberSetValue(NumberSetValue { value: 350.0 }),
        )
        .await
        .expect_err("too hot");
    assert_eq!(err.code, ServiceErrorCode::Failed);

    let err = world
        .call(
            "bed_target",
            Service::NumberSetValue(NumberSetValue { value: 150.0 }),
        )
        .await
        .expect_err("too hot");
    assert_eq!(err.code, ServiceErrorCode::Failed);

    // None of the refused commands were published.
    assert_eq!(fake.requests(), 1);
    world.drive.abort();
}

#[tokio::test]
async fn detached_ams_unit_entities_are_removed_cleanly() {
    let fake = Fake::start(SERIAL, CODE).await;
    let world = world(settings(&fake, CODE, None), None).await;
    until("the status request", || fake.requests() == 1).await;

    // Two AMS units attached.
    fake.report(json!({
        "gcode_state": "IDLE",
        "ams": {
            "ams_exist_bits": "3",
            "ams": [
                { "id": "0", "temp": "25.0", "tray": [{ "id": "0", "tray_type": "PLA" }] },
                { "id": "1", "temp": "26.0", "tray": [{ "id": "0", "tray_type": "PETG" }] },
            ]
        }
    }));
    world.states("unit1-slot0").await;

    // Detach unit 1.
    fake.report(json!({
        "ams": {
            "ams_exist_bits": "1",
            "ams": [
                { "id": "0", "temp": "25.5", "tray": [{ "id": "0", "tray_type": "PLA" }] },
            ]
        }
    }));
    world
        .until("unit 1 entities removed", |log| {
            log.removed_entities.len() == 5
        })
        .await;
    let removed: Vec<String> = world
        .log
        .lock()
        .expect("log")
        .removed_entities
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    assert_eq!(
        removed,
        [
            format!("{SERIAL}-unit1-temp"),
            format!("{SERIAL}-unit1-humidity"),
            format!("{SERIAL}-unit1-drying"),
            format!("{SERIAL}-unit1-dry_time"),
            format!("{SERIAL}-unit1-slot0"),
        ]
    );

    // Reattaching unit 1 reports its states fresh again.
    fake.report(json!({
        "ams": {
            "ams_exist_bits": "3",
            "ams": [
                { "id": "0", "temp": "25.5", "tray": [{ "id": "0", "tray_type": "PLA" }] },
                { "id": "1", "temp": "27.0", "tray": [{ "id": "0", "tray_type": "ABS" }] },
            ]
        }
    }));
    let states = world.states("unit1-slot0").await;
    assert_eq!(number(&states, "unit1-temp"), Some(27.0));
    assert_eq!(text(&states, "unit1-slot0").as_deref(), Some("ABS"));
    world.drive.abort();
}

#[test]
fn each_run_has_its_own_client_id() {
    let (one, two) = (crate::link::client_id(), crate::link::client_id());
    assert_ne!(one, two);
    // MQTT 3.1.1 only promises client ids up to 23 characters.
    assert!(one.len() <= 23 && one.starts_with("irori-"), "{one}");
}
