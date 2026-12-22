//! The protocol against a fake PetKit cloud on a local port.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use irori_cloud::Secret;
use irori_protocol::host::{self, Reports};
use irori_protocol::{AvailabilityTarget, Health, IncomingCall, ProtocolError, ServiceError};
use irori_types::{
    Availability, BinarySensorState, Context, ContextId, DeviceDescription, NumberSetValue, Origin,
    SensorState, SensorValue, Service, ServiceCall, State, StateReport, UniqueId, Unmodeled,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::cloud::{Cloud, Session};
use crate::fake::{Answer, Fake};
use crate::settings::{Account, Settings};
use crate::{SIGN_INS_A_DAY, Timing, drive};

const FEEDER: &str = "10001";
const LITTER: &str = "20001";
const SHARED: &str = "30001";

const FAST: Timing = Timing {
    recheck: Duration::from_millis(50),
    relist: Duration::from_secs(3600),
    min_gap: Duration::from_millis(20),
    per_device: Duration::ZERO,
    sign_in_gap: Duration::ZERO,
    contested: Duration::from_secs(3600),
    now: noon,
};

/// 2026-10-24T12:00:00Z, 21:00 in Tokyo.
fn noon() -> u64 {
    1_792_843_200
}

/// A second before midnight UTC: the day's calls can all go now, so reads aren't paced out.
fn last_second() -> u64 {
    noon() + 12 * 3600 - 1
}

/// Reads as often as the minimum gap allows.
const EAGER: Timing = Timing {
    now: last_second,
    ..FAST
};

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
    let zone = "Asia/Tokyo";
    Account {
        email: "cat@example.com".into(),
        password: Secret::from("hunter2".to_owned()),
        region: "JP".into(),
        time_zone: jiff::tz::db().get(zone).expect("a zone"),
        time_zone_name: zone.into(),
    }
}

fn settings() -> Settings {
    Settings {
        email: Some(account().email),
        password: Some(account().password),
        region: Some(account().region),
        time_zone: Some(account().time_zone_name),
        daily_calls: 3_000,
    }
}

async fn world(fake: Option<&Fake>, stored: BTreeMap<String, Value>, timing: Timing) -> World {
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
            crate::cloud::http_client("irori-petkit-test").expect("a client"),
            fake.passport.clone(),
            account(),
        )
        .trusting("127.0.0.1")
    });
    let settings = if cloud.is_some() {
        settings()
    } else {
        serde_json::from_value(json!({})).expect("no settings")
    };
    let drive = tokio::spawn(drive(settings, ctx, cloud, timing));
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

    /// Sets the feed amount from "15 g", then presses "Serve".
    async fn feed(&self, option: &str) -> Result<(), ServiceError> {
        let grams: f64 = option
            .trim_end_matches('g')
            .trim()
            .parse()
            .expect("an amount");
        self.call(
            FEEDER,
            "feed_amount",
            Service::NumberSetValue(NumberSetValue { value: grams }),
        )
        .await?;
        self.call(FEEDER, "serve", Service::ButtonPress).await
    }

    async fn call(&self, device: &str, key: &str, service: Service) -> Result<(), ServiceError> {
        let (incoming, answer) = host::incoming_call(ServiceCall {
            unique_id: UniqueId::try_from(format!("{device}:{key}")).expect("an entity id"),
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

fn number(report: &StateReport) -> Option<f64> {
    match &report.state {
        Some(State::Sensor(SensorState {
            value: SensorValue::Number(n),
        })) => Some(*n),
        _ => None,
    }
}

fn text(report: &StateReport) -> Option<String> {
    match &report.state {
        Some(State::Sensor(SensorState {
            value: SensorValue::Text(t),
        })) => Some(t.clone()),
        _ => None,
    }
}

fn on(report: &StateReport) -> Option<bool> {
    match &report.state {
        Some(State::BinarySensor(BinarySensorState { on })) => Some(*on),
        _ => None,
    }
}

fn feeder_detail(fed: u32) -> Answer {
    Answer::Ok(json!({
        "id": 10001, "name": "Kitchen feeder", "firmware": 1.406,
        "state": {
            "pim": 1, "food": 1, "desiccantLeftDays": 21, "errorCode": "",
            "wifi": { "rsq": -58 },
            "feedState": { "realAmountTotal": fed, "planAmountTotal": 40 }
        }
    }))
}

fn litter_detail() -> Answer {
    Answer::Ok(json!({
        "id": 20001, "name": "Litter box", "firmware": 1.652,
        "state": {
            "pim": 1, "sandPercent": 64, "sandWeight": 7300, "sandLack": false, "boxFull": true,
            "usedTimes": 4, "deodorantLeftDays": 30, "wifi": { "rsq": -33 }
        }
    }))
}

/// An account with a feeder, a litter box, and a fountain Irori doesn't read.
async fn home() -> Fake {
    let fake = Fake::start().await;
    fake.with(|state| {
        state.groups = json!([{ "groupId": 1, "name": "Home", "deviceList": [
            { "deviceId": 10001, "deviceName": "Kitchen feeder", "deviceType": "FeederMini" },
            { "deviceId": 20001, "deviceName": "Litter box", "deviceType": "t4" },
            { "deviceId": 40001, "deviceName": "Fountain", "deviceType": "w5" }
        ]}]);
        state.details.insert(FEEDER.into(), feeder_detail(20));
        state.details.insert(LITTER.into(), litter_detail());
    });
    fake
}

#[tokio::test]
async fn it_signs_in_once_and_reads_feeders_and_litter_boxes() {
    let fake = home().await;
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;

    let food = world
        .state(&format!("{FEEDER}:food_low"), |r| on(r).is_some())
        .await;
    assert_eq!(on(&food), Some(false));
    let fed = world
        .state(&format!("{FEEDER}:fed_today"), |r| number(r).is_some())
        .await;
    assert_eq!(number(&fed), Some(20.0));
    let desiccant = world
        .state(&format!("{FEEDER}:desiccant_days"), |r| number(r).is_some())
        .await;
    assert_eq!(number(&desiccant), Some(21.0));
    let error = world
        .state(&format!("{FEEDER}:error"), |r| text(r).is_some())
        .await;
    assert_eq!(text(&error).as_deref(), Some("none"));

    let level = world
        .state(&format!("{LITTER}:litter_level"), |r| number(r).is_some())
        .await;
    assert_eq!(number(&level), Some(64.0));
    let weight = world
        .state(&format!("{LITTER}:litter_weight"), |r| number(r).is_some())
        .await;
    assert_eq!(number(&weight), Some(7.3));
    let bin = world
        .state(&format!("{LITTER}:bin_full"), |r| on(r).is_some())
        .await;
    assert_eq!(on(&bin), Some(true));
    let status = world
        .state(&format!("{LITTER}:status"), |r| text(r).is_some())
        .await;
    assert_eq!(text(&status).as_deref(), Some("idle"));

    let devices = world
        .until("two devices", |log| {
            (log.devices.len() >= 2).then(|| log.devices.clone())
        })
        .await;
    let feeder = devices
        .iter()
        .find(|d| d.unique_id.as_str() == FEEDER)
        .expect("the feeder");
    assert_eq!(feeder.manufacturer.as_deref(), Some("PetKit"));
    assert_eq!(feeder.model.as_deref(), Some("Fresh Element Mini"));
    let unmodeled = world
        .until("the fountain", |log| {
            (!log.unmodeled.is_empty()).then(|| log.unmodeled.clone())
        })
        .await;
    assert_eq!(unmodeled[0].platform.as_str(), "w5");

    // One sign-in: the passport server, then the login, with the password hashed.
    let passport: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|r| r.path == "/v1/regionservers")
        .collect();
    assert_eq!(passport.len(), 1);
    assert_eq!(passport[0].method, "GET");
    let login = fake.to("user/login");
    assert_eq!(login.len(), 1);
    assert_eq!(
        login[0].form.get("username").map(String::as_str),
        Some("cat@example.com")
    );
    assert_eq!(
        login[0].form.get("password").map(String::as_str),
        Some("2ab96390c7dbe3439de74d0c9b0b1767"),
        "the md5 of the password, never the password"
    );
    assert!(
        !fake
            .requests()
            .iter()
            .any(|r| r.form.values().any(|v| v == "hunter2"))
    );
    assert_eq!(login[0].form.get("region").map(String::as_str), Some("jp"));
    let read = fake.to("t4/device_detail");
    assert_eq!(
        read[0].headers.get("x-session").map(String::as_str),
        Some("session-1")
    );
    assert_eq!(
        read[0].headers.get("x-timezoneid").map(String::as_str),
        Some("Asia/Tokyo")
    );
    assert_eq!(
        read[0].headers.get("x-timezone").map(String::as_str),
        Some("9.0")
    );

    world
        .until("running", |log| {
            (log.health.last() == Some(&Health::Running)).then_some(())
        })
        .await;
    world.shutdown().await;
}

#[tokio::test]
async fn devices_shared_to_the_account_are_found_too() {
    let fake = Fake::start().await;
    fake.with(|state| {
        state.groups = json!([{ "groupId": 7, "name": "Shared", "deviceList": [] }]);
        state.rosters.insert(
            "7".into(),
            json!({ "devices": [{ "type": "t3", "data": { "id": 30001, "name": "Upstairs box" } }] }),
        );
        state.details.insert(SHARED.into(), Answer::Ok(json!({ "state": { "liquid": 55 } })));
    });
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;
    let level = world
        .state(&format!("{SHARED}:deodorant_level"), |r| {
            number(r).is_some()
        })
        .await;
    assert_eq!(number(&level), Some(55.0));
    let roster = fake.to("discovery/device_roster_v2");
    assert_eq!(roster[0].form.get("groupId").map(String::as_str), Some("7"));
    assert_eq!(
        roster[0].form.get("day").map(String::as_str),
        Some("20261024")
    );
    world.shutdown().await;
}

#[tokio::test]
async fn a_feed_dispenses_the_amount_on_todays_date_in_the_homes_zone_and_reads_again() {
    let fake = home().await;
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world
        .state(&format!("{FEEDER}:fed_today"), |r| number(r) == Some(20.0))
        .await;

    fake.with(|state| {
        state.details.insert(FEEDER.into(), feeder_detail(35));
    });
    world.feed("15 g").await.expect("PetKit took it");
    let feeds = fake.to("feedermini/save_dailyfeed");
    assert_eq!(feeds.len(), 1);
    let form = &feeds[0].form;
    assert_eq!(form.get("amount").map(String::as_str), Some("15"));
    assert_eq!(form.get("deviceId").map(String::as_str), Some(FEEDER));
    assert_eq!(form.get("time").map(String::as_str), Some("-1"));
    // Noon UTC is 21:00 in Tokyo, the same day; the tests' clock is fixed.
    assert_eq!(form.get("day").map(String::as_str), Some("20261024"));

    let after = world
        .state(&format!("{FEEDER}:fed_today"), |r| number(r) == Some(35.0))
        .await;
    assert_eq!(
        after.caused_by,
        Some(context()),
        "the re-read is on behalf of the feed"
    );
    world.shutdown().await;
}

#[tokio::test]
async fn an_amount_the_feeder_doesnt_dispense_never_reaches_petkit() {
    let fake = home().await;
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world
        .state(&format!("{FEEDER}:fed_today"), |r| number(r).is_some())
        .await;
    for option in ["0 g", "500 g", "12 g"] {
        assert!(world.feed(option).await.is_err(), "{option}");
    }
    assert!(fake.to("feedermini/save_dailyfeed").is_empty());
    world.shutdown().await;
}

#[tokio::test]
async fn a_feed_whose_answer_is_unclear_is_not_sent_again() {
    let fake = home().await;
    fake.with(|state| state.feed = Some(Answer::Http(504)));
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world
        .state(&format!("{FEEDER}:fed_today"), |r| number(r).is_some())
        .await;
    let error = world.feed("10 g").await.expect_err("PetKit was busy");
    assert!(
        format!("{error:?}").contains("may have carried out"),
        "{error:?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        fake.to("feedermini/save_dailyfeed").len(),
        1,
        "sent once, never again"
    );
    world.shutdown().await;
}

#[tokio::test]
async fn a_feed_refused_for_its_session_signs_in_and_goes_out_once() {
    let fake = home().await;
    // No reads after the first: only the feed can notice the session ended.
    let still = Timing {
        per_device: Duration::from_secs(3600),
        ..FAST
    };
    let mut world = world(Some(&fake), BTreeMap::new(), still).await;
    world
        .state(&format!("{LITTER}:litter_level"), |r| number(r).is_some())
        .await;
    world
        .state(&format!("{FEEDER}:fed_today"), |r| number(r).is_some())
        .await;
    fake.sign_out();
    world
        .feed("10 g")
        .await
        .expect("sent again after signing in");
    // Refused with code 5 on the old session, then sent once on the new one.
    let sessions: Vec<_> = fake
        .to("feedermini/save_dailyfeed")
        .iter()
        .map(|f| f.headers.get("x-session").cloned().unwrap_or_default())
        .collect();
    assert_eq!(sessions, ["session-1", "session-3"]);
    assert_eq!(fake.to("user/login").len(), 2);
    world.shutdown().await;
}

#[tokio::test]
async fn a_session_kept_from_the_last_run_is_used_without_signing_in() {
    let fake = home().await;
    fake.with(|state| state.sessions.push("kept".into()));
    let ledger = json!({
        "budget": irori_cloud::Budget::new(irori_cloud::Period::Day, 3_000, noon()),
        "sign_ins": irori_cloud::Budget::new(irori_cloud::Period::Day, SIGN_INS_A_DAY, noon()),
        "signed_in_at": noon() - 86_400,
        "session": Session::new("kept", format!("{}latest/", fake.passport), noon() + 86_400),
        "session_for": crate::fingerprint(&account()),
    });
    let mut world = world(
        Some(&fake),
        BTreeMap::from([("ledger".to_owned(), ledger)]),
        FAST,
    )
    .await;
    world
        .state(&format!("{LITTER}:litter_level"), |r| number(r).is_some())
        .await;
    assert!(fake.to("user/login").is_empty(), "no sign-in at start");
    world.shutdown().await;
}

#[tokio::test]
async fn a_session_another_app_keeps_ending_signs_in_rarely_and_says_why() {
    let fake = home().await;
    let slow = Timing {
        sign_in_gap: Duration::from_secs(900),
        ..FAST
    };
    let mut world = world(Some(&fake), BTreeMap::new(), slow).await;
    world
        .state(&format!("{FEEDER}:fed_today"), |r| number(r).is_some())
        .await;
    fake.sign_out();
    world.health("Another client").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.to("user/login").len(), 1, "not again within the gap");
    // A feed meanwhile says why it can't go out, rather than wait.
    let error = world.feed("10 g").await.expect_err("no session");
    assert!(format!("{error:?}").contains("retried"), "{error:?}");
    world.shutdown().await;
}

#[tokio::test]
async fn sign_ins_stop_for_the_day_at_the_most_allowed() {
    let fake = home().await;
    let spent = {
        let mut budget = irori_cloud::Budget::new(irori_cloud::Period::Day, SIGN_INS_A_DAY, noon());
        budget.spend(SIGN_INS_A_DAY, noon());
        budget
    };
    let ledger = json!({
        "budget": irori_cloud::Budget::new(irori_cloud::Period::Day, 3_000, noon()),
        "sign_ins": spent,
    });
    let world = world(
        Some(&fake),
        BTreeMap::from([("ledger".to_owned(), ledger)]),
        FAST,
    )
    .await;
    world.health("Daily sign-in limit").await;
    assert!(fake.to("user/login").is_empty());
    world.shutdown().await;
}

#[tokio::test]
async fn a_refused_password_is_not_tried_again() {
    let fake = home().await;
    fake.with(|state| state.login = Some(Answer::Error(122)));
    let world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world.health("rejected the email address or password").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.to("user/login").len(), 1);
    world.shutdown().await;
}

#[tokio::test]
async fn a_gateway_on_an_unknown_host_never_gets_the_password() {
    let fake = home().await;
    // The fake's own address isn't trusted here: it stands for a host Irori doesn't know.
    let (ctx, host) = host::connect();
    let cloud = Cloud::new(
        crate::cloud::http_client("irori-petkit-test").expect("a client"),
        fake.passport.clone(),
        account(),
    );
    let health = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&health);
    let mut ops = host.ops;
    tokio::spawn(async move {
        while let Some(op) = ops.recv().await {
            match op {
                host::Op::SetHealth(h) => seen.lock().expect("log").push(h),
                host::Op::Load(_, reply) => {
                    let _ = reply.send(Ok(None));
                }
                host::Op::Store(_, _, reply) => {
                    let _ = reply.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    let drive = tokio::spawn(drive(settings(), ctx, Some(cloud), FAST));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let said = health
            .lock()
            .expect("log")
            .iter()
            .any(|h| matches!(h, Health::Degraded(why) if why.contains("unrecognized")));
        if said {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never refused the gateway"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(fake.to("user/login").is_empty());
    drop(host.stop);
    drop(host.calls);
    let _ = tokio::time::timeout(Duration::from_secs(2), drive).await;
}

#[tokio::test]
async fn without_an_account_it_asks_for_one() {
    let world = world(None, BTreeMap::new(), FAST).await;
    world.health("Enter the PetKit account").await;
    world.shutdown().await;
}

#[tokio::test]
async fn a_restart_shows_the_last_readings_before_petkit_answers() {
    let saved = json!([{
        "listed": { "id": FEEDER, "name": "Kitchen feeder", "device_type": "feedermini" },
        "reading": { "food_low": true, "desiccant_days": 2.0 }
    }]);
    let mut world = world(None, BTreeMap::from([("devices".to_owned(), saved)]), FAST).await;
    let food = world
        .state(&format!("{FEEDER}:food_low"), |r| on(r).is_some())
        .await;
    assert_eq!(on(&food), Some(true));
    assert!(food.replayed);
    world.shutdown().await;
}

#[tokio::test]
async fn an_offline_device_is_unavailable() {
    let fake = home().await;
    fake.with(|state| {
        state
            .details
            .insert(LITTER.into(), Answer::Ok(json!({ "state": { "pim": 0 } })));
    });
    let world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world
        .until("the litter box unavailable", |log| {
            log.availability
                .iter()
                .any(|(target, availability)| {
                    matches!(target, AvailabilityTarget::Device(id) if id.as_str() == LITTER)
                        && *availability == Availability::Unavailable
                })
                .then_some(())
        })
        .await;
    world.shutdown().await;
}

#[tokio::test]
async fn polling_stops_at_the_days_share_and_feeds_still_go_out() {
    let fake = home().await;
    let spent = {
        let mut budget = irori_cloud::Budget::new(irori_cloud::Period::Day, 3_000, noon());
        budget.spend(2_990, noon());
        budget
    };
    let ledger = json!({
        "budget": spent,
        "sign_ins": irori_cloud::Budget::new(irori_cloud::Period::Day, SIGN_INS_A_DAY, noon()),
    });
    let world = world(
        Some(&fake),
        BTreeMap::from([("ledger".to_owned(), ledger)]),
        FAST,
    )
    .await;
    world.health("call budget used").await;
    assert!(
        fake.requests()
            .iter()
            .all(|r| !r.path.ends_with("/device_detail"))
    );
    // The device list came, so the feeder is known: a feed is still sent.
    world
        .until("the feeder", |log| {
            log.devices
                .iter()
                .any(|d| d.unique_id.as_str() == FEEDER)
                .then_some(())
        })
        .await;
    world
        .feed("5 g")
        .await
        .expect("a feed goes out past the share");
    world.shutdown().await;
}

#[tokio::test]
async fn the_device_list_is_still_fetched_again_after_signing_in_afresh() {
    let fake = home().await;
    let quick = Timing {
        relist: Duration::from_millis(100),
        ..FAST
    };
    let mut world = world(Some(&fake), BTreeMap::new(), quick).await;
    world
        .state(&format!("{FEEDER}:fed_today"), |r| number(r).is_some())
        .await;
    fake.sign_out();
    world
        .until("a second sign-in", |_| {
            (fake.to("user/login").len() == 2).then_some(())
        })
        .await;
    let listed = |fake: &Fake| {
        fake.to("group/family/list")
            .iter()
            .filter(|r| r.headers.get("x-session").map(String::as_str) == Some("session-3"))
            .count()
    };
    world
        .until("a listing with the new session", |_| {
            (listed(&fake) >= 1).then_some(())
        })
        .await;
    world.shutdown().await;
}

fn saved_feeder() -> BTreeMap<String, Value> {
    BTreeMap::from([(
        "devices".to_owned(),
        json!([{
            "listed": { "id": FEEDER, "name": "Kitchen feeder", "device_type": "feedermini" },
            "reading": { "food_low": false }
        }]),
    )])
}

#[tokio::test]
async fn a_sign_in_that_keeps_failing_is_rationed_too() {
    let gap = Timing {
        sign_in_gap: Duration::from_secs(900),
        ..FAST
    };
    for answer in [Answer::Http(500), Answer::Http(429), Answer::Error(1)] {
        for stored in [BTreeMap::new(), saved_feeder()] {
            let fake = home().await;
            fake.with(|state| state.login = Some(answer.clone()));
            let restored = !stored.is_empty();
            let world = world(Some(&fake), stored, gap).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                fake.to("user/login").len(),
                1,
                "{answer:?}, restored devices: {restored}"
            );
            world.shutdown().await;
        }
    }
}

#[tokio::test]
async fn a_failed_sign_in_counts_against_the_gap_after_a_restart() {
    let fake = home().await;
    let ledger = json!({
        "budget": irori_cloud::Budget::new(irori_cloud::Period::Day, 3_000, noon()),
        "sign_ins": irori_cloud::Budget::new(irori_cloud::Period::Day, SIGN_INS_A_DAY, noon()),
        "tried_at": noon() - 60,
    });
    let gap = Timing {
        sign_in_gap: Duration::from_secs(900),
        ..FAST
    };
    let world = world(
        Some(&fake),
        BTreeMap::from([("ledger".to_owned(), ledger)]),
        gap,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fake.to("user/login").is_empty(), "tried a minute ago");
    world.shutdown().await;
}

#[tokio::test]
async fn a_sign_in_refused_with_an_unknown_code_is_not_tried_again() {
    let fake = home().await;
    fake.with(|state| state.login = Some(Answer::Error(9_999)));
    let world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world.health("Sign-in is not retried").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.to("user/login").len(), 1);
    world.shutdown().await;
}

#[tokio::test]
async fn a_feed_while_the_password_is_refused_is_answered_at_once() {
    let fake = home().await;
    fake.with(|state| state.login = Some(Answer::Error(122)));
    let world = world(Some(&fake), saved_feeder(), FAST).await;
    world.health("rejected the email address or password").await;
    for _ in 0..2 {
        let error = world.feed("10 g").await.expect_err("no session");
        assert!(format!("{error:?}").contains("rejected"), "{error:?}");
    }
    assert!(fake.to("feedermini/save_dailyfeed").is_empty());
    assert_eq!(fake.to("user/login").len(), 1);
    world.shutdown().await;
}

#[tokio::test]
async fn a_device_list_that_isnt_a_list_is_unreadable_not_empty() {
    let fake = home().await;
    let cloud = Cloud::new(
        crate::cloud::http_client("irori-petkit-test").expect("a client"),
        fake.passport.clone(),
        account(),
    )
    .trusting("127.0.0.1");
    let session = cloud.sign_in(noon()).await.expect("signed in");
    for groups in [json!({}), json!(null), json!("changed")] {
        fake.with(|state| state.groups = groups.clone());
        assert!(cloud.devices(&session, noon()).await.is_err(), "{groups}");
    }
    fake.with(|state| {
        state.groups = json!([{ "groupId": 7, "deviceList": [] }]);
        state.rosters.insert("7".into(), json!({ "changed": true }));
    });
    assert!(cloud.devices(&session, noon()).await.is_err(), "roster");
    fake.with(|state| state.groups = json!([]));
    assert_eq!(
        cloud.devices(&session, noon()).await.expect("read").0.len(),
        0
    );
}

#[tokio::test]
async fn reads_pause_while_petkit_is_busy() {
    let fake = home().await;
    fake.with(|state| {
        state.details.insert(FEEDER.into(), Answer::Http(503));
        state.details.insert(LITTER.into(), Answer::Http(503));
    });
    let world = world(Some(&fake), BTreeMap::new(), EAGER).await;
    world.health("busy").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let reads = fake
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/device_detail"))
        .count();
    // Without the pause, about one read every 20 ms.
    assert!(reads <= 3, "{reads} reads while busy");
    world.shutdown().await;
}

#[tokio::test]
async fn a_device_whose_reads_keep_being_refused_turns_unavailable() {
    let fake = home().await;
    fake.with(|state| {
        state.details.insert(FEEDER.into(), Answer::Error(9_999));
    });
    let world = world(Some(&fake), BTreeMap::new(), EAGER).await;
    world
        .until("the feeder unavailable", |log| {
            log.availability
                .iter()
                .any(|(target, availability)| {
                    matches!(target, AvailabilityTarget::Device(id) if id.as_str() == FEEDER)
                        && *availability == Availability::Unavailable
                })
                .then_some(())
        })
        .await;
    assert!(fake.to("feedermini/device_detail").len() >= 3);
    world.shutdown().await;
}

#[tokio::test]
async fn a_sign_in_attempt_is_saved_before_the_login_goes_out() {
    let fake = home().await;
    fake.with(|state| state.login = Some(Answer::Http(500)));
    let world = world(Some(&fake), BTreeMap::new(), FAST).await;
    // Well before the 60 s save tick: only the save before the login can have written it.
    let tried = world
        .until("the attempt saved", |log| {
            log.stored
                .get("ledger")
                .and_then(|l| l["tried_at"].as_u64())
        })
        .await;
    assert_eq!(tried, noon());
    world.shutdown().await;
}

#[tokio::test]
async fn a_sign_in_that_never_reached_petkit_doesnt_use_up_the_day() {
    // Nothing listens on port 1: the connection is refused, so nothing is sent.
    let (ctx, host) = host::connect();
    let cloud = Cloud::new(
        crate::cloud::http_client("irori-petkit-test").expect("a client"),
        "http://127.0.0.1:1/",
        account(),
    );
    let stored = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&stored);
    let mut ops = host.ops;
    tokio::spawn(async move {
        while let Some(op) = ops.recv().await {
            match op {
                host::Op::Store(key, Some(value), reply) => {
                    if key == "ledger" {
                        seen.lock().expect("log").push(value);
                    }
                    let _ = reply.send(Ok(()));
                }
                host::Op::Load(_, reply) => {
                    let _ = reply.send(Ok(None));
                }
                _ => {}
            }
        }
    });
    let drive = tokio::spawn(drive(settings(), ctx, Some(cloud), FAST));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ledgers = stored.lock().expect("log").clone();
        // The first save is the attempt, counted; a later one gives it back.
        let spent: Vec<u64> = ledgers
            .iter()
            .filter_map(|l| l["sign_ins"]["spent"].as_u64())
            .collect();
        if spent.first() == Some(&1) && spent.last() == Some(&0) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{spent:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(host.stop);
    drop(host.calls);
    let _ = tokio::time::timeout(Duration::from_secs(2), drive).await;
}

#[tokio::test]
async fn the_feed_amount_is_kept_and_reported_and_serve_dispenses_it() {
    let fake = home().await;
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;
    let amount = world
        .state(&format!("{FEEDER}:feed_amount"), |r| r.state.is_some())
        .await;
    assert_eq!(
        amount.state,
        Some(State::Number(irori_types::NumberState { value: 10.0 })),
        "the default"
    );
    world
        .call(
            FEEDER,
            "feed_amount",
            Service::NumberSetValue(NumberSetValue { value: 25.0 }),
        )
        .await
        .expect("set");
    world
        .state(&format!("{FEEDER}:feed_amount"), |r| {
            r.state == Some(State::Number(irori_types::NumberState { value: 25.0 }))
        })
        .await;
    assert!(
        fake.to("feedermini/save_dailyfeed").is_empty(),
        "setting the amount feeds nothing"
    );
    world
        .call(FEEDER, "serve", Service::ButtonPress)
        .await
        .expect("served");
    let feeds = fake.to("feedermini/save_dailyfeed");
    assert_eq!(feeds.len(), 1);
    assert_eq!(feeds[0].form.get("amount").map(String::as_str), Some("25"));
    world.shutdown().await;
}

#[tokio::test]
async fn a_litter_box_cleans_and_pauses_what_it_is_doing() {
    let fake = home().await;
    let mut world = world(Some(&fake), BTreeMap::new(), FAST).await;
    world
        .state(&format!("{LITTER}:status"), |r| text(r).is_some())
        .await;
    world
        .call(LITTER, "clean", Service::ButtonPress)
        .await
        .expect("cleaning");
    let sent = fake.to("t4/controlDevice");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].form.get("id").map(String::as_str), Some(LITTER));
    assert_eq!(
        sent[0].form.get("kv").map(String::as_str),
        Some(r#"{"start_action":0}"#)
    );
    assert_eq!(sent[0].form.get("type").map(String::as_str), Some("start"));

    // Idle: nothing to pause, and nothing is sent.
    let idle = world.call(LITTER, "pause", Service::ButtonPress).await;
    assert!(idle.is_err());
    assert_eq!(fake.to("t4/controlDevice").len(), 1);

    // Dumping: pausing names what it's doing.
    fake.with(|state| {
        state.details.insert(
            LITTER.into(),
            Answer::Ok(json!({ "state": { "workState": { "workMode": 1, "workProcess": 10 } } })),
        );
    });
    world
        .state(&format!("{LITTER}:status"), |r| {
            text(r).as_deref() == Some("dumping")
        })
        .await;
    world
        .call(LITTER, "pause", Service::ButtonPress)
        .await
        .expect("paused");
    let sent = fake.to("t4/controlDevice");
    assert_eq!(
        sent.last()
            .and_then(|r| r.form.get("kv"))
            .map(String::as_str),
        Some(r#"{"stop_action":1}"#)
    );
    world.shutdown().await;
}
