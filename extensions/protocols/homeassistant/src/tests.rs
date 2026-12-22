//! The extension against the fake Home Assistant on a local port.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use irori_protocol::host;
use irori_protocol::{
    AvailabilityTarget, Health, IncomingAction, IncomingCall, ProtocolError, ServiceError,
};
use irori_types::{
    Availability, Context, ContextId, DeviceDescription, EntityDescription, LightState,
    LightTurnOn, Origin, Service, ServiceCall, State, StateReport, SuggestedLayout, UniqueId,
    Unmodeled, Waiting,
};
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::client::ALLOWED;
use crate::fake::{FakeHa, World};
use crate::settings::Settings;
use crate::{Timing, drive};

const TOKEN: &str = "the-token";

const FAST: Timing = Timing {
    first_retry: Duration::from_millis(50),
    most_retry: Duration::from_millis(200),
    refused_retry: Duration::from_secs(3600),
    settle: Duration::from_millis(50),
    starting_retry: Duration::from_millis(50),
    steady: Duration::from_secs(3600),
    tick: Duration::from_millis(10),
};

#[derive(Debug, Default)]
struct Log {
    health: Vec<Health>,
    devices: Vec<DeviceDescription>,
    entities: Vec<EntityDescription>,
    removed: Vec<UniqueId>,
    availability: Vec<(AvailabilityTarget, Availability)>,
    unmodeled: Vec<Unmodeled>,
    waiting: Vec<Waiting>,
    layout: Option<SuggestedLayout>,
}

struct Running {
    calls: mpsc::Sender<IncomingCall>,
    /// Kept open: a closed channel reads as the core going away.
    _actions: mpsc::Sender<IncomingAction>,
    reports: host::Reports,
    log: Arc<Mutex<Log>>,
    states: BTreeMap<String, Vec<StateReport>>,
    stop: watch::Sender<bool>,
    drive: tokio::task::JoinHandle<Result<(), ProtocolError>>,
}

/// A small home: two floors, a kitchen with a dimmable light (a Hue bulb, reached through its
/// bridge) and a temperature sensor, and a speaker's text-to-speech, which Irori has no kind for.
fn home() -> World {
    let mut world = World::new(TOKEN);
    world
        .floor("ground", "Ground floor", 0)
        .floor("up", "Upstairs", 1)
        .area("kitchen", "Kitchen", Some("ground"))
        .area("bedroom", "Bedroom", Some("up"))
        .device(json!({ "id": "hue-bridge", "name": "Hue Bridge", "manufacturer": "Signify", "area_id": null }))
        .device(json!({
            "id": "bulb", "name": "Kitchen light", "name_by_user": null, "manufacturer": "Signify",
            "model": "LCA001", "area_id": "kitchen", "via_device_id": "hue-bridge",
            "connections": [["zigbee", "00:17:88:01:0b:ad:be:ef"]], "serial_number": null,
        }))
        .device(json!({ "id": "speaker", "name": "Kitchen speaker", "area_id": "kitchen" }))
        .entity("e-light", "light.kitchen", Some("bulb"), "off", json!({ "supported_color_modes": ["brightness"] }))
        .entity("e-temp", "sensor.kitchen_temperature", Some("bulb"), "21.5", json!({ "device_class": "temperature", "unit_of_measurement": "°C", "state_class": "measurement" }))
        .entity("e-player", "tts.kitchen", Some("speaker"), "unknown", json!({}));
    world
}

fn settings(fake: &FakeHa) -> Settings {
    serde_json::from_value(json!({ "url": fake.url, "token": TOKEN })).expect("settings")
}

fn context(n: u8) -> ContextId {
    ContextId::try_from(format!("01J00000000000000000000{n:03}").as_str()).expect("a ULID")
}

async fn world(fake: &FakeHa) -> Running {
    world_with(settings(fake)).await
}

/// What the extension keeps (`ProtocolContext::store`), outliving one run of it.
type Store = Arc<Mutex<BTreeMap<String, serde_json::Value>>>;

async fn world_with(settings: Settings) -> Running {
    world_keeping(settings, Store::default()).await
}

async fn world_keeping(settings: Settings, store: Store) -> Running {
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
                    log.entities.push(entity);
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
                host::Op::SetWaiting(waiting) => log.waiting = waiting,
                host::Op::SuggestLayout(layout) => log.layout = Some(layout),
                host::Op::SetNetworks(_)
                | host::Op::SetActionOpen(_, _)
                | host::Op::SetAvailableActions(_)
                | host::Op::RecordHours(_, _, _) => {}
                host::Op::Load(key, reply) => {
                    let _ = reply.send(Ok(store.lock().expect("store").get(&key).cloned()));
                }
                host::Op::Store(key, value, reply) => {
                    let mut store = store.lock().expect("store");
                    match value {
                        Some(value) => store.insert(key, value),
                        None => store.remove(&key),
                    };
                    let _ = reply.send(Ok(()));
                }
            }
        }
    });
    let drive = tokio::spawn(drive(settings, ctx, FAST));
    Running {
        calls: host.calls,
        _actions: host.actions,
        reports: host.reports,
        log,
        states: BTreeMap::new(),
        stop: host.stop,
        drive,
    }
}

impl Running {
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

    fn collect(&mut self) {
        for report in self.reports.drain() {
            self.states
                .entry(report.unique_id.as_str().to_owned())
                .or_default()
                .push(report);
        }
    }

    /// Waits for a report of the entity `id` that `check` accepts.
    async fn report(
        &mut self,
        id: &str,
        mut check: impl FnMut(&StateReport) -> bool,
    ) -> StateReport {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            self.collect();
            if let Some(report) = self
                .states
                .get(id)
                .and_then(|all| all.iter().rev().find(|r| check(r)))
            {
                return report.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "never saw a report of {id}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn ask(&self, entity: &str, service: Service, n: u8) -> Result<(), ServiceError> {
        let (incoming, answer) = host::incoming_call(ServiceCall {
            unique_id: UniqueId::try_from(entity).expect("an id"),
            service,
            context: Context {
                id: context(n),
                parent_id: None,
                origin: Origin::System,
            },
        });
        self.calls.send(incoming).await.expect("running");
        tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("an answer in time")
            .expect("an answer")
    }

    async fn running(&self) {
        self.until("health running", |log| {
            (log.health.last() == Some(&Health::Running)).then_some(())
        })
        .await;
    }

    async fn stop(self) {
        let _ = self.stop.send(true);
        let ended = tokio::time::timeout(Duration::from_secs(5), self.drive)
            .await
            .expect("stopped in time")
            .expect("did not panic");
        assert!(ended.is_ok(), "{ended:?}");
    }
}

fn on(report: &StateReport) -> Option<bool> {
    match &report.state {
        Some(State::Light(LightState { on, .. })) => Some(*on),
        _ => None,
    }
}

#[tokio::test]
async fn brings_over_devices_rooms_and_states() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let mut world = world(&fake).await;
    world.running().await;
    let devices = world
        .until("devices", |log| {
            (log.devices.len() == 2).then(|| log.devices.clone())
        })
        .await;
    // The bridge first, then the bulb that's reached through it; the speaker has nothing that
    // comes over, so it doesn't either.
    assert_eq!(devices[0].unique_id.as_str(), "hue-bridge");
    assert_eq!(devices[1].unique_id.as_str(), "bulb");
    assert_eq!(
        devices[1]
            .via_device_unique_id
            .as_ref()
            .map(UniqueId::as_str),
        Some("hue-bridge")
    );
    assert_eq!(
        devices[1].suggested_area.as_ref().map(|a| a.as_str()),
        Some("Kitchen")
    );
    assert_eq!(devices[1].connections.len(), 1);
    assert_eq!(devices[1].connections[0].value(), "001788010badbeef");

    let entities = world
        .until("entities", |log| {
            (log.entities.len() == 2).then(|| log.entities.clone())
        })
        .await;
    assert_eq!(entities[0].unique_id.as_str(), "e-light");
    assert_eq!(
        entities[0].device_unique_id.as_ref().map(UniqueId::as_str),
        Some("bulb")
    );

    let layout = world.until("a layout", |log| log.layout.clone()).await;
    let floors: Vec<_> = layout
        .floors
        .iter()
        .map(|f| f.name.as_str().to_owned())
        .collect();
    assert_eq!(floors, ["Ground floor", "Upstairs"]);
    let areas: Vec<_> = layout
        .areas
        .iter()
        .map(|a| {
            (
                a.name.as_str().to_owned(),
                a.floor.as_ref().map(|f| f.as_str().to_owned()),
            )
        })
        .collect();
    assert_eq!(
        areas,
        [
            ("Kitchen".to_owned(), Some("Ground floor".to_owned())),
            ("Bedroom".to_owned(), Some("Upstairs".to_owned()))
        ]
    );

    let unmodeled = world
        .until("unmodeled", |log| {
            (!log.unmodeled.is_empty()).then(|| log.unmodeled.clone())
        })
        .await;
    assert_eq!(unmodeled[0].platform.as_str(), "tts");
    assert!(unmodeled[0].reason.is_none());

    // What's already there is a replay, not something happening now.
    let light = world.report("e-light", |r| on(r) == Some(false)).await;
    assert!(light.replayed);
    world
        .until("available", |log| {
            log.availability
                .iter()
                .any(|(target, availability)| {
                    *availability == Availability::Available
                        && matches!(target, AvailabilityTarget::Entities(ids) if ids.len() == 2)
                })
                .then_some(())
        })
        .await;

    fake.set_state("light.kitchen", "on", json!({ "brightness": 77 }));
    let light = world.report("e-light", |r| on(r) == Some(true)).await;
    assert!(!light.replayed);
    assert_eq!(light.caused_by, None);
    world.stop().await;
}

#[tokio::test]
async fn a_command_becomes_a_service_call_and_its_change_says_so() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let mut world = world(&fake).await;
    world.running().await;
    world.report("e-light", |r| on(r) == Some(false)).await;
    let answer = world
        .ask(
            "e-light",
            Service::LightTurnOn(LightTurnOn {
                brightness: Some(128),
                color_temp_kelvin: None,
                rgb: None,
            }),
            1,
        )
        .await;
    assert_eq!(answer, Ok(()));
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["domain"], "light");
    assert_eq!(calls[0]["service"], "turn_on");
    assert_eq!(calls[0]["target"], json!({ "entity_id": "light.kitchen" }));
    assert_eq!(calls[0]["service_data"], json!({ "brightness": 128 }));
    // The fake sends the change before its answer, as Home Assistant does: it's reported again
    // once the answer says which command caused it.
    let light = world.report("e-light", |r| r.caused_by.is_some()).await;
    assert_eq!(light.caused_by, Some(context(1)));
    assert_eq!(on(&light), Some(true));

    // A command of another kind is never sent.
    assert!(
        world
            .ask("e-light", Service::SwitchTurnOn, 2)
            .await
            .is_err()
    );
    assert!(
        world
            .ask("no-such-entity", Service::LightTurnOff, 3)
            .await
            .is_err()
    );
    assert_eq!(fake.calls().len(), 1);
    world.stop().await;
}

#[tokio::test]
async fn a_value_that_did_not_change_is_not_reported_again() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let mut world = world(&fake).await;
    world.running().await;
    world.report("e-temp", |_| true).await;
    // Only an attribute changes; the value Irori sees is the same.
    fake.set_state(
        "sensor.kitchen_temperature",
        "21.5",
        json!({ "friendly_name": "Renamed" }),
    );
    fake.set_state("sensor.kitchen_temperature", "22.0", json!({}));
    world.report("e-temp", |r| matches!(&r.state, Some(State::Sensor(s)) if s.value == irori_types::SensorValue::Number(22.0))).await;
    let reports = world.states["e-temp"].len();
    assert_eq!(reports, 2, "{:?}", world.states["e-temp"]);
    world.stop().await;
}

#[tokio::test]
async fn a_sensor_that_changes_fast_reports_about_once_a_second() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let mut world = world(&fake).await;
    world.running().await;
    world.report("e-temp", |_| true).await;
    let start = tokio::time::Instant::now();
    for n in 0..50 {
        fake.set_state(
            "sensor.kitchen_temperature",
            &format!("{}", 30 + n),
            json!({}),
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    // 1.5 s of changes, 50 of them: two or three reports at most, the last one the newest.
    world.report("e-temp", |r| matches!(&r.state, Some(State::Sensor(s)) if s.value == irori_types::SensorValue::Number(79.0))).await;
    let elapsed = start.elapsed();
    let reports = world.states["e-temp"].len() - 1;
    let most = elapsed.as_secs() as usize + 2;
    assert!(reports <= most, "{reports} reports in {elapsed:?}");
    world.stop().await;
}

/// Rule 5: whatever happens, only the allowed messages reach Home Assistant.
#[tokio::test]
async fn nothing_but_reads_subscriptions_and_commands_ever_reaches_home_assistant() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let mut world = world(&fake).await;
    world.running().await;
    world.report("e-light", |_| true).await;
    world
        .ask("e-light", Service::LightTurnOff, 4)
        .await
        .expect("a call");
    // A registry change: read again, and follow a new entity.
    fake.with_world(|w| {
        w.entity("e-switch", "switch.kettle", Some("bulb"), "on", json!({}));
    });
    fake.registry_changed("entity_registry_updated");
    world
        .until("the new entity", |log| {
            log.entities
                .iter()
                .any(|e| e.unique_id.as_str() == "e-switch")
                .then_some(())
        })
        .await;
    // It tells Irori about the entity before it follows it in Home Assistant: wait for that too.
    world
        .until("following the new entity", |_| {
            fake.received_types()
                .iter()
                .any(|t| t == "unsubscribe_events")
                .then_some(())
        })
        .await;
    // And a reconnect.
    fake.drop_connections();
    world
        .until("a second connection", |_| {
            (fake.connections() >= 2).then_some(())
        })
        .await;
    world.running().await;
    world.stop().await;
    let types = fake.received_types();
    for kind in &types {
        assert!(
            ALLOWED.contains(&kind.as_str()),
            "{kind} was sent: {types:?}"
        );
    }
    assert!(types.iter().any(|t| t == "unsubscribe_events"), "{types:?}");
    assert_eq!(types.iter().filter(|t| *t == "call_service").count(), 1);
    // The token never appears in what was recorded (the fake blanks it), and was only sent once
    // per connection, to sign in.
    assert_eq!(types.iter().filter(|t| *t == "auth").count(), 2);
}

#[tokio::test]
async fn losing_home_assistant_marks_everything_unavailable_until_it_is_back() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let mut world = world(&fake).await;
    world.running().await;
    world.report("e-light", |_| true).await;
    let entities = |log: &Log, availability| {
        log.availability
            .iter()
            .filter(move |(target, a)| {
                *a == availability
                    && matches!(target, AvailabilityTarget::Entities(ids) if ids.len() == 2)
            })
            .count()
    };
    world
        .until("available", |log| {
            (entities(log, Availability::Available) == 1).then_some(())
        })
        .await;
    fake.drop_connections();
    world
        .until("unavailable", |log| {
            (entities(log, Availability::Unavailable) == 1).then_some(())
        })
        .await;
    world
        .until("available again", |log| {
            (entities(log, Availability::Available) == 2).then_some(())
        })
        .await;
    // Nothing was described twice: the reconnect only sent what changed, which was nothing.
    let described = {
        let log = world.log.lock().expect("log");
        (log.devices.len(), log.entities.len())
    };
    assert_eq!(described, (2, 2));
    world.stop().await;
}

#[tokio::test]
async fn an_entity_that_stops_qualifying_is_removed() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let world = world(&fake).await;
    world.running().await;
    world
        .until("entities", |log| (log.entities.len() == 2).then_some(()))
        .await;
    fake.with_world(|w| {
        for entity in &mut w.entities {
            if entity["id"] == "e-temp" {
                entity["hidden_by"] = json!("user");
            }
        }
    });
    fake.registry_changed("entity_registry_updated");
    world
        .until("the removal", |log| {
            log.removed
                .iter()
                .any(|id| id.as_str() == "e-temp")
                .then_some(())
        })
        .await;
    world.stop().await;
}

/// An integration reloading drops its states for a moment. Read then, its entities are still in
/// Home Assistant: they stay in the home, unavailable, rather than being removed with the room
/// and name they were given there.
#[tokio::test]
async fn an_entity_without_a_state_for_a_moment_stays_unavailable() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let world = world(&fake).await;
    world.running().await;
    world
        .until("entities", |log| (log.entities.len() == 2).then_some(()))
        .await;
    fake.with_world(|w| w.states.remove("light.kitchen"));
    fake.registry_changed("device_registry_updated");
    world
        .until("the light unavailable", |log| {
            log.availability
                .iter()
                .any(|(target, a)| {
                    *a == Availability::Unavailable
                        && matches!(target, AvailabilityTarget::Entities(ids)
                            if ids.iter().any(|id| id.as_str() == "e-light"))
                })
                .then_some(())
        })
        .await;
    {
        let log = world.log.lock().expect("log");
        assert!(log.removed.is_empty(), "removed {:?}", log.removed);
        // Nor described again: it's what it was.
        assert_eq!(log.entities.len(), 2);
    }
    world.stop().await;
}

#[tokio::test]
async fn a_token_that_cannot_read_the_registries_waits_for_an_administrators() {
    let mut home = home();
    home.admin = false;
    let fake = FakeHa::start(home).await.expect("a fake");
    let world = world(&fake).await;
    let waiting = world
        .until("a waiting item", |log| {
            (!log.waiting.is_empty()).then(|| log.waiting.clone())
        })
        .await;
    assert_eq!(waiting[0].unique_id.as_str(), crate::NOT_ADMIN);
    assert!(
        waiting[0].reason.contains("administrator"),
        "{}",
        waiting[0].reason
    );
    let secret = waiting[0].secret.as_ref().expect("asks for a token");
    assert_eq!(secret.path, ["token"]);
    assert!(matches!(
        world.log.lock().expect("log").health.last(),
        Some(Health::Degraded(_))
    ));
    world.stop().await;
}

#[tokio::test]
async fn a_home_assistant_still_starting_is_waited_for_before_anything_comes_over() {
    let mut home = home();
    home.running = Some("STARTING".into());
    let fake = FakeHa::start(home).await.expect("a fake");
    let world = world(&fake).await;
    world
        .until("health saying so", |log| match log.health.last() {
            Some(Health::Degraded(why)) if why.contains("starting") => Some(()),
            _ => None,
        })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    {
        let log = world.log.lock().expect("log");
        assert!(log.entities.is_empty() && log.removed.is_empty(), "{log:?}");
    }
    fake.with_world(|w| w.running = None);
    world.running().await;
    world
        .until("entities", |log| (log.entities.len() == 2).then_some(()))
        .await;
    world.stop().await;
}

#[tokio::test]
async fn a_refused_token_says_so_and_commands_meanwhile_are_unavailable() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let mut settings = settings(&fake);
    settings.token = irori_cloud::Secret::from("wrong".to_owned());
    let world = world_with(settings).await;
    world
        .until("health saying so", |log| match log.health.last() {
            Some(Health::Degraded(why)) if why.contains("rejected the access token") => Some(()),
            _ => None,
        })
        .await;
    let answer = world.ask("e-light", Service::LightTurnOff, 5).await;
    assert!(
        matches!(answer, Err(ref e) if e.message.contains("is not connected")),
        "{answer:?}"
    );
    assert!(fake.calls().is_empty());
    world.stop().await;
}

#[tokio::test]
async fn nothing_there_is_retried_with_a_growing_wait() {
    // A port nothing listens on: bind one, then let it go.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a port")
        .local_addr()
        .expect("addr")
        .port();
    let settings: Settings = serde_json::from_value(
        json!({ "url": format!("http://127.0.0.1:{port}"), "token": TOKEN }),
    )
    .expect("settings");
    let world = world_with(settings).await;
    world
        .until("two tries", |log| {
            (log.health
                .iter()
                .filter(|h| matches!(h, Health::Degraded(_)))
                .count()
                >= 2)
                .then_some(())
        })
        .await;
    world.stop().await;
}

#[tokio::test]
async fn what_a_new_run_leaves_out_is_removed_and_what_is_still_loading_stays() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let store = Store::default();
    let world = world_keeping(settings(&fake), store.clone()).await;
    world.running().await;
    world
        .until("both entities", |log| {
            (log.entities.len() >= 2).then_some(())
        })
        .await;
    world.stop().await;

    // Irori restarts with the temperature sensor left out by its owner, while the light's
    // integration is still loading in Home Assistant (listed, with no state yet).
    let mut left_out = settings(&fake);
    left_out.exclude_integrations = vec!["sensor-maker".into()];
    fake.with_world(|w| {
        w.states.remove("light.kitchen");
        for entity in &mut w.entities {
            if entity["entity_id"] == "sensor.kitchen_temperature" {
                entity["platform"] = json!("sensor-maker");
            }
        }
    });
    let world = world_keeping(left_out, store.clone()).await;
    world.running().await;
    let removed = world
        .until("the sensor removed", |log| {
            log.removed
                .iter()
                .any(|id| id.as_str() == "e-temp")
                .then(|| log.removed.clone())
        })
        .await;
    assert!(
        removed
            .iter()
            .all(|id| id.as_str() != "e-light" && id.as_str() != "bulb"),
        "{removed:?}"
    );
    world
        .until("the light unavailable", |log| {
            log.availability
                .iter()
                .any(|(target, availability)| {
                    *availability == Availability::Unavailable
                        && matches!(target, AvailabilityTarget::Entities(ids) if ids.iter().any(|id| id.as_str() == "e-light"))
                })
                .then_some(())
        })
        .await;
    world.stop().await;

    // Kept for the next run, which removes the light once Home Assistant has it no more.
    fake.with_world(|w| w.entities.retain(|e| e["entity_id"] != "light.kitchen"));
    let world = world_keeping(settings(&fake), store).await;
    world.running().await;
    world
        .until("the light removed", |log| {
            log.removed
                .iter()
                .any(|id| id.as_str() == "e-light")
                .then_some(())
        })
        .await;
    world.stop().await;
}

#[tokio::test]
async fn with_nothing_said_about_commands_a_command_goes_through() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let by_default: Settings =
        serde_json::from_value(json!({ "url": fake.url, "token": TOKEN })).expect("settings");
    let mut world = world_with(by_default).await;
    world.running().await;
    world.report("e-light", |r| on(r) == Some(false)).await;
    assert_eq!(world.ask("e-light", Service::LightTurnOff, 1).await, Ok(()));
    assert_eq!(fake.calls().len(), 1);
    world.stop().await;
}

#[tokio::test]
async fn with_commands_off_every_command_is_answered_read_only_and_nothing_is_sent() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let read_only: Settings =
        serde_json::from_value(json!({ "url": fake.url, "token": TOKEN, "commands": false }))
            .expect("settings");
    let mut world = world_with(read_only).await;
    world.running().await;
    world.report("e-light", |r| on(r) == Some(false)).await;
    let answer = world.ask("e-light", Service::LightTurnOff, 1).await;
    let why = answer.expect_err("refused");
    assert!(format!("{why:?}").contains("read-only"), "{why:?}");
    assert!(fake.calls().is_empty());
    world.stop().await;
}

/// A certificate for 127.0.0.1, with its key, its DER and its SHA-256 fingerprint in hex.
fn certificate() -> (
    rustls::pki_types::CertificateDer<'static>,
    rustls::pki_types::PrivateKeyDer<'static>,
    String,
    String,
) {
    let made =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).expect("a certificate");
    let der = made.cert.der().clone();
    let hex: String = crate::transport::fingerprint(&der)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let pem = made.cert.pem();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(made.key_pair.serialize_der().into());
    (der, key, hex, pem)
}

fn over_tls(fake: &FakeHa, certificate: &str) -> Settings {
    serde_json::from_value(json!({ "url": fake.url, "token": TOKEN, "certificate": certificate }))
        .expect("settings")
}

#[tokio::test]
async fn the_right_certificate_connects_by_fingerprint_or_as_pem() {
    for pinned_as_pem in [false, true] {
        let (der, key, hex, pem) = certificate();
        let fake = FakeHa::start_tls(home(), der, key).await.expect("a fake");
        let trust = if pinned_as_pem { pem } else { hex };
        let mut world = world_with(over_tls(&fake, &trust)).await;
        world.running().await;
        world.report("e-light", |r| on(r) == Some(false)).await;
        assert_eq!(
            world
                .ask(
                    "e-light",
                    Service::LightTurnOn(LightTurnOn {
                        brightness: None,
                        color_temp_kelvin: None,
                        rgb: None,
                    }),
                    1
                )
                .await,
            Ok(())
        );
        assert_eq!(fake.calls().len(), 1);
        world.stop().await;
    }
}

#[tokio::test]
async fn a_certificate_chaining_to_the_owners_ca_connects_and_a_wrong_name_does_not() {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let ca_key = KeyPair::generate().expect("a key");
    let mut ca = CertificateParams::new(Vec::new()).expect("params");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca.self_signed(&ca_key).expect("a CA");
    for (name, connects) in [("127.0.0.1", true), ("10.9.9.9", false)] {
        let key = KeyPair::generate().expect("a key");
        let leaf = CertificateParams::new(vec![name.to_owned()])
            .expect("params")
            .signed_by(&key, &ca, &ca_key)
            .expect("a certificate");
        let der = leaf.der().clone();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into());
        let fake = FakeHa::start_tls(home(), der, key).await.expect("a fake");
        let world = world_with(over_tls(&fake, &ca.pem())).await;
        if connects {
            world.running().await;
        } else {
            world
                .until("the certificate refused", |log| {
                    log.health
                        .iter()
                        .any(|h| matches!(h, Health::Degraded(why) if why.contains("certificate")))
                        .then_some(())
                })
                .await;
            assert!(fake.received().is_empty(), "something was sent");
        }
        world.stop().await;
    }
}

#[tokio::test]
async fn a_wrong_or_unknown_certificate_never_hears_the_token() {
    let (_, _, other_fingerprint, _) = certificate();
    for trust in [other_fingerprint.as_str(), ""] {
        let (der, key, _, _) = certificate();
        let fake = FakeHa::start_tls(home(), der, key).await.expect("a fake");
        let world = world_with(over_tls(&fake, trust)).await;
        world
            .until("the certificate refused", |log| {
                log.health
                    .iter()
                    .any(|h| matches!(h, Health::Degraded(why) if why.contains("certificate")))
                    .then_some(())
            })
            .await;
        assert!(fake.received().is_empty(), "something was sent");
        world.stop().await;
    }
}

#[tokio::test]
async fn a_picture_comes_over_the_same_checked_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (der, key, hex, _) = certificate();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("versions")
    .with_no_client_auth()
    .with_single_cert(vec![der], key)
    .expect("a config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("a connection");
        let mut tls = acceptor.accept(tcp).await.expect("a handshake");
        let mut request = [0u8; 1024];
        let _ = tls.read(&mut request).await;
        let _ = tls
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: 4\r\n\r\njpeg",
            )
            .await;
        let _ = tls.shutdown().await;
    });
    let settings: Settings = serde_json::from_value(json!({
        "url": format!("https://{address}"), "token": TOKEN, "certificate": hex,
    }))
    .expect("settings");
    let transport = crate::transport::Transport::of(&settings).expect("a transport");
    let answer = crate::http::get(
        &transport,
        "/api/camera_proxy/camera.x",
        TOKEN,
        1024,
        Duration::from_secs(5),
    )
    .await
    .expect("a picture");
    assert_eq!(answer.content_type, "image/jpeg");
    assert_eq!(answer.body, b"jpeg");
}

impl Running {
    /// Asks for an entity's history from before Irori, as the core does.
    async fn past(
        &self,
        entity: &str,
        hours: i64,
        hourly: bool,
    ) -> Result<irori_protocol::Past, String> {
        let until = irori_types::Timestamp::from_jiff(jiff::Timestamp::now());
        let since = irori_types::Timestamp::from_jiff(
            until.as_jiff() - jiff::SignedDuration::from_hours(hours),
        );
        let (incoming, answer) = host::incoming_history(irori_protocol::PastAsk {
            unique_id: UniqueId::try_from(entity).expect("an id"),
            since,
            until,
            hourly,
        });
        self._actions.send(incoming).await.expect("running");
        tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("an answer in time")
            .expect("an answer")
    }
}

#[tokio::test]
async fn history_from_before_irori_is_read_only_when_asked() {
    let fake = FakeHa::start(home()).await.expect("a fake");
    let mut world = world(&fake).await;
    world.running().await;
    world.report("e-temp", |_| true).await;
    // Connecting asks for no history: nothing is read until a page or a backtest wants it.
    let types = fake.received_types();
    assert!(
        !types
            .iter()
            .any(|t| t.starts_with("history/") || t.starts_with("recorder/")),
        "{types:?}"
    );

    let day = world.past("e-temp", 24, false).await.expect("a day");
    assert!(day.changes.len() > 80, "a reading every quarter hour");
    assert!(day.changes.windows(2).all(|pair| pair[0].at < pair[1].at));
    assert!(matches!(day.changes[0].state, Some(State::Sensor(_))));

    let light = world.past("e-light", 24, false).await.expect("a day");
    assert!(
        (7..=9).contains(&light.changes.len()),
        "{}",
        light.changes.len()
    );

    let week = world.past("e-temp", 24 * 7, true).await.expect("a week");
    assert!(
        (166..=168).contains(&week.hours.len()),
        "{}",
        week.hours.len()
    );
    assert!(week.hours.iter().all(|hour| hour.min.is_some()));
    // A light has no statistics: none asked for.
    let none = world
        .past("e-light", 24 * 7, true)
        .await
        .expect("an answer");
    assert!(none.hours.is_empty());
    assert!(world.past("nobody", 24, false).await.is_err());

    world.stop().await;
    let asked: Vec<serde_json::Value> = fake
        .received()
        .into_iter()
        .filter(|message| message["type"] != "auth")
        .collect();
    let reads: Vec<&serde_json::Value> = asked
        .iter()
        .filter(|m| {
            let kind = m["type"].as_str().unwrap_or("");
            kind.starts_with("history/") || kind.starts_with("recorder/")
        })
        .collect();
    assert_eq!(reads.len(), 3, "{reads:?}");
    // One entity per question, for the stretch asked.
    for read in &reads {
        let ids = read
            .get("entity_ids")
            .or_else(|| read.get("statistic_ids"))
            .and_then(|ids| ids.as_array())
            .expect("ids");
        assert_eq!(ids.len(), 1);
        assert!(read["end_time"].is_string());
    }
    // A sensor's value is all in its state; a light's brightness is in its attributes, so every
    // row's are asked for.
    let minimal = |entity: &str| {
        reads
            .iter()
            .find(|read| read["entity_ids"][0] == entity)
            .map(|read| read["minimal_response"].clone())
    };
    assert_eq!(
        minimal("sensor.kitchen_temperature"),
        Some(serde_json::json!(true))
    );
    assert_eq!(minimal("light.kitchen"), Some(serde_json::json!(false)));
    for message in &asked {
        let kind = message["type"].as_str().unwrap_or("");
        assert!(ALLOWED.contains(&kind), "{kind}");
    }
}

#[test]
fn the_manifest_reads_and_says_it_lends_history() {
    let builtin = irori_protocol::builtin::<crate::HomeAssistant>().expect("a valid manifest");
    assert!(builtin.manifest.contributes.protocol[0].history);
}

impl Running {
    /// The Automations extension asking this one something, as the core passes it on.
    async fn asked(
        &self,
        from: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let (incoming, answer) = host::incoming_ask(from.to_owned(), method.to_owned(), params);
        self._actions.send(incoming).await.expect("running");
        tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("an answer in time")
            .expect("an answer")
    }
}

/// Issue #198: Home Assistant's automations and one's setup are read for the Automations
/// extension, and nothing else: the setup with one `GET`, nothing written.
#[tokio::test]
async fn automations_and_their_setups_are_read_and_nothing_written() {
    let mut home = home();
    let setup = json!({
        "id": "1700000000001", "alias": "Kitchen light at dusk",
        "triggers": [{ "trigger": "sun", "event": "sunset" }],
        "actions": [{ "action": "light.turn_on", "target": { "entity_id": "light.kitchen" } }],
    });
    home.automation(
        "automation.kitchen_light_at_dusk",
        "Kitchen light at dusk",
        true,
        Some("1700000000001"),
        setup.clone(),
    )
    .automation("automation.from_yaml", "From YAML", false, None, json!({}));
    let fake = FakeHa::start(home).await.expect("a fake");
    let world = world(&fake).await;
    world.running().await;
    world
        .until("the light", |log| {
            log.entities
                .iter()
                .any(|e| e.unique_id.as_str() == "e-light")
                .then_some(())
        })
        .await;

    let listed = world
        .asked("automations", "automations.list", json!({}))
        .await
        .expect("a list");
    assert_eq!(
        listed["automations"],
        json!([
            { "entity_id": "automation.from_yaml", "name": "From YAML", "on": false },
            { "entity_id": "automation.kitchen_light_at_dusk", "name": "Kitchen light at dusk",
              "on": true, "id": "1700000000001" },
        ])
    );
    assert_eq!(listed["entities"]["light.kitchen"], "e-light");

    let read = world
        .asked(
            "automations",
            "automation.setup",
            json!({ "id": "1700000000001" }),
        )
        .await
        .expect("a setup");
    assert_eq!(read, setup);

    let missing = world
        .asked("automations", "automation.setup", json!({ "id": "404" }))
        .await
        .expect_err("none");
    assert!(missing.contains("no setup"), "{missing}");
    let odd = world
        .asked(
            "automations",
            "automation.setup",
            json!({ "id": "../services" }),
        )
        .await
        .expect_err("refused");
    assert!(odd.contains("is not an automation id"), "{odd}");
    let stranger = world
        .asked("someone", "automations.list", json!({}))
        .await
        .expect_err("refused");
    assert!(stranger.contains("cannot ask"), "{stranger}");
    let other = world
        .asked(
            "automations",
            "automation.turn_off",
            json!({ "id": "1700000000001" }),
        )
        .await
        .expect_err("refused");
    assert!(other.contains("does not answer"), "{other}");
    world.stop().await;

    assert_eq!(
        fake.http_requests(),
        vec![
            "GET /api/config/automation/config/1700000000001 HTTP/1.1".to_owned(),
            "GET /api/config/automation/config/404 HTTP/1.1".to_owned(),
        ]
    );
    for kind in fake.received_types() {
        assert!(ALLOWED.contains(&kind.as_str()), "{kind} was sent");
    }
    assert!(fake.calls().is_empty());
}

impl Running {
    /// The core saying the extension is about to be removed.
    async fn removing(&self) -> Result<(), String> {
        let (incoming, answer) = host::incoming_removing();
        self._actions.send(incoming).await.expect("running");
        tokio::time::timeout(Duration::from_secs(15), answer)
            .await
            .expect("an answer in time")
            .expect("an answer")
    }
}

/// The automations switched, as `(service, entity_id)`.
fn switched(fake: &FakeHa) -> Vec<(String, String)> {
    fake.calls()
        .iter()
        .map(|call| {
            (
                format!(
                    "{}.{}",
                    call["domain"].as_str().unwrap_or(""),
                    call["service"].as_str().unwrap_or("")
                ),
                call["target"]["entity_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            )
        })
        .collect()
}

fn automation_state(fake: &FakeHa, entity_id: &str) -> String {
    fake.with_world(|world| world.states[entity_id].0.clone())
}

fn twin_home() -> World {
    let mut home = home();
    home.automation("automation.hall", "Hall light", true, Some("1"), json!({}))
        .automation(
            "automation.porch",
            "Porch light",
            false,
            Some("2"),
            json!({}),
        )
        .automation("automation.other", "Other", true, Some("3"), json!({}));
    home
}

/// Issue #199: the one exception. A twin is switched off only when asked, kept on the list
/// before it is, and switched back on when given back; one the owner had switched off is never
/// touched, and nothing but `automation.turn_off`/`turn_on` of a twin is sent.
#[tokio::test]
async fn a_twin_is_switched_off_and_given_back_and_nothing_else() {
    let fake = FakeHa::start(twin_home()).await.expect("a fake");
    let store = Store::default();
    let world = world_keeping(settings(&fake), Arc::clone(&store)).await;
    world.running().await;
    let hall = json!({ "entity_id": "automation.hall" });

    let off = world
        .asked("automations", "twin.hand_over", hall.clone())
        .await
        .expect("switched off");
    assert_eq!(off, json!({ "switched_off": true }));
    assert_eq!(automation_state(&fake, "automation.hall"), "off");
    assert_eq!(
        store.lock().expect("store")["twins"],
        json!([{ "entity_id": "automation.hall", "name": "Hall light" }])
    );
    // Asked again: nothing more sent.
    world
        .asked("automations", "twin.hand_over", hall.clone())
        .await
        .expect("still off");

    // Already off in Home Assistant: left alone, not listed, so never switched on by Irori.
    let porch = json!({ "entity_id": "automation.porch" });
    let left = world
        .asked("automations", "twin.hand_over", porch.clone())
        .await
        .expect("left alone");
    assert_eq!(left, json!({ "switched_off": false, "already_off": true }));
    let given = world
        .asked("automations", "twin.give_back", porch)
        .await
        .expect("nothing to give back");
    assert_eq!(given, json!({ "switched_on": false }));
    assert_eq!(automation_state(&fake, "automation.porch"), "off");

    let listed = world
        .asked("automations", "twins.list", json!({}))
        .await
        .expect("a list");
    assert_eq!(
        listed,
        json!({ "twins": [{ "entity_id": "automation.hall", "name": "Hall light" }] })
    );

    // Only an automation, and only from Automations.
    let light = world
        .asked(
            "automations",
            "twin.hand_over",
            json!({ "entity_id": "light.kitchen" }),
        )
        .await
        .expect_err("not an automation");
    assert!(
        light.contains("is not a Home Assistant automation"),
        "{light}"
    );
    let stranger = world
        .asked("someone", "twin.give_back", hall.clone())
        .await
        .expect_err("refused");
    assert!(stranger.contains("cannot ask"), "{stranger}");

    let on = world
        .asked("automations", "twin.give_back", hall)
        .await
        .expect("switched on");
    assert_eq!(on, json!({ "switched_on": true }));
    assert_eq!(automation_state(&fake, "automation.hall"), "on");
    assert_eq!(store.lock().expect("store")["twins"], json!([]));
    world.stop().await;

    assert_eq!(
        switched(&fake),
        vec![
            (
                "automation.turn_off".to_owned(),
                "automation.hall".to_owned()
            ),
            (
                "automation.turn_on".to_owned(),
                "automation.hall".to_owned()
            ),
        ]
    );
    assert_eq!(automation_state(&fake, "automation.other"), "on");
    for kind in fake.received_types() {
        assert!(ALLOWED.contains(&kind.as_str()), "{kind} was sent");
    }
}

/// Refused by Home Assistant: nothing is listed and the answer says so. Read-only: nothing is
/// switched off at all.
#[tokio::test]
async fn a_refused_or_read_only_hand_over_leaves_it_on() {
    let fake = FakeHa::start(twin_home()).await.expect("a fake");
    fake.with_world(|world| world.refuse_calls = Some("Automation is locked".into()));
    let store = Store::default();
    let world = world_keeping(settings(&fake), Arc::clone(&store)).await;
    world.running().await;
    let why = world
        .asked(
            "automations",
            "twin.hand_over",
            json!({ "entity_id": "automation.hall" }),
        )
        .await
        .expect_err("refused");
    assert!(why.contains("did not switch it off"), "{why}");
    assert_eq!(store.lock().expect("store")["twins"], json!([]));
    world.stop().await;

    fake.with_world(|world| world.refuse_calls = None);
    let read_only: Settings =
        serde_json::from_value(json!({ "url": fake.url, "token": TOKEN, "commands": false }))
            .expect("settings");
    let world = world_with(read_only).await;
    world.running().await;
    let why = world
        .asked(
            "automations",
            "twin.hand_over",
            json!({ "entity_id": "automation.hall" }),
        )
        .await
        .expect_err("read-only");
    assert!(why.contains("read-only"), "{why}");
    world.stop().await;
    assert_eq!(automation_state(&fake, "automation.hall"), "on");
    assert_eq!(
        switched(&fake),
        vec![(
            "automation.turn_off".to_owned(),
            "automation.hall".to_owned()
        )],
        "only the refused one"
    );
}

/// The list outlives a restart; one given back while Home Assistant was away is switched on at
/// the next connection; and removing the extension switches everything left back on, or, with
/// Home Assistant away, refuses.
#[tokio::test]
async fn the_list_outlives_restarts_and_removal_gives_everything_back() {
    let fake = FakeHa::start(twin_home()).await.expect("a fake");
    let store = Store::default();
    let world = world_keeping(settings(&fake), Arc::clone(&store)).await;
    world.running().await;
    for twin in ["automation.hall", "automation.other"] {
        world
            .asked(
                "automations",
                "twin.hand_over",
                json!({ "entity_id": twin }),
            )
            .await
            .expect("switched off");
    }
    world.stop().await;

    // Home Assistant away: given back is waited for, and removing is refused.
    let away: Settings =
        serde_json::from_value(json!({ "url": "http://127.0.0.1:9", "token": TOKEN }))
            .expect("settings");
    let world = world_keeping(away, Arc::clone(&store)).await;
    let waiting = world
        .asked(
            "automations",
            "twin.give_back",
            json!({ "entity_id": "automation.hall" }),
        )
        .await
        .expect("waiting");
    assert_eq!(waiting["switched_on"], false);
    let why = world.removing().await.expect_err("stays");
    assert!(why.contains("Hall light") && why.contains("Other"), "{why}");
    world.stop().await;
    assert_eq!(automation_state(&fake, "automation.hall"), "off");

    // Back: the one given back is switched on at once; removing switches on the rest.
    let world = world_keeping(settings(&fake), Arc::clone(&store)).await;
    world.running().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while automation_state(&fake, "automation.hall") != "on" {
        assert!(
            tokio::time::Instant::now() < deadline,
            "never switched back on"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    world.removing().await.expect("tidied up");
    assert_eq!(automation_state(&fake, "automation.other"), "on");
    assert_eq!(store.lock().expect("store")["twins"], json!([]));
    // Nothing left: removing again needs nothing from Home Assistant.
    world.removing().await.expect("nothing to do");
    world.stop().await;
    assert_eq!(automation_state(&fake, "automation.porch"), "off");
}

/// A removal refused while connected leaves the twin with its flow on: it isn't switched on
/// later, at the next connection, while its flow is still on in Irori.
#[tokio::test]
async fn a_refused_removal_keeps_the_twin_off_while_its_flow_is_on() {
    let fake = FakeHa::start(twin_home()).await.expect("a fake");
    let store = Store::default();
    let world = world_keeping(settings(&fake), Arc::clone(&store)).await;
    world.running().await;
    world
        .asked(
            "automations",
            "twin.hand_over",
            json!({ "entity_id": "automation.hall" }),
        )
        .await
        .expect("switched off");
    fake.with_world(|world| world.refuse_calls = Some("Automation is locked".into()));
    world.removing().await.expect_err("stays installed");
    fake.with_world(|world| world.refuse_calls = None);
    fake.drop_connections();
    // Long enough to reconnect and retry anything waiting.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let state = automation_state(&fake, "automation.hall");
    let listed = world
        .asked("automations", "twins.list", json!({}))
        .await
        .expect("listed");
    world.stop().await;
    assert_eq!(state, "off", "its flow is still on");
    assert_eq!(listed["twins"][0]["entity_id"], "automation.hall");
    assert!(listed["twins"][0].get("releasing").is_none());
}

/// Handing over one already on the list reads Home Assistant again: switched back on there
/// meanwhile, it's switched off again.
#[tokio::test]
async fn a_second_hand_over_reads_home_assistant_again() {
    let fake = FakeHa::start(twin_home()).await.expect("a fake");
    let store = Store::default();
    let world = world_keeping(settings(&fake), Arc::clone(&store)).await;
    world.running().await;
    let hall = json!({ "entity_id": "automation.hall" });
    world
        .asked("automations", "twin.hand_over", hall.clone())
        .await
        .expect("switched off");
    fake.with_world(|world| {
        world
            .states
            .get_mut("automation.hall")
            .expect("the automation")
            .0 = "on".into()
    });
    let answer = world
        .asked("automations", "twin.hand_over", hall)
        .await
        .expect("answered");
    let state = automation_state(&fake, "automation.hall");
    world.stop().await;
    assert_eq!(answer["switched_off"], true);
    assert_eq!(state, "off");
}

/// A list kept in the store that can't be read isn't overwritten, and the extension isn't
/// removed while it can't be read.
#[tokio::test]
async fn an_unreadable_list_is_kept_and_holds_removal() {
    let fake = FakeHa::start(twin_home()).await.expect("a fake");
    let store = Store::default();
    store
        .lock()
        .expect("the store")
        .insert(crate::twins::STORED.to_owned(), json!("not a list"));
    let world = world_keeping(settings(&fake), Arc::clone(&store)).await;
    world.running().await;
    let handed = world
        .asked(
            "automations",
            "twin.hand_over",
            json!({ "entity_id": "automation.hall" }),
        )
        .await;
    let removed = world.removing().await;
    let state = automation_state(&fake, "automation.hall");
    world.stop().await;
    assert!(handed.is_err(), "nothing is switched off: {handed:?}");
    assert!(removed.is_err());
    assert_eq!(state, "on");
    assert_eq!(
        store.lock().expect("the store").get(crate::twins::STORED),
        Some(&json!("not a list"))
    );
}

/// Beside Home Assistant on one machine (#170), Irori must leave its USB radios and Bluetooth to
/// it. The bridge reaches Home Assistant over the network and nothing else: a test fails if its
/// manifest ever asks for more than `lan`.
#[test]
fn the_bridge_asks_for_the_local_network_and_nothing_else() {
    let manifest = include_str!("../irori-extension.toml");
    let (_, permissions) = manifest
        .split_once("[permissions]")
        .expect("a [permissions] table");
    let asked: Vec<&str> = permissions
        .lines()
        .map(str::trim)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert_eq!(asked, ["lan = true"]);
}

#[test]
fn with_no_address_an_unreachable_home_assistant_is_looked_for_on_this_machine() {
    let here: Settings = serde_json::from_value(json!({ "token": TOKEN })).expect("settings");
    let said = crate::unreachable(&here, "could not reach Home Assistant: refused".into());
    assert!(
        said.contains("could not reach the Home Assistant on this machine (http://127.0.0.1:8123)"),
        "{said}"
    );
    assert!(said.contains("enter its address"), "{said}");
    let there: Settings =
        serde_json::from_value(json!({ "url": "http://192.168.1.20:8123", "token": TOKEN }))
            .expect("settings");
    assert_eq!(crate::unreachable(&there, "refused".into()), "refused");
}
