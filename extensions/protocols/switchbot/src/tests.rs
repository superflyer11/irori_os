//! The protocol against a fake SwitchBot cloud on a local port.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use irori_cloud::Secret;
use irori_protocol::host::{self, Reports};
use irori_protocol::{AvailabilityTarget, Health, IncomingCall, ProtocolError, ServiceError};
use irori_types::{
    Availability, Context, ContextId, DeviceDescription, LockCode, LockStatus, Origin, SensorValue,
    Service, ServiceCall, State, StateReport, UniqueId, Unmodeled,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::cloud::Cloud;
use crate::fake::{Answer, Fake};
use crate::settings::{Account, Settings};
use crate::{Timing, drive, sign};

const HUB: &str = "AABBCCDDEE01";
const METER: &str = "AABBCCDDEE02";
const LOCK: &str = "AABBCCDDEE03";

const FAST: Timing = Timing {
    recheck: Duration::from_millis(50),
    relist: Duration::from_secs(3600),
    min_gap: Duration::from_millis(20),
    per_device: Duration::ZERO,
    refused: Duration::from_secs(3600),
    heard: Duration::from_secs(600),
    confirm: Duration::from_secs(3600),
    now: noon,
};

/// 2026-10-24T12:00:00Z: the time of day doesn't change how the tests pace.
fn noon() -> u64 {
    1_792_843_200
}

#[derive(Debug, Default)]
struct Log {
    health: Vec<Health>,
    devices: Vec<DeviceDescription>,
    entities: Vec<UniqueId>,
    removed: Vec<UniqueId>,
    availability: Vec<(AvailabilityTarget, Availability)>,
    unmodeled: Vec<Unmodeled>,
    stored: BTreeMap<String, Value>,
}

struct World {
    calls: mpsc::Sender<IncomingCall>,
    reports: Reports,
    log: Arc<Mutex<Log>>,
    states: BTreeMap<String, StateReport>,
    _stop: watch::Sender<bool>,
    drive: tokio::task::JoinHandle<Result<(), ProtocolError>>,
}

fn account() -> Account {
    Account {
        token: Secret::from("the-token".to_owned()),
        secret: Secret::from("the-secret".to_owned()),
    }
}

fn settings() -> Settings {
    Settings {
        token: Some(account().token),
        secret: Some(account().secret),
        daily_calls: 5_000,
        bluetooth: false,
        bluetooth_adapter: 0,
    }
}

/// Starts the protocol against `fake`, with `stored` as what an earlier run kept.
async fn world(fake: Option<&Fake>, stored: BTreeMap<String, Value>, timing: Timing) -> World {
    world_hearing(fake, stored, timing, None).await
}

/// The same, with `radio` as its Bluetooth.
async fn world_hearing(
    fake: Option<&Fake>,
    stored: BTreeMap<String, Value>,
    timing: Timing,
    radio: Option<mpsc::Receiver<crate::ble::Radio>>,
) -> World {
    let (ctx, host) = host::connect();
    let log = Arc::new(Mutex::new(Log::default()));
    let recorded = Arc::clone(&log);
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
                    log.entities.push(entity.unique_id);
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetAvailability(target, availability, reply) => {
                    log.availability.push((target, availability));
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetHealth(health) => log.health.push(health),
                host::Op::RemoveDevice(id, reply) | host::Op::RemoveEntity(id, reply) => {
                    log.removed.push(id);
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetUnmodeled(unmodeled) => log.unmodeled = unmodeled,
                host::Op::SetWaiting(_)
                | host::Op::SuggestLayout(_)
                | host::Op::SetNetworks(_)
                | host::Op::SetActionOpen(_, _)
                | host::Op::SetAvailableActions(_)
                | host::Op::RecordHours(_, _, _) => {}
                host::Op::Load(key, reply) => {
                    let _ = reply.send(Ok(stored.get(&key).cloned()));
                }
                host::Op::Store(key, value, reply) => {
                    match value {
                        Some(value) => log.stored.insert(key, value),
                        None => log.stored.remove(&key),
                    };
                    let _ = reply.send(Ok(()));
                }
            }
        }
    });
    let cloud = fake.map(|fake| {
        Cloud::new(
            irori_cloud::client("irori-switchbot-test").expect("a client"),
            fake.base.clone(),
            account(),
        )
    });
    let settings = if cloud.is_some() {
        settings()
    } else {
        Settings {
            token: None,
            secret: None,
            daily_calls: 5_000,
            bluetooth: false,
            bluetooth_adapter: 0,
        }
    };
    let drive = tokio::spawn(drive(settings, ctx, cloud, radio, timing));
    World {
        calls: host.calls,
        reports: host.reports,
        log,
        states: BTreeMap::new(),
        _stop: host.stop,
        drive,
    }
}

impl World {
    async fn until<T>(&self, what: &str, mut check: impl FnMut(&Log) -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(found) = check(&self.log.lock().expect("log")) {
                return found;
            }
            assert!(tokio::time::Instant::now() < deadline, "never saw {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn health(&self, containing: &str) {
        self.until(&format!("health saying {containing:?}"), |log| {
            match log.health.last() {
                Some(Health::Degraded(why)) if why.contains(containing) => Some(()),
                _ => None,
            }
        })
        .await;
    }

    /// Waits for a state of the entity `id` that `check` accepts.
    async fn state(
        &mut self,
        id: &str,
        mut check: impl FnMut(&StateReport) -> bool,
    ) -> StateReport {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            for report in self.reports.drain() {
                self.states
                    .insert(report.unique_id.as_str().to_owned(), report);
            }
            if let Some(report) = self.states.get(id)
                && check(report)
            {
                return report.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "never saw a state for {id}"
            );
            tokio::select! {
                _ = self.reports.ready() => {}
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    }

    async fn ask(&self, entity: &str, service: Service) -> Result<(), ServiceError> {
        let (incoming, answer) = host::incoming_call(ServiceCall {
            unique_id: UniqueId::try_from(entity).expect("an entity id"),
            service,
            context: Context {
                id: context(),
                parent_id: None,
                origin: Origin::System,
            },
        });
        self.calls
            .send(incoming)
            .await
            .expect("the protocol is running");
        tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("a reply in time")
            .expect("the reply was sent")
    }

    async fn shutdown(self) {
        drop(self._stop);
        drop(self.calls);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.drive).await;
    }
}

fn context() -> ContextId {
    ContextId::try_from("01K5B2Q9A1B2C3D4E5F6G7H8J9").expect("context")
}

fn listing() -> Answer {
    Answer::ok(json!({
        "deviceList": [
            { "deviceId": METER.to_ascii_lowercase(), "deviceName": "Bedroom", "deviceType": "Meter", "hubDeviceId": HUB },
            { "deviceId": HUB, "deviceName": "Hall hub", "deviceType": "Hub Mini", "hubDeviceId": "000000000000" },
            { "deviceId": LOCK, "deviceName": "Front door", "deviceType": "Smart Lock Pro", "hubDeviceId": HUB },
            { "deviceId": "AABBCCDDEE04", "deviceName": "Desk lamp", "deviceType": "Color Bulb", "hubDeviceId": "000000000000" }
        ],
        "infraredRemoteList": [
            { "deviceId": "01-202310", "deviceName": "Living room TV", "remoteType": "TV", "hubDeviceId": HUB }
        ]
    }))
}

async fn home() -> Fake {
    let fake = Fake::start().await;
    fake.with(|state| {
        state.devices = Some(listing());
        state.status.insert(
            METER.into(),
            Answer::ok(
                json!({ "temperature": 21.5, "humidity": 40, "battery": 90, "version": "V2.1" }),
            ),
        );
        state.status.insert(
            LOCK.into(),
            Answer::ok(json!({ "lockState": "unlocked", "doorState": "closed", "battery": 80 })),
        );
    });
    fake
}

fn lock_status(report: &StateReport) -> Option<LockStatus> {
    match &report.state {
        Some(State::Lock(lock)) => Some(lock.state),
        _ => None,
    }
}

#[tokio::test]
async fn devices_in_the_account_are_described_through_their_hub_and_read() {
    let fake = home().await;
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;

    let devices = world
        .until("three devices", |log| {
            (log.devices.len() >= 3).then(|| log.devices.clone())
        })
        .await;
    assert_eq!(
        devices[0].unique_id.as_str(),
        HUB,
        "the hub is described first"
    );
    let meter = devices
        .iter()
        .find(|d| d.unique_id.as_str() == METER)
        .expect("the meter, its id upper case");
    assert_eq!(
        meter.via_device_unique_id.as_ref().map(UniqueId::as_str),
        Some(HUB)
    );
    assert_eq!(meter.manufacturer.as_deref(), Some("SwitchBot"));

    let temperature = world
        .state(&format!("{METER}:temperature"), |r| r.state.is_some())
        .await;
    assert!(matches!(
        temperature.state,
        Some(State::Sensor(ref sensor)) if sensor.value == SensorValue::Number(21.5)
    ));
    assert!(!temperature.replayed);
    let lock = world
        .state(&format!("{LOCK}:main"), |r| lock_status(r).is_some())
        .await;
    assert_eq!(lock_status(&lock), Some(LockStatus::Unlocked));

    // The bulb and the TV remote are listed as found but not usable.
    let unmodeled = world
        .until("two unmodeled", |log| {
            (log.unmodeled.len() == 2).then(|| log.unmodeled.clone())
        })
        .await;
    assert!(
        unmodeled
            .iter()
            .any(|u| u.platform.as_str() == "color_bulb")
    );
    assert!(
        unmodeled
            .iter()
            .any(|u| u.platform.as_str() == "infrared_remote")
    );

    // Every request is signed: the token, the time, a nonce, and their HMAC.
    let request = fake.requests().into_iter().next().expect("a request");
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("the-token")
    );
    let t: u128 = request.headers["t"].parse().expect("t in milliseconds");
    let expected = sign::sign(&account(), t, &request.headers["nonce"]);
    assert_eq!(request.headers.get("sign"), Some(&expected.sign));

    // The hub has nothing to read and isn't polled.
    assert!(!fake.requests().iter().any(|r| r.path.contains(HUB)));
    world
        .until("running", |log| {
            (log.health.last() == Some(&Health::Running)).then_some(())
        })
        .await;
    world.shutdown().await;
}

#[tokio::test]
async fn a_command_goes_out_and_the_device_is_read_again_on_its_behalf() {
    let fake = home().await;
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;
    let lock = format!("{LOCK}:main");
    world
        .state(&lock, |r| lock_status(r) == Some(LockStatus::Unlocked))
        .await;

    fake.with(|state| {
        state.status.insert(
            LOCK.into(),
            Answer::ok(json!({ "lockState": "locked", "doorState": "closed", "battery": 80 })),
        );
    });
    world
        .ask(&lock, Service::LockLock(LockCode::default()))
        .await
        .expect("SwitchBot took it");
    let command = fake
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .expect("a command");
    assert_eq!(command.path, format!("/v1.1/devices/{LOCK}/commands"));
    assert_eq!(
        command.body,
        json!({ "commandType": "command", "command": "lock", "parameter": "default" })
    );

    let report = world
        .state(&lock, |r| lock_status(r) == Some(LockStatus::Locked))
        .await;
    assert_eq!(
        report.caused_by,
        Some(context()),
        "the re-read is on behalf of the call"
    );
    world.shutdown().await;
}

#[tokio::test]
async fn an_offline_device_is_unavailable_and_its_command_says_so() {
    let fake = home().await;
    fake.with(|state| {
        state.status.insert(LOCK.into(), Answer::code(161));
        state.commands.insert(LOCK.into(), Answer::code(161));
    });
    let world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world
        .until("the lock unavailable", |log| {
            log.availability
                .iter()
                .any(|(target, availability)| {
                    matches!(target, AvailabilityTarget::Device(id) if id.as_str() == LOCK)
                        && *availability == Availability::Unavailable
                })
                .then_some(())
        })
        .await;
    let error = world
        .ask(
            &format!("{LOCK}:main"),
            Service::LockLock(LockCode::default()),
        )
        .await
        .expect_err("the lock is offline");
    assert_eq!(error, ServiceError::unavailable("the device is offline"));
    world.shutdown().await;
}

#[tokio::test]
async fn a_token_that_never_worked_is_reported_as_refused() {
    let fake = Fake::start().await;
    fake.with(|state| state.devices = Some(Answer::http(401)));
    let world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world.health("refused the token").await;
    world.shutdown().await;
}

#[tokio::test]
async fn a_refusal_after_the_token_worked_today_means_the_calls_ran_out() {
    let fake = Fake::start().await;
    fake.with(|state| state.devices = Some(Answer::http(401)));
    let today = noon() / 86_400;
    let ledger = json!({
        "budget": irori_cloud::Budget::new(irori_cloud::Period::Day, 5_000, noon()),
        "worked_on": today,
    });
    let world = world(
        Some(&fake),
        BTreeMap::from([("ledger".into(), ledger)]),
        FAST,
    )
    .await;
    world.health("used up").await;
    let stored = world
        .until("the ledger stored", |log| log.stored.get("ledger").cloned())
        .await;
    assert_eq!(
        stored["budget"]["spent"],
        json!(5_000),
        "the day counts as spent"
    );
    world.shutdown().await;
}

#[tokio::test]
async fn without_an_account_it_asks_for_the_token() {
    let world = world(None, BTreeMap::new(), FAST).await;
    world.health("Add the SwitchBot token").await;
    world.shutdown().await;
}

#[tokio::test]
async fn a_restart_on_a_spent_day_still_shows_the_last_readings() {
    // Home Assistant used up the day's calls, and Irori starts again: SwitchBot refuses even the
    // device list until midnight UTC. The devices and readings the last run kept show meanwhile.
    let fake = Fake::start().await;
    fake.with(|state| state.devices = Some(Answer::http(401)));
    let stored = BTreeMap::from([
        (
            "ledger".to_owned(),
            json!({
                "budget": irori_cloud::Budget::new(irori_cloud::Period::Day, 5_000, noon()),
                "worked_on": noon() / 86_400,
            }),
        ),
        (
            "devices".to_owned(),
            json!([
                {
                    "listed": { "id": METER, "name": "Bedroom", "device_type": "Meter", "hub": HUB },
                    "reading": { "temperature": 19.0 }
                },
                {
                    "listed": { "id": HUB, "name": "Hall hub", "device_type": "Hub Mini", "hub": null },
                    "reading": {}
                }
            ]),
        ),
    ]);
    let mut world = world(Some(&fake), stored, FAST).await;
    let report = world
        .state(&format!("{METER}:temperature"), |r| r.state.is_some())
        .await;
    assert!(report.replayed);
    let devices = world
        .until("both devices", |log| {
            (log.devices.len() == 2).then(|| log.devices.clone())
        })
        .await;
    assert_eq!(
        devices[0].unique_id.as_str(),
        HUB,
        "the hub first, as at a listing"
    );
    world.health("used up").await;
    world.shutdown().await;
}

#[tokio::test]
async fn a_hub_going_offline_takes_its_devices_with_it_and_says_so() {
    let fake = home().await;
    fake.with(|state| {
        state.status.insert(METER.into(), Answer::code(171));
        state.status.insert(LOCK.into(), Answer::code(171));
    });
    let world = world(Some(&fake), BTreeMap::new(), FAST).await;
    let down = |log: &Log, id: &str| {
        log.availability.iter().any(|(target, availability)| {
            matches!(target, AvailabilityTarget::Device(device) if device.as_str() == id)
                && *availability == Availability::Unavailable
        })
    };
    world
        .until("the meter and its hub unavailable", |log| {
            (down(log, METER) && down(log, HUB)).then_some(())
        })
        .await;
    world.health("The hub Hall hub is offline").await;

    // The hub is back: its devices answer again.
    fake.with(|state| {
        state.status.insert(
            METER.into(),
            Answer::ok(json!({ "temperature": 21.5, "humidity": 40, "battery": 90 })),
        );
        state.status.insert(
            LOCK.into(),
            Answer::ok(json!({ "lockState": "locked", "doorState": "closed", "battery": 80 })),
        );
    });
    world
        .until("running again", |log| {
            (log.health.last() == Some(&Health::Running)).then_some(())
        })
        .await;
    world.shutdown().await;
}

#[tokio::test]
async fn a_device_deleted_in_the_app_is_removed_at_the_next_listing() {
    let fake = home().await;
    let world = world(
        Some(&fake),
        BTreeMap::new(),
        Timing {
            relist: Duration::from_millis(200),
            ..FAST
        },
    )
    .await;
    world
        .until("the meter", |log| {
            log.devices
                .iter()
                .any(|d| d.unique_id.as_str() == METER)
                .then_some(())
        })
        .await;
    fake.with(|state| {
        state.devices = Some(Answer::ok(json!({
            "deviceList": [
                { "deviceId": HUB, "deviceName": "Hall hub", "deviceType": "Hub Mini", "hubDeviceId": "000000000000" },
                { "deviceId": LOCK, "deviceName": "Front door", "deviceType": "Smart Lock Pro", "hubDeviceId": HUB }
            ]
        })));
    });
    world
        .until("the meter removed", |log| {
            log.removed
                .iter()
                .any(|id| id.as_str() == METER)
                .then_some(())
        })
        .await;
    world.shutdown().await;
}

/// An advert from a Meter Pro CO2 with `mac`, saying 22.9 °C.
fn meter_advert(mac: &str) -> crate::ble::Advert {
    let mut data: Vec<u8> = (0..6)
        .map(|i| u8::from_str_radix(&mac[i * 2..i * 2 + 2], 16).expect("hex"))
        .collect();
    data.extend([0x3f, 0x4c, 0x09, 0x96, 0x3c, 0x00, 0x1a, 0x04, 0x4d, 0x20]);
    crate::ble::Advert {
        address: Some([0; 6]),
        manufacturer: BTreeMap::from([(crate::ble::advert::COMPANY, data)]),
        service: BTreeMap::from([(
            crate::ble::advert::SERVICE.to_owned(),
            vec![0x35, 0x00, 0x4c],
        )]),
        rssi: Some(-70),
    }
}

#[tokio::test]
async fn a_device_heard_nearby_is_read_from_its_adverts_and_not_polled() {
    let fake = home().await;
    fake.with(|state| {
        let mut list = listing();
        list.body["deviceList"]
            .as_array_mut()
            .expect("a list")
            .push(json!({ "deviceId": "AABBCCDDEE05", "deviceName": "Office", "deviceType": "MeterPro(CO2)", "hubDeviceId": "000000000000" }));
        state.devices = Some(list);
        state.status_delay = Duration::from_millis(200);
    });
    let (radio, heard) = mpsc::channel(8);
    let mut world = world_hearing(Some(&fake), BTreeMap::new(), FAST, Some(heard)).await;
    world
        .until("the office meter", |log| {
            log.devices
                .iter()
                .any(|d| d.unique_id.as_str() == "AABBCCDDEE05")
                .then_some(())
        })
        .await;
    radio
        .send(crate::ble::Radio::Advert(meter_advert("AABBCCDDEE05")))
        .await
        .expect("listening");
    // A neighbour's meter, not in the account, is theirs.
    radio
        .send(crate::ble::Radio::Advert(meter_advert("FFEEDDCCBB99")))
        .await
        .expect("listening");
    let co2 = world.state("AABBCCDDEE05:co2", |r| r.state.is_some()).await;
    assert!(matches!(
        co2.state,
        Some(State::Sensor(ref sensor)) if sensor.value == SensorValue::Number(1101.0)
    ));
    // The sweep reads the listed devices one at a time, each answer taking 200 ms; the office
    // meter, listed last and heard long before its turn, isn't asked.
    world
        .state(&format!("{LOCK}:main"), |r| lock_status(r).is_some())
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !fake
            .requests()
            .iter()
            .any(|r| r.path.contains("AABBCCDDEE05")),
        "a device heard nearby is not polled"
    );
    let neighbour = world
        .log
        .lock()
        .expect("log")
        .devices
        .iter()
        .any(|d| d.unique_id.as_str() == "FFEEDDCCBB99");
    assert!(!neighbour, "a neighbour's device is not taken");
    world.shutdown().await;
}

#[tokio::test]
async fn without_an_account_bluetooth_alone_finds_and_reads_devices() {
    let (radio, heard) = mpsc::channel(8);
    let mut world = world_hearing(None, BTreeMap::new(), FAST, Some(heard)).await;
    radio
        .send(crate::ble::Radio::Advert(meter_advert("AABBCCDDEE07")))
        .await
        .expect("listening");
    let temperature = world
        .state("AABBCCDDEE07:temperature", |r| r.state.is_some())
        .await;
    assert!(matches!(
        temperature.state,
        Some(State::Sensor(ref sensor)) if sensor.value == SensorValue::Number(22.9)
    ));
    let device = world
        .until("the meter described", |log| log.devices.first().cloned())
        .await;
    assert_eq!(device.model.as_deref(), Some("Meter Pro CO2"));
    world
        .until("running", |log| {
            (log.health.last() == Some(&Health::Running)).then_some(())
        })
        .await;

    // Bluetooth failing, with no account to fall back on, is trouble.
    radio
        .send(crate::ble::Radio::Failed(
            "no Bluetooth adapter found".into(),
        ))
        .await
        .expect("listening");
    world
        .health("Bluetooth is not working (no Bluetooth adapter found)")
        .await;

    // A retry that scans again is working again, before anything is heard.
    radio
        .send(crate::ble::Radio::Listening)
        .await
        .expect("listening");
    world
        .until("running again", |log| {
            (log.health.last() == Some(&Health::Running)).then_some(())
        })
        .await;
    world.shutdown().await;
}

/// Adverts aren't signed, so anything in range can announce any number of devices. The list
/// of devices only Bluetooth knows stops at `MAX_HEARD`, and the first ones heard are kept.
#[tokio::test]
async fn devices_heard_over_bluetooth_stop_at_the_most_that_are_kept() {
    let (radio, heard) = mpsc::channel(8);
    let world = world_hearing(None, BTreeMap::new(), FAST, Some(heard)).await;
    for n in 0..crate::MAX_HEARD + 20 {
        radio
            .send(crate::ble::Radio::Advert(meter_advert(&format!(
                "AABBCC{n:06X}"
            ))))
            .await
            .expect("listening");
    }
    // Handled in order, so once this is reported every advert before it has been taken in.
    radio
        .send(crate::ble::Radio::Failed("stopped for the test".into()))
        .await
        .expect("listening");
    world
        .health("Bluetooth is not working (stopped for the test)")
        .await;
    let described: std::collections::BTreeSet<String> = world
        .until("devices described", |log| {
            Some(
                log.devices
                    .iter()
                    .map(|device| device.unique_id.as_str().to_owned())
                    .collect(),
            )
        })
        .await;
    assert_eq!(described.len(), crate::MAX_HEARD);
    assert!(
        described.contains("AABBCC000000"),
        "the first heard is kept"
    );
    world.shutdown().await;
}

/// A set kept so each device is logged once says yes once per address, and stops at
/// `MAX_NOTED`: then nothing more is noted or logged, however many addresses come.
#[test]
fn the_log_once_sets_stop_at_the_most_they_hold() {
    let mut set = std::collections::BTreeSet::new();
    for n in 0..crate::MAX_NOTED {
        let mac = format!("AABBCC{n:06X}");
        assert!(crate::noted(&mut set, &mac, "test devices"), "{mac} is new");
        assert!(!crate::noted(&mut set, &mac, "test devices"), "{mac} again");
    }
    assert!(
        !crate::noted(&mut set, "112233445566", "test devices"),
        "full"
    );
    assert_eq!(set.len(), crate::MAX_NOTED);
    assert!(set.contains("AABBCC000000"), "the first is still there");
}

/// `count` devices only Bluetooth knows, as an earlier run saved them, last heard `ago` seconds
/// before noon: `AABBCC000000` onwards.
fn heard_devices(count: usize, ago: u64) -> Vec<Value> {
    (0..count)
        .map(|n| {
            json!({
                "listed": { "id": format!("AABBCC{n:06X}"), "name": "Meter", "device_type": "Meter", "hub": null },
                "reading": {},
                "from_cloud": false,
                "heard_at": noon() - ago
            })
        })
        .collect()
}

/// Sends each advert, then waits until every one has been taken in.
async fn hear_all(world: &World, radio: &mpsc::Sender<crate::ble::Radio>, macs: &[&str]) {
    for mac in macs {
        radio
            .send(crate::ble::Radio::Advert(meter_advert(mac)))
            .await
            .expect("listening");
    }
    // Handled in order, so once this is reported every advert before it has been taken in.
    radio
        .send(crate::ble::Radio::Failed("stopped for the test".into()))
        .await
        .expect("listening");
    world
        .health("Bluetooth is not working (stopped for the test)")
        .await;
    let mut log = world.log.lock().expect("log");
    log.health.clear();
}

/// How many times the device `id` was described.
fn times_described(world: &World, id: &str) -> usize {
    let log = world.log.lock().expect("log");
    log.devices
        .iter()
        .filter(|device| device.unique_id.as_str() == id)
        .count()
}

/// Devices the account lists, here as an earlier run saved them, don't count towards the most
/// devices kept that only Bluetooth knows.
#[tokio::test]
async fn devices_the_account_lists_dont_count_towards_the_most_heard() {
    let listed: Vec<Value> = (0..crate::MAX_HEARD + 44)
        .map(|n| {
            json!({
                "listed": { "id": format!("FFEEDD{n:06X}"), "name": "Meter", "device_type": "Meter", "hub": null },
                "reading": {},
                "from_cloud": true
            })
        })
        .collect();
    let stored = BTreeMap::from([("devices".to_owned(), json!(listed))]);
    let (radio, heard) = mpsc::channel(8);
    let world = world_hearing(None, stored, FAST, Some(heard)).await;
    let macs: Vec<String> = (0..crate::MAX_HEARD + 1)
        .map(|n| format!("AABBCC{n:06X}"))
        .collect();
    let macs: Vec<&str> = macs.iter().map(String::as_str).collect();
    hear_all(&world, &radio, &macs).await;
    let heard = {
        let log = world.log.lock().expect("log");
        log.devices
            .iter()
            .filter(|device| device.unique_id.as_str().starts_with("AABBCC"))
            .count()
    };
    assert_eq!(heard, crate::MAX_HEARD);
    world.shutdown().await;
}

/// A device someone added and the extension forgot while it wasn't running comes back when
/// heard again, even with the list full.
#[tokio::test]
async fn a_device_forgotten_before_a_restart_is_let_back_in_when_the_list_is_full() {
    let mut devices = heard_devices(crate::MAX_HEARD, 3_600);
    devices.push(json!({
        "listed": { "id": "AABBCCDDEEFF", "name": "Meter EEFF", "device_type": "Meter", "hub": null },
        "reading": {},
        "from_cloud": false,
        "heard_at": noon() - 2 * 86_400
    }));
    let stored = BTreeMap::from([("devices".to_owned(), json!(devices))]);
    let (radio, heard) = mpsc::channel(8);
    let world = world_hearing(None, stored, FAST, Some(heard)).await;
    hear_all(&world, &radio, &["AABBCCDDEEFF", "112233445566"]).await;
    assert_eq!(times_described(&world, "AABBCCDDEEFF"), 1, "let back in");
    assert_eq!(
        times_described(&world, "112233445566"),
        0,
        "a new one is not"
    );
    world.shutdown().await;
}

/// The list of forgotten devices is kept between runs.
#[tokio::test]
async fn forgotten_devices_are_let_back_in_after_a_restart() {
    let stored = BTreeMap::from([
        (
            "devices".to_owned(),
            json!(heard_devices(crate::MAX_HEARD, 3_600)),
        ),
        ("let_back".to_owned(), json!(["AABBCCDDEEFF"])),
    ]);
    let (radio, heard) = mpsc::channel(8);
    let world = world_hearing(None, stored, FAST, Some(heard)).await;
    hear_all(&world, &radio, &["AABBCCDDEEFF", "112233445566"]).await;
    assert_eq!(times_described(&world, "AABBCCDDEEFF"), 1, "let back in");
    assert_eq!(
        times_described(&world, "112233445566"),
        0,
        "a new one is not"
    );
    let log = Arc::clone(&world.log);
    world.shutdown().await;
    let log = log.lock().expect("log");
    assert_eq!(log.stored["let_back"], json!([]), "taken off once back");
}

/// The clock for the next test, which moves it on.
static LATER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn later() -> u64 {
    noon() + LATER.load(std::sync::atomic::Ordering::Relaxed)
}

/// With the list full, a device forgotten while running frees its place for a new one, and is
/// still let back in when heard again with the list full once more.
#[tokio::test]
async fn a_device_forgotten_while_running_frees_a_place_and_is_let_back_in() {
    // All heard an hour ago, the first a day less ten minutes ago.
    let mut devices = heard_devices(crate::MAX_HEARD, 3_600);
    devices[0]["heard_at"] = json!(noon() - 86_400 + 600);
    let stored = BTreeMap::from([("devices".to_owned(), json!(devices))]);
    let (radio, heard) = mpsc::channel(8);
    let timing = Timing { now: later, ..FAST };
    let world = world_hearing(None, stored, timing, Some(heard)).await;
    hear_all(&world, &radio, &["112233445566"]).await;
    assert_eq!(times_described(&world, "112233445566"), 0, "full");
    // Twenty minutes on, the first is past a day unheard and is forgotten at the next redraw,
    // every ten seconds.
    LATER.store(1_200, std::sync::atomic::Ordering::Relaxed);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while times_described(&world, "112233445566") == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no room came back");
        tokio::time::sleep(Duration::from_millis(200)).await;
        hear_all(&world, &radio, &["112233445566"]).await;
    }
    hear_all(&world, &radio, &["AABBCC000000", "665544332211"]).await;
    assert_eq!(times_described(&world, "AABBCC000000"), 2, "let back in");
    assert_eq!(times_described(&world, "665544332211"), 0, "full again");
    world.shutdown().await;
}

#[tokio::test]
async fn a_device_only_bluetooth_knew_is_forgotten_after_a_day_unheard() {
    let now = noon();
    let stored = BTreeMap::from([(
        "devices".to_owned(),
        json!([
            {
                "listed": { "id": "AABBCCDDEE08", "name": "Meter 0008", "device_type": "Meter", "hub": null },
                "reading": { "temperature": 21.0 },
                "from_cloud": false,
                "heard_at": now - 3_600
            },
            {
                "listed": { "id": "AABBCCDDEE09", "name": "Meter 0009", "device_type": "Meter", "hub": null },
                "reading": { "temperature": 18.0 },
                "from_cloud": false,
                "heard_at": now - 2 * 86_400
            }
        ]),
    )]);
    let (_radio, heard) = mpsc::channel(8);
    let mut world = world_hearing(None, stored, FAST, Some(heard)).await;
    world
        .state("AABBCCDDEE08:temperature", |r| r.state.is_some())
        .await;
    let log = Arc::clone(&world.log);
    world.shutdown().await;
    let log = log.lock().expect("log");
    let described: Vec<&str> = log.devices.iter().map(|d| d.unique_id.as_str()).collect();
    assert_eq!(
        described,
        ["AABBCCDDEE08"],
        "the one unheard for two days is not replayed"
    );
    let kept = &log.stored["devices"];
    assert_eq!(kept.as_array().map(Vec::len), Some(1), "{kept:#}");
    assert_eq!(kept[0]["listed"]["id"], "AABBCCDDEE08");
}

#[tokio::test]
async fn a_device_that_keeps_answering_152_asks_for_one_fresh_list_not_one_each_time() {
    let fake = home().await;
    fake.with(|state| {
        state.status.insert(LOCK.into(), Answer::code(152));
    });
    let world = world(Some(&fake), BTreeMap::new(), FAST).await;
    let lock = format!("{LOCK}:main");
    let reads = || {
        fake.requests()
            .iter()
            .filter(|r| r.method == "GET" && r.path.contains(LOCK))
            .count()
    };
    world
        .until("the first read", |_| (reads() >= 1).then_some(()))
        .await;
    // Each command is followed by a read, which SwitchBot answers with 152 again.
    for _ in 0..3 {
        world
            .ask(&lock, Service::LockLock(LockCode::default()))
            .await
            .expect("SwitchBot took it");
    }
    world
        .until("the re-reads", |_| (reads() >= 4).then_some(()))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let lists = fake
        .requests()
        .iter()
        .filter(|r| r.path == "/v1.1/devices")
        .count();
    assert_eq!(
        lists, 2,
        "the first list, and one more for the missing device"
    );
    world.shutdown().await;
}

/// An advert from the front door's Lock Pro saying it's locked and the door closed, from no
/// address the radio could check: what anyone nearby could broadcast on a Mac.
fn locked_advert() -> crate::ble::Advert {
    let mut data: Vec<u8> = (0..6)
        .map(|i| u8::from_str_radix(&LOCK[i * 2..i * 2 + 2], 16).expect("hex"))
        .collect();
    data.extend([0x1d, 0x82, 0x08, 0x64, 0x00, 0x00]);
    crate::ble::Advert {
        address: Some([0; 6]),
        manufacturer: BTreeMap::from([(crate::ble::advert::COMPANY, data)]),
        service: BTreeMap::from([(
            crate::ble::advert::SERVICE.to_owned(),
            vec![0x24, 0x80, 0x64],
        )]),
        rssi: Some(-60),
    }
}

#[tokio::test]
async fn a_lock_whose_adverts_the_cloud_contradicts_goes_by_the_cloud() {
    // The cloud says the front door is unlocked.
    let fake = home().await;
    let (radio, heard) = mpsc::channel(8);
    // Ten seconds before midnight UTC, so the day's calls allow polling every few milliseconds.
    fn late() -> u64 {
        noon() + 43_190
    }
    let timing = Timing {
        confirm: Duration::from_millis(300),
        now: late,
        ..FAST
    };
    let mut world = world_hearing(Some(&fake), BTreeMap::new(), timing, Some(heard)).await;
    let lock = format!("{LOCK}:main");
    world
        .state(&lock, |r| lock_status(r) == Some(LockStatus::Unlocked))
        .await;

    // Something nearby says it's locked: believed at first.
    radio
        .send(crate::ble::Radio::Advert(locked_advert()))
        .await
        .expect("listening");
    world
        .state(&lock, |r| lock_status(r) == Some(LockStatus::Locked))
        .await;
    // Though heard nearby, the lock is still read from the cloud, which wins.
    world
        .state(&lock, |r| lock_status(r) == Some(LockStatus::Unlocked))
        .await;

    // The same advert again changes nothing now. (The cloud is slowed down so that only the
    // advert could change what's reported meanwhile.)
    fake.with(|state| state.status_delay = Duration::from_secs(2));
    tokio::time::sleep(Duration::from_millis(100)).await;
    radio
        .send(crate::ble::Radio::Advert(locked_advert()))
        .await
        .expect("listening");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let reports = world.reports.drain();
    assert!(
        !reports
            .iter()
            .any(|r| r.unique_id.as_str() == lock && lock_status(r) == Some(LockStatus::Locked)),
        "an advert the cloud contradicted is left out"
    );
    world.shutdown().await;
}
