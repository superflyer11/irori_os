//! Integration tests for the Hildebrand Glow (Glowmarkt) protocol against a local fake server.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use irori_protocol::host::{self, Op};
use irori_protocol::{Health, PastAsk, PastHour};
use irori_types::{
    Capabilities, DeviceDescription, EntityDescription, SensorClass, State, StateClass,
    StateReport, Timestamp, UniqueId,
};
use serde_json::{Value, json};

use crate::cloud::{APPLICATION_ID, Cloud, http_client};
use crate::fake::{Fake, Response};
use crate::settings::Settings;
use crate::{Timing, drive};

/// Fixed "now": 2026-12-01T16:30:00Z.
const NOW: u64 = 1_796_142_600;
/// 2026-12-01T14:00:00Z (2.5 hours earlier).
const HOUR_14: u64 = 1_796_133_600;
/// 2026-12-01T15:00:00Z (1.5 hours earlier).
const HOUR_15: u64 = 1_796_137_200;

fn fixed_now() -> u64 {
    NOW
}

fn test_timing(poll_floor: Duration) -> Timing {
    Timing {
        poll_floor,
        relist: Duration::from_secs(3600),
        lookback_secs: 48 * 3600,
        pace_cap: Some(poll_floor),
        now: fixed_now,
    }
}

fn test_settings() -> Settings {
    serde_json::from_value(json!({
        "username": "home@example.com",
        "password": "bright-password",
        "poll_interval_minutes": 30,
        "daily_calls": 240,
    }))
    .expect("valid settings")
}

/// Captured protocol operations from the host end of [`ProtocolContext`].
#[derive(Debug, Default)]
struct Captured {
    devices: Vec<DeviceDescription>,
    entities: Vec<EntityDescription>,
    hours: Vec<(UniqueId, Vec<PastHour>)>,
    reports: Vec<StateReport>,
    health: Vec<Health>,
    storage: BTreeMap<String, Value>,
    networks: Vec<irori_types::Network>,
}

/// Spawns the protocol with a harness that records every op and state report.
struct Harness {
    captured: Arc<Mutex<Captured>>,
    stop: tokio::sync::watch::Sender<bool>,
    _calls: tokio::sync::mpsc::Sender<irori_protocol::IncomingCall>,
    actions: tokio::sync::mpsc::Sender<irori_protocol::IncomingAction>,
    task: tokio::task::JoinHandle<()>,
}

impl Harness {
    fn start(
        fake: &Fake,
        settings: Settings,
        timing: Timing,
        initial_storage: BTreeMap<String, Value>,
    ) -> Self {
        let (ctx, mut host) = host::connect();
        let captured = Arc::new(Mutex::new(Captured {
            storage: initial_storage,
            ..Captured::default()
        }));
        let cap_ops = Arc::clone(&captured);
        let cap_reports = Arc::clone(&captured);

        let cloud = settings.account().map(|account| {
            let http = http_client("irori-glowmarkt-test/0.1.0").expect("http client");
            Cloud::new(http, fake.base_url.clone(), account)
        });

        let stop = host.stop;
        let _calls = host.calls;
        let actions = host.actions;

        let proto = tokio::spawn(async move {
            drive(settings, ctx, cloud, timing)
                .await
                .expect("protocol exited cleanly");
        });

        let host_task = tokio::spawn(async move {
            let reports = host.reports;
            loop {
                tokio::select! {
                    op = host.ops.recv() => {
                        let Some(op) = op else { break };
                        let mut c = cap_ops.lock().expect("captured");
                        match op {
                            Op::DescribeDevice(d, reply) => {
                                c.devices.push(d);
                                let _ = reply.send(Ok(()));
                            }
                            Op::DescribeEntity(e, reply) => {
                                c.entities.push(e);
                                let _ = reply.send(Ok(()));
                            }
                            Op::RecordHours(uid, hours, reply) => {
                                c.hours.push((uid, hours));
                                let _ = reply.send(Ok(()));
                            }
                            Op::SetHealth(h) => c.health.push(h),
                            Op::SetNetworks(n) => c.networks = n,
                            Op::Load(key, reply) => {
                                let _ = reply.send(Ok(c.storage.get(&key).cloned()));
                            }
                            Op::Store(key, val, reply) => {
                                match val {
                                    Some(v) => { c.storage.insert(key, v); }
                                    None => { c.storage.remove(&key); }
                                }
                                let _ = reply.send(Ok(()));
                            }
                            Op::SetAvailability(_, _, reply)
                            | Op::RemoveDevice(_, reply)
                            | Op::RemoveEntity(_, reply) => {
                                let _ = reply.send(Ok(()));
                            }
                            Op::SetWaiting(_)
                            | Op::SetUnmodeled(_)
                            | Op::SuggestLayout(_)
                            | Op::SetAvailableActions(_)
                            | Op::SetActionOpen(_, _) => {}
                        }
                    }
                    () = reports.ready() => {
                        let batch = reports.drain();
                        cap_reports.lock().expect("captured").reports.extend(batch);
                    }
                }
            }
            let _ = proto.await;
        });

        Self {
            captured,
            stop,
            _calls,
            actions,
            task: host_task,
        }
    }

    async fn wait_for(&self, pred: impl Fn(&Captured) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if pred(&self.captured.lock().expect("captured")) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for condition; captured={:?}",
                self.captured.lock().expect("captured")
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn stop(self) {
        let _ = self.stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
    }
}

fn dual_fuel_ves() -> Value {
    json!([{
        "veId": "ve-home-1",
        "name": "My Home",
        "postalCode": "SW1A 1AA",
        "resources": [
            {
                "resourceId": "res-elec",
                "name": "electricity consumption",
                "classifier": "electricity.consumption",
                "baseUnit": "kWh",
                "active": true,
                "dataSourceType": "DCC"
            },
            {
                "resourceId": "res-gas",
                "name": "gas consumption",
                "classifier": "gas.consumption",
                "baseUnit": "kWh",
                "active": true,
                "dataSourceType": "DCC"
            },
            {
                "resourceId": "res-elec-cost",
                "name": "electricity cost",
                "classifier": "electricity.consumption.cost",
                "baseUnit": "pence",
                "active": true,
                "dataSourceType": "DCC"
            }
        ]
    }])
}

#[tokio::test]
async fn discovers_electricity_and_gas_records_hourly_history_and_caches_session() {
    let fake = Fake::start().await;
    fake.with(|s| {
        s.virtual_entities = dual_fuel_ves();
        s.readings.insert(
            "res-elec".into(),
            json!({
                "status": "OK",
                "units": "kWh",
                "data": [
                    [HOUR_14, 0.42],
                    [HOUR_15, 0.35],
                    [HOUR_15 + 3600, null]
                ]
            }),
        );
        s.readings.insert(
            "res-gas".into(),
            json!({
                "status": "OK",
                "units": "kWh",
                "data": [
                    [HOUR_14, 1.25],
                    [HOUR_15, 0.80]
                ]
            }),
        );
    });

    let harness = Harness::start(
        &fake,
        test_settings(),
        test_timing(Duration::from_secs(60)),
        BTreeMap::new(),
    );

    harness
        .wait_for(|c| c.hours.len() >= 2 && c.health.contains(&Health::Running))
        .await;

    let saved_storage = {
        let c = harness.captured.lock().expect("captured");
        assert_eq!(c.devices.len(), 1);
        assert_eq!(c.devices[0].unique_id.as_str(), "ve-home-1");
        assert_eq!(c.entities.len(), 2);
        for entity in &c.entities {
            let Capabilities::Sensor(sensor) = &entity.capabilities else {
                panic!("expected sensor");
            };
            assert_eq!(sensor.device_class, Some(SensorClass::Energy));
            assert_eq!(sensor.unit.as_deref(), Some("kWh"));
            assert_eq!(sensor.state_class, Some(StateClass::TotalIncreasing));
        }

        // Verify hourly readings are stamped at HOUR_14 and HOUR_15, NOT NOW (16:30).
        let elec_hours = c
            .hours
            .iter()
            .find(|(uid, _)| uid.as_str() == "ve-home-1_electricity")
            .expect("electricity hours");
        assert_eq!(elec_hours.1.len(), 2);
        assert_eq!(elec_hours.1[0].start.as_jiff().as_second(), HOUR_14 as i64);
        assert_eq!(elec_hours.1[0].value, 0.42);
        assert_eq!(elec_hours.1[1].start.as_jiff().as_second(), HOUR_15 as i64);
        assert_eq!(elec_hours.1[1].value, 0.35);

        // Today's total reported via StateReport (0.42 + 0.35 = 0.77 kWh).
        let elec_report = c
            .reports
            .iter()
            .find(|r| r.unique_id.as_str() == "ve-home-1_electricity")
            .expect("elec report");
        assert_eq!(
            elec_report.state,
            Some(State::Sensor(irori_types::SensorState {
                value: irori_types::SensorValue::Number(0.77)
            }))
        );

        assert_eq!(c.networks.len(), 1);
        c.storage.clone()
    };

    // Verify applicationId header, auth payload, and PT1H readings query parameters.
    let reqs = fake.requests();
    let auth_reqs: Vec<_> = reqs.iter().filter(|r| r.path == "/api/v0-1/auth").collect();
    assert_eq!(auth_reqs.len(), 1);
    assert_eq!(
        auth_reqs[0]
            .headers
            .get("applicationid")
            .map(String::as_str),
        Some(APPLICATION_ID)
    );
    let auth_body: Value = serde_json::from_str(&auth_reqs[0].body).expect("auth json");
    assert_eq!(auth_body["username"], json!("home@example.com"));
    assert_eq!(auth_body["password"], json!("bright-password"));

    let readings_req = reqs
        .iter()
        .find(|r| r.path == "/api/v0-1/resource/res-elec/readings")
        .expect("readings request");
    assert_eq!(
        readings_req.query.get("period").map(String::as_str),
        Some("PT1H")
    );
    assert_eq!(
        readings_req.query.get("function").map(String::as_str),
        Some("sum")
    );
    assert_eq!(
        readings_req.query.get("offset").map(String::as_str),
        Some("0")
    );

    harness.stop().await;

    // Restart with saved storage: must reuse cached session token without calling /auth again!
    let harness2 = Harness::start(
        &fake,
        test_settings(),
        test_timing(Duration::from_secs(60)),
        saved_storage,
    );
    harness2
        .wait_for(|c| c.hours.len() >= 2 && c.health.contains(&Health::Running))
        .await;
    let auth_count = fake
        .requests()
        .iter()
        .filter(|r| r.path == "/api/v0-1/auth")
        .count();
    assert_eq!(auth_count, 1, "restart reused cached session token");
    harness2.stop().await;
}

#[tokio::test]
async fn electricity_only_account_describes_only_electricity() {
    let fake = Fake::start().await;
    fake.with(|s| {
        s.virtual_entities = json!([{
            "veId": "ve-elec-only",
            "name": "Flat",
            "resources": [{
                "resourceId": "res-elec",
                "name": "electricity consumption",
                "classifier": "electricity.consumption",
                "baseUnit": "kWh",
                "active": true,
                "dataSourceType": "DCC"
            }]
        }]);
        s.readings.insert(
            "res-elec".into(),
            json!({ "status": "OK", "data": [[HOUR_14, 0.5]] }),
        );
    });

    let harness = Harness::start(
        &fake,
        test_settings(),
        test_timing(Duration::from_secs(60)),
        BTreeMap::new(),
    );
    harness
        .wait_for(|c| !c.hours.is_empty() && c.health.contains(&Health::Running))
        .await;

    {
        let c = harness.captured.lock().expect("captured");
        assert_eq!(c.entities.len(), 1);
        assert_eq!(c.entities[0].unique_id.as_str(), "ve-elec-only_electricity");
    }
    harness.stop().await;
}

#[tokio::test]
async fn late_arriving_reading_is_recorded_at_its_earlier_hour_timestamp() {
    let fake = Fake::start().await;
    fake.with(|s| {
        s.virtual_entities = json!([{
            "veId": "ve-1",
            "name": "Home",
            "resources": [{
                "resourceId": "res-elec",
                "name": "electricity consumption",
                "classifier": "electricity.consumption",
                "baseUnit": "kWh",
                "active": true
            }]
        }]);
        // First poll: HOUR_14 hasn't arrived from DCC yet (null); HOUR_15 is partial.
        s.readings_queue.push_back(Response::ok(json!({
            "status": "OK",
            "data": [
                [HOUR_14, null],
                [HOUR_15, 0.12]
            ]
        })));
        // Second poll: HOUR_14 arrives late and HOUR_15 is updated to full hour.
        s.readings_queue.push_back(Response::ok(json!({
            "status": "OK",
            "data": [
                [HOUR_14, 0.88],
                [HOUR_15, 0.35]
            ]
        })));
    });

    let harness = Harness::start(
        &fake,
        test_settings(),
        test_timing(Duration::from_millis(25)),
        BTreeMap::new(),
    );

    harness.wait_for(|c| c.hours.len() >= 2).await;

    {
        let c = harness.captured.lock().expect("captured");
        // First batch had only HOUR_15.
        assert_eq!(c.hours[0].1.len(), 1);
        assert_eq!(c.hours[0].1[0].start.as_jiff().as_second(), HOUR_15 as i64);
        assert_eq!(c.hours[0].1[0].value, 0.12);

        // Second batch backfills HOUR_14 at HOUR_14's timestamp and updates HOUR_15.
        assert_eq!(c.hours[1].1.len(), 2);
        assert_eq!(c.hours[1].1[0].start.as_jiff().as_second(), HOUR_14 as i64);
        assert_eq!(c.hours[1].1[0].value, 0.88);
        assert_eq!(c.hours[1].1[1].start.as_jiff().as_second(), HOUR_15 as i64);
        assert_eq!(c.hours[1].1[1].value, 0.35);
    }
    harness.stop().await;
}

#[tokio::test]
async fn reauthenticates_once_on_401_and_recovers() {
    let fake = Fake::start().await;
    fake.with(|s| {
        s.virtual_entities = json!([{
            "veId": "ve-1",
            "name": "Home",
            "resources": [{
                "resourceId": "res-elec",
                "name": "electricity consumption",
                "classifier": "electricity.consumption",
                "baseUnit": "kWh",
                "active": true
            }]
        }]);
        // First readings call returns 401 (expired session); retry succeeds.
        s.readings_queue
            .push_back(Response::status(401, json!({ "error": "expired" })));
        s.readings.insert(
            "res-elec".into(),
            json!({ "status": "OK", "data": [[HOUR_14, 0.55]] }),
        );
    });

    let harness = Harness::start(
        &fake,
        test_settings(),
        test_timing(Duration::from_secs(60)),
        BTreeMap::new(),
    );
    harness
        .wait_for(|c| !c.hours.is_empty() && c.health.contains(&Health::Running))
        .await;

    let auth_count = fake
        .requests()
        .iter()
        .filter(|r| r.path == "/api/v0-1/auth")
        .count();
    assert_eq!(auth_count, 2, "initial auth + re-auth after 401");
    harness.stop().await;
}

#[tokio::test]
async fn bad_login_marks_degraded_and_stops_retrying() {
    let fake = Fake::start().await;
    fake.with(|s| {
        s.auth_queue.push_back(Response::status(
            401,
            json!({ "valid": false, "error": "invalid credentials" }),
        ));
    });

    let harness = Harness::start(
        &fake,
        test_settings(),
        test_timing(Duration::from_millis(20)),
        BTreeMap::new(),
    );
    harness
        .wait_for(|c| {
            c.health.iter().any(|h| {
                matches!(h, Health::Degraded(msg) if msg.contains("rejected the username or password"))
            })
        })
        .await;

    // Wait briefly and verify it does NOT hammer /auth repeatedly.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let auth_count = fake
        .requests()
        .iter()
        .filter(|r| r.path == "/api/v0-1/auth")
        .count();
    assert_eq!(auth_count, 1);
    harness.stop().await;
}

#[tokio::test]
async fn rate_limit_429_honours_retry_after_and_recovers() {
    let fake = Fake::start().await;
    fake.with(|s| {
        s.virtual_entities = json!([{
            "veId": "ve-1",
            "name": "Home",
            "resources": [{
                "resourceId": "res-elec",
                "name": "electricity consumption",
                "classifier": "electricity.consumption",
                "baseUnit": "kWh",
                "active": true
            }]
        }]);
        s.readings_queue.push_back(
            Response::status(429, json!({ "error": "rate limited" }))
                .with_header("Retry-After", "0"),
        );
        s.readings.insert(
            "res-elec".into(),
            json!({ "status": "OK", "data": [[HOUR_14, 0.33]] }),
        );
    });

    let harness = Harness::start(
        &fake,
        test_settings(),
        test_timing(Duration::from_secs(60)),
        BTreeMap::new(),
    );

    harness
        .wait_for(|c| !c.hours.is_empty() && c.health.contains(&Health::Running))
        .await;

    {
        let c = harness.captured.lock().expect("captured");
        assert!(
            c.health
                .iter()
                .any(|h| matches!(h, Health::Degraded(msg) if msg.contains("rate limit"))),
            "should report Degraded on 429: {:?}",
            c.health
        );
    }
    harness.stop().await;
}

#[tokio::test]
async fn serves_on_demand_hourly_history_via_incoming_history() {
    let fake = Fake::start().await;
    fake.with(|s| {
        s.virtual_entities = json!([{
            "veId": "ve-1",
            "name": "Home",
            "resources": [{
                "resourceId": "res-elec",
                "name": "electricity consumption",
                "classifier": "electricity.consumption",
                "baseUnit": "kWh",
                "active": true
            }]
        }]);
        s.readings.insert(
            "res-elec".into(),
            json!({
                "status": "OK",
                "data": [
                    [HOUR_14 - 86_400, 0.91],
                    [HOUR_15 - 86_400, 0.44]
                ]
            }),
        );
    });

    let harness = Harness::start(
        &fake,
        test_settings(),
        test_timing(Duration::from_secs(60)),
        BTreeMap::new(),
    );
    harness
        .wait_for(|c| c.health.contains(&Health::Running))
        .await;

    let since =
        Timestamp::from_jiff(jiff::Timestamp::from_second((HOUR_14 - 86_400) as i64).expect("ts"));
    let until = Timestamp::from_jiff(jiff::Timestamp::from_second(HOUR_14 as i64).expect("ts"));
    let (incoming, reply) = host::incoming_history(PastAsk {
        unique_id: UniqueId::try_from("ve-1_electricity").expect("uid"),
        since,
        until,
        hourly: true,
    });
    harness.actions.send(incoming).await.expect("send history");
    let past = reply.await.expect("reply").expect("ok");
    assert_eq!(past.hours.len(), 2);
    assert_eq!(past.hours[0].value, 0.91);
    assert_eq!(past.hours[1].value, 0.44);

    harness.stop().await;
}
