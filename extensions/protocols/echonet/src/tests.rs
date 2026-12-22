//! The protocol against fake nodes on loopback. Nothing here reaches the real network: the
//! "search" goes to each fake's own loopback port.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use irori_protocol::host::{self, Reports};
use irori_protocol::{AvailabilityTarget, Health, IncomingCall, ProtocolError, ServiceError};
use irori_types::{
    Availability, Context, ContextId, DeviceDescription, EntityDescription, Origin, SensorValue,
    Service, ServiceCall, State, UniqueId, WaterHeaterMode, WaterHeaterOperationMode,
};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};

use crate::fake::{self, Fake, home};
use crate::frame::{self, Eoj, Property};
use crate::node::Timing;
use crate::{Options, drive};

#[derive(Debug, Default)]
struct Log {
    health: Vec<Health>,
    availability: Vec<(String, Availability)>,
    devices: Vec<DeviceDescription>,
    entities: Vec<EntityDescription>,
}

struct World {
    calls: mpsc::Sender<IncomingCall>,
    actions: mpsc::Sender<irori_protocol::IncomingAction>,
    reports: Reports,
    log: Arc<Mutex<Log>>,
    asked: AtomicU32,
    /// Where the extension listens.
    address: SocketAddr,
    _stop: watch::Sender<bool>,
    drive: tokio::task::JoinHandle<Result<(), ProtocolError>>,
}

const FAST: Timing = Timing {
    setup: Duration::from_millis(300),
    poll: Duration::from_millis(300),
    set: Duration::from_millis(500),
    retry: Duration::from_millis(300),
};

async fn world(fakes: &[&Fake]) -> World {
    let addresses: Vec<SocketAddr> = fakes.iter().map(|fake| fake.address).collect();
    world_with(addresses, Duration::from_millis(200), true).await
}

async fn world_with(search: Vec<SocketAddr>, poll: Duration, anyone: bool) -> World {
    world_every(search, poll, anyone, Duration::from_millis(400)).await
}

async fn world_every(
    search: Vec<SocketAddr>,
    poll: Duration,
    anyone: bool,
    search_every: Duration,
) -> World {
    world_kept(search, poll, anyone, search_every, Kept::default()).await
}

/// What the extension stored, shared between worlds to stand for a restart.
type Kept = Arc<Mutex<std::collections::BTreeMap<String, serde_json::Value>>>;

async fn world_kept(
    search: Vec<SocketAddr>,
    poll: Duration,
    anyone: bool,
    search_every: Duration,
    kept: Kept,
) -> World {
    let (ctx, host) = irori_protocol::host::connect();
    let log = Arc::new(Mutex::new(Log::default()));
    let recorded = Arc::clone(&log);
    let mut ops = host.ops;
    tokio::spawn(async move {
        while let Some(op) = ops.recv().await {
            match op {
                host::Op::DescribeDevice(device, reply) => {
                    recorded.lock().expect("log").devices.push(device);
                    let _ = reply.send(Ok(()));
                }
                host::Op::DescribeEntity(entity, reply) => {
                    recorded.lock().expect("log").entities.push(entity);
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetAvailability(target, availability, reply) => {
                    let device = match target {
                        AvailabilityTarget::Device(id) => id.as_str().to_owned(),
                        AvailabilityTarget::Entities(_) => "entities".to_owned(),
                    };
                    recorded
                        .lock()
                        .expect("log")
                        .availability
                        .push((device, availability));
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetHealth(health) => recorded.lock().expect("log").health.push(health),
                host::Op::RemoveEntity(_, reply) | host::Op::RemoveDevice(_, reply) => {
                    let _ = reply.send(Ok(()));
                }
                host::Op::SetWaiting(_)
                | host::Op::SetUnmodeled(_)
                | host::Op::SuggestLayout(_)
                | host::Op::SetActionOpen(_, _)
                | host::Op::SetAvailableActions(_)
                | host::Op::SetNetworks(_)
                | host::Op::RecordHours(_, _, _) => {}
                host::Op::Load(key, reply) => {
                    let _ = reply.send(Ok(kept.lock().expect("kept").get(&key).cloned()));
                }
                host::Op::Store(key, value, reply) => {
                    let mut kept = kept.lock().expect("kept");
                    match value {
                        Some(value) => kept.insert(key, value),
                        None => kept.remove(&key),
                    };
                    let _ = reply.send(Ok(()));
                }
            }
        }
    });
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("loopback"));
    let address = socket.local_addr().expect("address");
    let options = Options {
        poll,
        timing: FAST,
        search_every,
        known: search.clone(),
        search,
        anyone,
        // Every fake is on 127.0.0.1, told apart by its port.
        exact_ports: true,
    };
    let drive = tokio::spawn(drive(options, ctx, socket));
    World {
        calls: host.calls,
        actions: host.actions,
        reports: host.reports,
        log,
        asked: AtomicU32::new(0),
        address,
        _stop: host.stop,
        drive,
    }
}

impl World {
    async fn until(&self, what: &str, check: impl Fn(&Log) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !check(&self.log.lock().expect("log")) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}: {:?}",
                self.log.lock().expect("log")
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Collects reports until every id in `want` has a known value.
    async fn states(&self, want: &[String]) -> BTreeMap<String, Option<State>> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut seen = BTreeMap::new();
        loop {
            for report in self.reports.drain() {
                seen.insert(report.unique_id.as_str().to_owned(), report.state);
            }
            if want
                .iter()
                .all(|id| seen.get(id).is_some_and(Option::is_some))
            {
                return seen;
            }
            tokio::select! {
                _ = self.reports.ready() => {}
                _ = tokio::time::sleep_until(deadline) => panic!("missing reports; got {seen:?}"),
            }
        }
    }

    /// Collects reports until `id` is reported as `check` wants; returns that report's cause.
    async fn until_state(
        &self,
        id: &str,
        check: impl Fn(&Option<State>) -> bool,
    ) -> Option<ContextId> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(report) = self
                .reports
                .drain()
                .into_iter()
                .find(|report| report.unique_id.as_str() == id && check(&report.state))
            {
                return report.caused_by;
            }
            tokio::select! {
                _ = self.reports.ready() => {}
                _ = tokio::time::sleep_until(deadline) => panic!("{id} never reported as wanted"),
            }
        }
    }

    async fn ask(
        &self,
        id: &str,
        service: Service,
    ) -> (oneshot::Receiver<Result<(), ServiceError>>, ContextId) {
        let count = self.asked.fetch_add(1, Ordering::Relaxed);
        let context = ContextId::try_from(format!("01K5B2Q9A1B2C3D4E5F6G7H8{count:02}").as_str())
            .expect("context");
        let (incoming, answer) = host::incoming_call(ServiceCall {
            unique_id: UniqueId::try_from(id).expect("id"),
            service,
            context: Context {
                id: context.clone(),
                parent_id: None,
                origin: Origin::System,
            },
        });
        self.calls.send(incoming).await.expect("running");
        (answer, context)
    }

    async fn shutdown(self) {
        self.drive.abort();
        let _ = self.drive.await;
    }
}

fn number(state: &Option<State>) -> f64 {
    match state {
        Some(State::Sensor(sensor)) => match sensor.value {
            SensorValue::Number(value) => value,
            SensorValue::Text(_) => panic!("text, not a number"),
        },
        other => panic!("not a sensor: {other:?}"),
    }
}

fn mode(state: &Option<State>) -> Option<&str> {
    match state {
        Some(State::WaterHeater(heater)) => Some(heater.operation_mode.as_str()),
        _ => None,
    }
}

fn heating(name: &str) -> Service {
    Service::WaterHeaterSetOperationMode(WaterHeaterOperationMode {
        operation_mode: WaterHeaterMode::named(name).expect("a mode"),
    })
}

fn key(identification: &[u8], eoj: Eoj, suffix: &str) -> String {
    format!("{}-{eoj}-{suffix}", fake::id_hex(identification))
}

#[tokio::test]
async fn the_home_is_found_and_read_without_an_account() {
    let heater_id = fake::identification(0x06, 0x01);
    let board_id = fake::identification(0x0B, 0x02);
    let solar_id = fake::identification(0x0B, 0x03);
    let heater = fake::start(heater_id.clone(), home::heater()).await;
    let board = fake::start(board_id.clone(), home::board()).await;
    let solar = fake::start(solar_id.clone(), home::solar()).await;
    let world = world(&[&heater, &board, &solar]).await;

    let want = [
        key(&heater_id, home::HEATER, "water_heater"),
        key(&heater_id, home::HEATER, "water_temperature"),
        key(&heater_id, home::HEATER, "hot_water_remaining"),
        key(&heater_id, home::HEATER, "energy"),
        key(&board_id, home::BOARD, "energy_from_grid"),
        key(&board_id, home::BOARD, "energy_to_grid"),
        key(&board_id, home::BOARD, "grid_power"),
        key(&board_id, home::BOARD, "current_t"),
        key(&board_id, home::BOARD, "voltage_r_n"),
        key(&solar_id, home::SOLAR, "generating"),
        key(&solar_id, home::SOLAR, "energy_generated"),
    ];
    let states = world.states(&want).await;
    assert_eq!(mode(&states[&want[0]]), Some("auto"));
    let Some(State::WaterHeater(tank)) = &states[&want[0]] else {
        panic!("a heater");
    };
    assert_eq!(tank.current_temperature, Some(71.0));
    assert_eq!(tank.target_temperature, Some(80.0));
    assert_eq!(number(&states[&want[1]]), 71.0);
    assert_eq!(number(&states[&want[2]]), 290.0);
    assert_eq!(number(&states[&want[3]]), 2645.088);
    assert_eq!(number(&states[&want[4]]), 13723.949);
    assert_eq!(number(&states[&want[5]]), 5074.83);
    assert_eq!(number(&states[&want[6]]), 3995.0);
    assert_eq!(number(&states[&want[7]]), 18.7);
    assert_eq!(number(&states[&want[8]]), 100.5);
    assert_eq!(number(&states[&want[9]]), 1520.0);
    assert_eq!(number(&states[&want[10]]), 5298.548);

    {
        let log = world.log.lock().expect("log");
        // Three devices: the controller and the idle generator meter show nothing.
        let mut names: Vec<&str> = log.devices.iter().map(|d| d.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "Distribution board HQJP-MUKA-4",
                "Electric water heater SK376U",
                "Solar power HQJP-RA44-5"
            ]
        );
        let makers: Vec<Option<&str>> = log
            .devices
            .iter()
            .map(|d| d.manufacturer.as_deref())
            .collect();
        assert!(makers.contains(&Some("Mitsubishi Electric")));
        assert!(makers.contains(&Some("Panasonic")));
        assert_eq!(log.health.last(), Some(&Health::Running));
    }

    // A changed value is reported at the next reading.
    solar.set(home::SOLAR, 0xE0, &2210u16.to_be_bytes());
    world
        .until_state(&want[9], |state| state.is_some() && number(state) == 2210.0)
        .await;

    // Read-only on its own: no Set ever went out, and the fault status was never asked.
    for fake in [&heater, &board, &solar] {
        assert!(fake.sets().is_empty(), "{:?}", fake.sets());
        assert!(
            fake.gets().iter().all(|(_, codes)| !codes.contains(&0x88)),
            "{:?}",
            fake.gets()
        );
    }
    world.shutdown().await;
}

#[tokio::test]
async fn the_heating_mode_is_set_and_answered_with_the_new_mode() {
    let id = fake::identification(0x06, 0x11);
    let heater = fake::start(id.clone(), home::heater()).await;
    let world = world(&[&heater]).await;
    let entity = key(&id, home::HEATER, "water_heater");
    world.states(std::slice::from_ref(&entity)).await;

    let (answer, context) = world.ask(&entity, heating("manual_heating")).await;
    assert_eq!(answer.await.expect("answered"), Ok(()));
    let caused_by = world
        .until_state(&entity, |state| mode(state) == Some("manual_heating"))
        .await;
    assert_eq!(caused_by, Some(context));
    assert_eq!(
        heater.sets(),
        [(
            home::HEATER,
            vec![Property {
                epc: 0xB0,
                edt: vec![0x42]
            }]
        )],
        "only the heating mode, which is all it takes"
    );
    world.shutdown().await;
}

#[tokio::test]
async fn a_command_the_heater_doesnt_take_never_reaches_it() {
    let id = fake::identification(0x06, 0x12);
    let heater = fake::start(id.clone(), home::heater()).await;
    let world = world(&[&heater]).await;
    let entity = key(&id, home::HEATER, "water_heater");
    world.states(std::slice::from_ref(&entity)).await;

    // Its switch and its target aren't in its Set map.
    let (answer, _) = world.ask(&entity, Service::WaterHeaterTurnOff).await;
    assert!(answer.await.expect("answered").is_err());
    let (answer, _) = world.ask(&entity, heating("eco")).await;
    assert!(answer.await.expect("answered").is_err());
    let (answer, _) = world
        .ask(
            &key(&id, home::HEATER, "energy"),
            Service::WaterHeaterTurnOn,
        )
        .await;
    assert!(answer.await.expect("answered").is_err(), "not a heater");
    assert!(heater.sets().is_empty(), "{:?}", heater.sets());

    // One it refuses is a failure, and nothing changes.
    heater.state.lock().expect("state").refuse_sets = true;
    let (answer, _) = world.ask(&entity, heating("manual_no_heating")).await;
    let refused = answer.await.expect("answered").expect_err("refused");
    assert!(refused.message.contains("refused"), "{refused:?}");
    world.shutdown().await;
}

#[tokio::test]
async fn a_notification_is_a_reading() {
    let id = fake::identification(0x06, 0x13);
    let heater = fake::start(id.clone(), home::heater()).await;
    let world = world_with(vec![heater.address], Duration::from_secs(3600), true).await;
    let entity = key(&id, home::HEATER, "water_heater");
    world.states(std::slice::from_ref(&entity)).await;

    // Changed on the heater's own panel: it says so, and no reading is waited for.
    heater.announce(home::HEATER, 0xB0, &[0x43]).await;
    let caused_by = world
        .until_state(&entity, |state| mode(state) == Some("manual_no_heating"))
        .await;
    assert_eq!(caused_by, None);
    world.shutdown().await;
}

#[tokio::test]
async fn a_device_that_takes_few_properties_at_once_is_still_read() {
    let id = fake::identification(0x0B, 0x14);
    let board = fake::start(id.clone(), home::board()).await;
    board.state.lock().expect("state").most_at_once = Some(2);
    let world = world(&[&board]).await;
    let want = [
        key(&id, home::BOARD, "energy_from_grid"),
        key(&id, home::BOARD, "voltage_n_t"),
    ];
    let states = world.states(&want).await;
    assert_eq!(number(&states[&want[0]]), 13723.949);
    assert_eq!(number(&states[&want[1]]), 101.8);
    // Once it showed what it takes, every reading is asked two at a time: not more, which it
    // refuses, and not fewer, which would only make more requests.
    let gets = board.gets();
    // Five readings: one poll is 2 + 2 + 1.
    let late: Vec<usize> = gets[gets.len().saturating_sub(3)..]
        .iter()
        .map(|(_, codes)| codes.len())
        .collect();
    assert_eq!(late, [2, 2, 1], "{gets:?}");
    world.shutdown().await;
}

/// A device that answers only the first few of a request, marking the answer incomplete, has the
/// rest asked again, and from then on is asked that many at a time.
#[tokio::test]
async fn a_device_that_cuts_a_request_short_has_the_rest_asked_again() {
    let id = fake::identification(0x0B, 0x20);
    let board = fake::start(id.clone(), home::board()).await;
    board.state.lock().expect("state").cuts_to = Some(2);
    let world = world(&[&board]).await;
    let want = [
        key(&id, home::BOARD, "energy_from_grid"),
        key(&id, home::BOARD, "voltage_n_t"),
    ];
    let states = world.states(&want).await;
    assert_eq!(number(&states[&want[0]]), 13723.949);
    assert_eq!(number(&states[&want[1]]), 101.8);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let gets = board.gets();
    let late: Vec<usize> = gets[gets.len().saturating_sub(3)..]
        .iter()
        .map(|(_, codes)| codes.len())
        .collect();
    assert_eq!(late, [2, 2, 1], "{gets:?}");
    world.shutdown().await;
}

#[tokio::test]
async fn a_device_that_answers_everything_is_read_in_one_request() {
    let id = fake::identification(0x0B, 0x17);
    let board = fake::start(id.clone(), home::board()).await;
    let world = world(&[&board]).await;
    let grid = key(&id, home::BOARD, "energy_from_grid");
    world.states(std::slice::from_ref(&grid)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // A one-property setup request answered in full doesn't shrink what a poll asks.
    let gets = board.gets();
    let (_, last) = gets
        .iter()
        .rev()
        .find(|(eoj, _)| *eoj == home::BOARD)
        .expect("polled");
    assert!(last.len() > 2, "{gets:?}");
    world.shutdown().await;
}

#[tokio::test]
async fn a_board_whose_energy_unit_isnt_read_waits_for_it() {
    let id = fake::identification(0x0B, 0x18);
    let board = fake::start(id.clone(), home::board()).await;
    board.state.lock().expect("state").unanswered.insert(0xC2);
    let world = world(&[&board]).await;
    let grid = key(&id, home::BOARD, "energy_from_grid");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        world.log.lock().expect("log").devices.is_empty(),
        "no device before its unit is known"
    );
    for report in world.reports.drain() {
        assert_ne!(report.unique_id.as_str(), grid, "{report:?}");
    }
    // Once the unit answers, the total is read in it: never in 1 kWh.
    board.state.lock().expect("state").unanswered.clear();
    let states = world.states(std::slice::from_ref(&grid)).await;
    assert_eq!(number(&states[&grid]), 13723.949);
    world.shutdown().await;
}

#[tokio::test]
async fn a_silent_node_is_unavailable_until_it_answers_again() {
    let id = fake::identification(0x0B, 0x15);
    let solar = fake::start(id.clone(), home::solar()).await;
    let world = world(&[&solar]).await;
    let generating = key(&id, home::SOLAR, "generating");
    world.states(std::slice::from_ref(&generating)).await;
    let device = format!("{}-{}", fake::id_hex(&id), home::SOLAR);

    solar.silent(true);
    world
        .until("unavailable", |log| {
            log.availability
                .contains(&(device.clone(), Availability::Unavailable))
        })
        .await;
    world
        .until("degraded", |log| {
            matches!(log.health.last(), Some(Health::Degraded(_)))
        })
        .await;

    solar.silent(false);
    world
        .until("available again", |log| {
            log.availability
                .contains(&(device.clone(), Availability::Available))
        })
        .await;
    world
        .until_state(&generating, |state| state.is_some())
        .await;
    world
        .until("running", |log| log.health.last() == Some(&Health::Running))
        .await;
    world.shutdown().await;
}

#[tokio::test]
async fn a_known_host_that_never_answers_is_said() {
    // A loopback port nothing listens on.
    let nobody = UdpSocket::bind("127.0.0.1:0").await.expect("port");
    let address = nobody.local_addr().expect("address");
    drop(nobody);
    let world = world_with(vec![address], Duration::from_millis(200), true).await;
    world
        .until("degraded", |log| {
            matches!(log.health.last(), Some(Health::Degraded(text)) if text.contains("known host"))
        })
        .await;
    world.shutdown().await;
}

#[tokio::test]
async fn a_node_that_announces_itself_is_read_only_while_searching() {
    let id = fake::identification(0x0B, 0x16);
    let stranger = fake::start(id.clone(), home::solar()).await;

    // Search off, and not a known host: its announcement is passed over, and it is never asked.
    let closed = world_with(Vec::new(), Duration::from_millis(200), false).await;
    stranger.introduce(closed.address).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(stranger.gets().is_empty(), "{:?}", stranger.gets());
    closed.shutdown().await;

    // Searching, the same announcement is how it is found.
    let open = world_with(Vec::new(), Duration::from_millis(200), true).await;
    stranger.introduce(open.address).await;
    let generating = key(&id, home::SOLAR, "generating");
    open.states(std::slice::from_ref(&generating)).await;
    open.shutdown().await;
}

/// A node found once is asked directly after a restart, without the search reaching it.
#[tokio::test]
async fn a_node_found_before_is_asked_after_a_restart() {
    let id = fake::identification(0x0B, 0x1E);
    let solar = fake::start(id.clone(), home::solar()).await;
    let kept = Kept::default();
    let generating = key(&id, home::SOLAR, "generating");
    let first = world_kept(
        vec![solar.address],
        Duration::from_millis(200),
        true,
        Duration::from_millis(400),
        Arc::clone(&kept),
    )
    .await;
    first.states(std::slice::from_ref(&generating)).await;
    first.shutdown().await;

    // Restarted with a search that reaches nothing.
    let again = world_kept(
        Vec::new(),
        Duration::from_millis(200),
        true,
        Duration::from_millis(400),
        Arc::clone(&kept),
    )
    .await;
    again.states(std::slice::from_ref(&generating)).await;
    again.shutdown().await;
}

/// A node that moved to a new address is remembered there, and no longer at the old one.
#[tokio::test]
async fn a_node_that_moved_is_forgotten_at_its_old_address() {
    let id = fake::identification(0x0B, 0x21);
    let old = fake::start(id.clone(), home::solar()).await;
    let new = fake::start(id.clone(), home::solar()).await;
    new.state.lock().expect("state").silent = true;
    let kept = Kept::default();
    let world = world_kept(
        vec![old.address, new.address],
        Duration::from_millis(100),
        true,
        Duration::from_millis(300),
        Arc::clone(&kept),
    )
    .await;
    let generating = key(&id, home::SOLAR, "generating");
    world.states(std::slice::from_ref(&generating)).await;

    old.state.lock().expect("state").silent = true;
    new.state.lock().expect("state").silent = false;
    let found = |kept: &Kept| kept.lock().expect("kept").get("found").cloned();
    let want = serde_json::json!([new.address.to_string()]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while found(&kept).as_ref() != Some(&want) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "kept {:?}",
            found(&kept)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    world.shutdown().await;
}

/// A device that only announces a value changing, never answering the search, is still found.
#[tokio::test]
async fn a_node_announcing_a_value_is_found() {
    let id = fake::identification(0x06, 0x1D);
    let stranger = fake::start(id.clone(), home::solar()).await;
    let world = world_with(Vec::new(), Duration::from_millis(200), true).await;
    stranger
        .announce_to(world.address, home::SOLAR, 0x80, &[0x30])
        .await;
    let generating = key(&id, home::SOLAR, "generating");
    world.states(std::slice::from_ref(&generating)).await;
    world.shutdown().await;
}

/// A heater setting is its own entity: its command sets that property alone, and its state
/// carries the command. One the heater can't set is read-only and never sent.
#[tokio::test]
async fn a_heater_setting_is_set_on_its_own() {
    let id = fake::identification(0x06, 0x1F);
    let heater = fake::start(id.clone(), home::heater()).await;
    let world = world(&[&heater]).await;
    let supplied = key(&id, home::HEATER, "supplied_water_temperature_choice");
    let water = key(&id, home::HEATER, "water_temperature");
    world.states(&[supplied.clone(), water.clone()]).await;

    // On this model, supplied water is a list of temperatures.
    let set = Service::SelectSelectOption(irori_types::SelectOption {
        option: "45 °C".into(),
    });
    let (answer, context) = world.ask(&supplied, set).await;
    assert_eq!(answer.await.expect("answered"), Ok(()));
    assert_eq!(
        heater.sets(),
        [(
            home::HEATER,
            vec![Property {
                epc: 0xD1,
                edt: vec![45]
            }]
        )]
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let reports = world.reports.drain();
    assert!(
        reports
            .iter()
            .any(|report| report.unique_id.as_str() == supplied
                && report.caused_by.as_ref() == Some(&context)
                && report.state
                    == Some(State::Select(irori_types::SelectState {
                        option: "45 °C".into()
                    }))),
        "{reports:?}"
    );

    // A reading takes no commands.
    let (answer, _) = world.ask(&water, Service::SwitchTurnOn).await;
    assert!(answer.await.expect("answered").is_err());
    assert_eq!(heater.sets().len(), 1);
    world.shutdown().await;
}

#[tokio::test]
async fn a_mode_on_a_heater_with_a_switch_sends_the_mode_alone() {
    let id = fake::identification(0x06, 0x19);
    let objects: Vec<_> = home::heater()
        .into_iter()
        .map(|object| object.settable(&[0x80]))
        .collect();
    let heater = fake::start(id.clone(), objects).await;
    // Switched off by its owner.
    heater.set(home::HEATER, 0x80, &[0x31]);
    let world = world(&[&heater]).await;
    let entity = key(&id, home::HEATER, "water_heater");
    let water = key(&id, home::HEATER, "water_temperature");
    world.states(&[entity.clone(), water.clone()]).await;

    let (answer, context) = world.ask(&entity, heating("manual_no_heating")).await;
    assert_eq!(answer.await.expect("answered"), Ok(()));
    assert_eq!(
        heater.sets(),
        [(
            home::HEATER,
            vec![Property {
                epc: 0xB0,
                edt: vec![0x43]
            }]
        )],
        "the mode alone: it stays switched off"
    );
    // The heater entity carries the command; an unchanged reading isn't credited with it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let reports = world.reports.drain();
    assert!(
        reports
            .iter()
            .any(|report| report.unique_id.as_str() == entity
                && report.caused_by.as_ref() == Some(&context)),
        "{reports:?}"
    );
    assert!(
        reports
            .iter()
            .all(|report| report.unique_id.as_str() != water || report.caused_by.is_none()),
        "{reports:?}"
    );
    world.shutdown().await;
}

#[tokio::test]
async fn a_second_address_claiming_a_known_node_doesnt_take_it_over() {
    let id = fake::identification(0x06, 0x1A);
    let heater = fake::start(id.clone(), home::heater()).await;
    let impostor = fake::start(id.clone(), home::heater()).await;
    let world = world(&[&heater]).await;
    let entity = key(&id, home::HEATER, "water_heater");
    world.states(std::slice::from_ref(&entity)).await;

    // The impostor answers with the heater's identification number while the heater still does.
    impostor.introduce(world.address).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let (answer, _) = world.ask(&entity, heating("manual_heating")).await;
    assert_eq!(answer.await.expect("answered"), Ok(()));
    assert_eq!(heater.sets().len(), 1, "the command went to the heater");
    assert!(impostor.sets().is_empty(), "{:?}", impostor.sets());
    world.shutdown().await;
}

#[tokio::test]
async fn a_silent_node_is_asked_less_often() {
    let id = fake::identification(0x0B, 0x1B);
    let solar = fake::start(id.clone(), home::solar()).await;
    // Polled every 50 ms; once silent, asked only every `retry` (300 ms).
    let world = world_with(vec![solar.address], Duration::from_millis(50), true).await;
    let device = format!("{}-{}", fake::id_hex(&id), home::SOLAR);
    world
        .states(std::slice::from_ref(&key(&id, home::SOLAR, "generating")))
        .await;
    solar.silent(true);
    world
        .until("unavailable", |log| {
            log.availability
                .contains(&(device.clone(), Availability::Unavailable))
        })
        .await;
    let before = solar.gets().len();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let asked = solar.gets().len() - before;
    // At most one poll every 300 ms (about 3 in a second), each up to three Gets, and the
    // search: far fewer than the 20 polls of a 50 ms interval.
    assert!(asked <= 12, "asked {asked} times while silent");
    world.shutdown().await;
}

/// The Add device page's search: sent at once, however long until the next scheduled one.
#[tokio::test]
async fn the_search_action_searches_now() {
    let id = fake::identification(0x0B, 0x1C);
    let solar = fake::start(id.clone(), home::solar()).await;
    let world = world_every(
        vec![solar.address],
        Duration::from_secs(60),
        true,
        Duration::from_secs(600),
    )
    .await;
    world
        .states(std::slice::from_ref(&key(&id, home::SOLAR, "generating")))
        .await;
    let searches = || {
        solar
            .gets()
            .iter()
            .filter(|(eoj, epcs)| {
                *eoj == frame::NODE_PROFILE && *epcs == [frame::epc::SELF_NODE_INSTANCES]
            })
            .count()
    };
    let before = searches();
    let (action, reply) = irori_protocol::host::incoming_action("search".to_owned());
    world.actions.send(action).await.expect("sent");
    assert_eq!(reply.await.expect("answered"), Ok(()));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while searches() == before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no search after the action"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (other, reply) = irori_protocol::host::incoming_action("other".to_owned());
    world.actions.send(other).await.expect("sent");
    assert!(reply.await.expect("answered").is_err());
    world.shutdown().await;
}

#[test]
fn a_node_is_its_address_and_the_echonet_port() {
    let options = Options {
        poll: Duration::from_secs(30),
        timing: FAST,
        search_every: Duration::from_secs(300),
        search: Vec::new(),
        known: Vec::new(),
        anyone: true,
        exact_ports: false,
    };
    let node = options.node("192.168.1.40:50000".parse().expect("address"));
    assert_eq!(node, "192.168.1.40:3610".parse().expect("address"));
}
