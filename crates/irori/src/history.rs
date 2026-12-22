//! The last day of state changes, for the Devices page's per-entity table.
//!
//! The changes themselves live in `irori-recorder`, in the home's `irori.db`, so they are still
//! there after a restart. This module is the small front the server already had: it listens to
//! the core, asks the recorder for the last day when the page does, and for everything since a
//! timestamp when an engine does. An entity that leaves the home takes its history with it.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use irori_core::behind::{Lost, Spell, Spells};
use irori_core::{Core, Event};
use irori_types::units::Conversion;
use irori_types::{Capabilities, Entity, EntityId, EntityState, StateClass, Timestamp};
use jiff::ToSpan as _;
use tokio::runtime::RuntimeFlavor;
use tokio::sync::broadcast;

/// How far back the page looks. The database keeps longer; the page asks for a day.
const PAGE_WINDOW_HOURS: i64 = 24;

/// How many holes are kept for one entity, newest last.
const HOLES_PER_ENTITY: usize = 4;

/// How many entities' holes are kept. Past this, a hole in another entity's history is still
/// on the home page's notice, but not on its chart.
const HOLED_ENTITIES: usize = 10_000;

/// Where history has holes because Irori fell behind, since this start (issue #97). Written
/// only when a change is lost; read when a chart is drawn.
#[derive(Debug, Default)]
struct Holes {
    /// Changes the recorder couldn't save, by the entity they were of.
    by_entity: HashMap<EntityId, Spells>,
    /// Events this listener never got. Which entities they were of isn't known, so the hole is
    /// in every entity's history.
    everywhere: Spells,
    /// When `by_entity` was last cleared of holes too old to show. A full table is looked over
    /// at most once an hour, so a flood that fills it isn't made slower by every drop.
    pruned: Option<Timestamp>,
}

/// How often a full table of holes may be looked over for old ones.
const PRUNE_EVERY: jiff::SignedDuration = jiff::SignedDuration::from_hours(1);

/// The diary the page and the engines read.
#[derive(Clone, Debug)]
pub struct History {
    recorder: irori_recorder::Recorder,
    holes: Arc<Mutex<Holes>>,
    /// Events the listener that feeds the recorder never got, since this start.
    missed: Arc<AtomicU64>,
    /// Holds a throwaway directory open for tests that do not name a file. Dropped with the
    /// last clone, which is after the recorder thread has stopped.
    #[cfg(test)]
    _kept: Option<Arc<tempfile::TempDir>>,
}

impl History {
    /// Opens the diary in `path` (the home's `irori.db`) and keeps `retention` of it.
    pub fn open(path: &Path, retention: irori_recorder::Retention) -> anyhow::Result<Self> {
        // The history tables are made by the file's migrations, like every other table.
        drop(crate::db::connect(path)?);
        Ok(Self {
            recorder: irori_recorder::Recorder::open_keeping(path, retention)?,
            holes: Arc::default(),
            missed: Arc::default(),
            #[cfg(test)]
            _kept: None,
        })
    }

    /// A diary in a directory that lives as long as this value does. For tests.
    #[cfg(test)]
    pub(crate) fn temporary() -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory for history");
        let path = dir.path().join("irori.db");
        drop(crate::db::connect(&path).expect("a temporary database"));
        Self {
            recorder: irori_recorder::Recorder::open_keeping(
                &path,
                irori_recorder::Retention::default(),
            )
            .expect("a temporary recorder"),
            holes: Arc::default(),
            missed: Arc::default(),
            _kept: Some(Arc::new(dir)),
        }
    }

    /// Remembers a change that is kept as itself, not summarized. The recorder drops it if its
    /// queue is full, rather than making the event loop wait, and the entity's history then
    /// says it has a hole there. `false` is a change that was dropped.
    pub fn record(&self, entity_id: EntityId, state: EntityState) -> bool {
        self.record_with(entity_id, state, None)
    }

    /// [`Self::record`] for a sensor that measures or counts. `class` is what earns the
    /// five-minute and hourly summaries; without one, the change is kept as itself.
    pub fn record_with(
        &self,
        entity_id: EntityId,
        state: EntityState,
        class: Option<StateClass>,
    ) -> bool {
        debug_assert_eq!(entity_id, state.entity_id);
        let at = state.last_updated;
        let taken = self.recorder.append_with(state, class);
        if !taken {
            self.holed(entity_id, at);
        }
        taken
    }

    /// A change of `entity_id` at `at` that won't be in its history.
    pub(crate) fn holed(&self, entity_id: EntityId, at: Timestamp) {
        let mut holes = self.holes.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(spells) = holes.by_entity.get_mut(&entity_id) {
            spells.note(at, at, 1, HOLES_PER_ENTITY);
            return;
        }
        if holes.by_entity.len() >= HOLED_ENTITIES {
            // Make room by letting go of holes the page no longer shows, at most once an hour:
            // a table full of today's holes stays full, and looking again with every drop
            // would cost the most when Irori is already behind.
            let due = holes
                .pruned
                .is_none_or(|last| at.as_jiff().duration_since(last.as_jiff()) >= PRUNE_EVERY);
            if due {
                holes.pruned = Some(at);
                let since = day_ago();
                holes
                    .by_entity
                    .retain(|_, spells| spells.since(since).next().is_some());
            }
            if holes.by_entity.len() >= HOLED_ENTITIES {
                return;
            }
        }
        let mut spells = Spells::default();
        spells.note(at, at, 1, HOLES_PER_ENTITY);
        holes.by_entity.insert(entity_id, spells);
    }

    /// `count` events between `from` and `to` that never reached the recorder: a hole in every
    /// entity's history, since which of them changed isn't known.
    fn missed(&self, from: Timestamp, to: Timestamp, count: u64) {
        self.missed.fetch_add(count, Ordering::Relaxed);
        self.holes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .everywhere
            .note(from, to, count, irori_core::behind::KEPT);
    }

    /// Where the last day of `entity_id`'s history has holes because Irori fell behind, oldest
    /// first. Empty in a home that kept up.
    pub fn holes(&self, entity_id: &EntityId) -> Vec<Spell> {
        let since = day_ago();
        let holes = self.holes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut found: Vec<Spell> = holes
            .by_entity
            .get(entity_id)
            .into_iter()
            .flat_map(|spells| spells.since(since))
            .chain(holes.everywhere.since(since))
            .copied()
            .collect();
        found.sort_by_key(|spell| spell.from);
        // This entity's own and every entity's holes, close together, are one on its chart.
        let mut merged = Spells::default();
        for spell in found {
            merged.note(spell.from, spell.to, spell.count, usize::MAX);
        }
        merged.since(since).copied().collect()
    }

    /// How many of the home's events never reached the recorder since this start, because the
    /// listener that feeds it fell behind.
    pub fn missed_events(&self) -> u64 {
        self.missed.load(Ordering::Relaxed)
    }

    /// Converts what's stored for an entity whose device speaks another unit than the model
    /// keeps, the first time it's asked and never again ([`irori_recorder::Recorder::convert_once`]).
    pub fn convert_once(&self, entity_id: &EntityId, conversion: Conversion, before: Timestamp) {
        self.recorder.convert_once(
            entity_id,
            conversion.native_unit(),
            conversion.linear(),
            before,
        );
    }

    /// Marks a sensor for summaries before its next change, so history already on disk can be
    /// rolled up. The first class is the one that sticks.
    pub fn notice(&self, entity_id: &EntityId, class: StateClass) {
        self.recorder.notice(entity_id, class);
    }

    /// Changes how long history is kept, on the running recorder. The wait is the same as a
    /// read: a compile of the window about to be deleted must not hold a runtime worker.
    pub fn configure(&self, retention: irori_recorder::Retention) -> bool {
        let recorder = self.recorder.clone();
        off_the_runtime(move || recorder.configure(retention))
    }

    /// Hourly summaries from `since`, oldest first. Empty for an entity that is not summarized,
    /// and for a range that has no finished hour yet.
    pub fn summaries(
        &self,
        entity_id: &EntityId,
        since: Timestamp,
    ) -> Vec<irori_recorder::SummaryPoint> {
        let recorder = self.recorder.clone();
        let entity_id = entity_id.clone();
        off_the_runtime(move || recorder.summaries(&entity_id, since))
    }

    /// Keeps hourly summaries a bridge kept from before Irori as this entity's own, before the
    /// bridge goes.
    pub fn keep_hours(&self, entity_id: &EntityId, hours: Vec<irori_recorder::SummaryPoint>) {
        self.recorder.keep_hours(entity_id, hours);
    }

    /// Keeps what a device that stepped aside recorded, while another stood for it, as the
    /// other's: for when the first leaves for good (its extension is uninstalled). Each of its
    /// entities that had one standing for it gives that one its history from the handover's
    /// span (`docs/specs/config.md` §3.11).
    pub fn keep_handed_over(&self, handover: &irori_types::Handover) {
        for (from, to) in &handover.entities {
            self.recorder
                .hand_over(from, to, handover.since, handover.at);
        }
    }

    /// Drops everything recorded for an entity: it has left the home, and a device removed from
    /// the home takes its history with it (`docs/specs/config.md` §3.2). Were it added again, its
    /// table starts from then.
    pub fn forget(&self, entity_id: &EntityId) {
        self.recorder.forget(entity_id);
        self.holes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_entity
            .remove(entity_id);
    }

    /// Changes from the last day, oldest first. Empty when the entity has not changed in that
    /// day, including when the database has older rows the page does not ask for.
    /// `truncated` says the oldest of the day were left out, past [`irori_recorder::MAX_RETURNED`].
    pub fn last_day(&self, entity_id: &EntityId) -> irori_recorder::Changes {
        let recorder = self.recorder.clone();
        let entity_id = entity_id.clone();
        off_the_runtime(move || recorder.changes_since(&entity_id, day_ago()))
    }

    /// How many state changes were dropped since this start because the recorder was behind.
    pub fn dropped(&self) -> u64 {
        self.recorder.dropped()
    }

    /// Whether the database can be read and the last write succeeded.
    pub fn check(&self) -> bool {
        let recorder = self.recorder.clone();
        off_the_runtime(move || recorder.check())
    }
}

impl irori_core::HistorySource for History {
    fn changes(&self, entity_id: &EntityId, since: Timestamp) -> Vec<EntityState> {
        let recorder = self.recorder.clone();
        let entity_id = entity_id.clone();
        off_the_runtime(move || recorder.since(&entity_id, since))
    }

    fn began(&self, entity_id: &EntityId, hourly: bool) -> Option<Timestamp> {
        let recorder = self.recorder.clone();
        let entity_id = entity_id.clone();
        off_the_runtime(move || recorder.began(&entity_id, hourly))
    }

    fn forget(&self, entity_id: &EntityId) {
        self.recorder.forget(entity_id);
    }

    /// A button's press row isn't a state it was in: a button has none to come back to.
    fn last(&self, entity_id: &EntityId) -> Option<EntityState> {
        let recorder = self.recorder.clone();
        let entity_id = entity_id.clone();
        off_the_runtime(move || recorder.last(&entity_id))
            .filter(|state| !state.attributes.keys().any(|key| key.as_str() == PRESSED))
    }

    fn record_hours(
        &self,
        entity_id: &EntityId,
        class: StateClass,
        hours: Vec<irori_protocol::PastHour>,
    ) {
        let points = hours
            .into_iter()
            .map(|hour| irori_recorder::SummaryPoint {
                start: hour.start,
                value: hour.value,
                min: hour.min,
                max: hour.max,
            })
            .collect();
        self.recorder.record_hours(entity_id, class, points);
    }
}

/// A history read waits on the writer thread. On the multi-thread runtime that wait must not
/// keep a worker, or a backed-up diary stalls the task that feeds it. A current-thread runtime
/// (the tests) has nowhere else to run the wait, and the writer does not need that runtime.
fn off_the_runtime<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// The statistic class of a sensor that measures or counts. Anything else is kept as raw
/// changes only.
fn class_of(entity: &Entity) -> Option<StateClass> {
    match &entity.capabilities {
        Capabilities::Sensor(sensor) => match sensor.state_class {
            Some(
                class @ (StateClass::Measurement | StateClass::Total | StateClass::TotalIncreasing),
            ) => Some(class),
            _ => None,
        },
        _ => None,
    }
}

/// How a state's value was converted from what its device says, when its protocol says it was:
/// a temperature kept in °C from a sensor or a setting that speaks °F.
fn conversion_of(core: &Core, state: &EntityState) -> Option<Conversion> {
    let unit = state
        .attributes
        .iter()
        .find(|(key, _)| key.as_str() == Conversion::NATIVE_UNIT)
        .and_then(|(_, unit)| unit.as_str())?;
    let class = match core.entity(&state.entity_id)?.capabilities {
        Capabilities::Sensor(sensor) => sensor.device_class,
        Capabilities::Number(number) => number.device_class,
        _ => None,
    };
    Conversion::of(class, Some(unit))
}

fn class_in(core: &Core, entity_id: &EntityId) -> Option<StateClass> {
    core.entity(entity_id).as_ref().and_then(class_of)
}

pub(crate) fn day_ago() -> Timestamp {
    Timestamp::from_jiff(
        jiff::Timestamp::now()
            .checked_sub(PAGE_WINDOW_HOURS.hours())
            .expect("a day ago is a representable timestamp"),
    )
}

/// The attribute a button's history row has: it was pressed. Nothing else a button's history
/// holds has it, and a button has no state of its own to be mistaken for.
pub const PRESSED: &str = "pressed";

/// A press, as a row of the button's history.
fn pressed(entity_id: EntityId, context: irori_types::Context) -> EntityState {
    let now = Timestamp::from_jiff(jiff::Timestamp::now());
    let mut attributes = irori_types::Attributes::new();
    if let Ok(key) = irori_types::AttributeKey::try_from(PRESSED) {
        attributes.insert(key, serde_json::Value::Bool(true));
    }
    EntityState {
        entity_id,
        availability: irori_types::Availability::Available,
        state: None,
        attributes,
        last_changed: now,
        last_updated: now,
        last_reported: now,
        context,
    }
}

/// Feeds [`History`] from the core's events, for the life of the server. The channel closing is
/// the runtime shutting down. A listener that falls behind skips ahead to now: a missed change
/// is a gap, which is better than grinding through the backlog. Either way a change that
/// won't be in history is told to the core, for the home page, and kept as a hole in the
/// history it's missing from (issue #97). Falling behind never deletes
/// anything: at startup the home is still filling in, so "not in the home right now" is not
/// "removed". A removal does not depend on this task: the core tells history directly as the
/// entity leaves (`HistorySource::forget`). The `EntityRemoved` here is a second pass, which
/// also clears a change for that entity that was still on the bus when it was removed.
pub async fn record(core: Core, history: History, mut events: broadcast::Receiver<Event>) {
    // Entities whose stored readings have been asked to be converted since Irori started. The
    // recorder remembers for good; this only saves asking it with every reading.
    let mut converted: HashSet<EntityId> = HashSet::new();
    // When the last change that arrived happened: where a hole from falling behind starts.
    let mut last_seen: Option<Timestamp> = None;
    loop {
        match events.recv().await {
            Ok(Event::StateChanged {
                entity_id,
                new_state,
                ..
            }) => {
                let at = new_state.last_updated;
                last_seen = Some(at);
                // Readings kept before Irori converted this sensor are in its device's unit.
                // They're converted before the first reading in the model's unit joins them.
                if !converted.contains(&entity_id)
                    && let Some(conversion) = conversion_of(&core, &new_state)
                {
                    history.convert_once(&entity_id, conversion, new_state.last_updated);
                    converted.insert(entity_id.clone());
                }
                let taken = match class_in(&core, &entity_id) {
                    Some(class) => history.record_with(entity_id, *new_state, Some(class)),
                    None => history.record(entity_id, *new_state),
                };
                if !taken {
                    core.fell_behind(Lost::History, 1, at, at);
                }
            }
            Ok(Event::EntityAdded { entity } | Event::EntityUpdated { entity }) => {
                if let Some(class) = class_of(&entity) {
                    history.notice(&entity.id, class);
                }
            }
            // Not one whose history is kept (a handed-over device's, or one its protocol took
            // away on its own), nor one that is back in the home already (a broker clearing a
            // config and publishing it again).
            Ok(Event::EntityRemoved { entity_id })
                if !core.keeps_history(&entity_id) && core.entity(&entity_id).is_none() =>
            {
                history.forget(&entity_id);
            }
            Ok(Event::EntityRemoved { .. }) => {}
            // A button has no state to keep, so each press is kept as a row of its own: when,
            // and who asked (its context). Pages draw its day from these.
            Ok(Event::ServiceCalled {
                entity_id,
                service:
                    irori_types::ServiceName::ButtonPress | irori_types::ServiceName::SceneTurnOn,
                context,
            }) => {
                let pressed = pressed(entity_id.clone(), context);
                let at = pressed.last_updated;
                if !history.record(entity_id, pressed) {
                    core.fell_behind(Lost::History, 1, at, at);
                }
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "history fell behind; {missed} events missed");
                let now = core.now();
                let from = last_seen.unwrap_or(now);
                history.missed(from, now, missed);
                core.fell_behind(Lost::History, missed, from, now);
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use irori_core::HistorySource as _;
    use irori_types::{Availability, Context, Origin, State, SwitchState};

    use super::*;

    fn at(text: &str) -> Timestamp {
        text.parse().expect("a valid timestamp")
    }

    fn now() -> Timestamp {
        Timestamp::from_jiff(jiff::Timestamp::now())
    }

    /// The core tells Irori's own history was cut by its length: the recorder's cut and the
    /// most a joined answer holds must be the same number.
    #[test]
    fn the_recorder_cuts_where_borrowed_history_does() {
        assert_eq!(
            irori_recorder::MAX_RETURNED,
            irori_protocol::history::MAX_PAST_CHANGES
        );
    }

    fn later(base: Timestamp, millis: i64) -> Timestamp {
        Timestamp::from_jiff(
            base.as_jiff()
                .checked_add(millis.milliseconds())
                .expect("the test timestamp stays in range"),
        )
    }

    fn state(name: &str, on: bool, at: Timestamp) -> EntityState {
        EntityState {
            entity_id: name.parse().expect("a valid entity id"),
            availability: Availability::Available,
            state: Some(State::Switch(SwitchState { on })),
            attributes: Default::default(),
            last_changed: at,
            last_updated: at,
            last_reported: at,
            context: Context {
                id: "01K5B2Q9A1B2C3D4E5F6G7H8J9"
                    .parse()
                    .expect("a valid context id"),
                parent_id: None,
                origin: Origin::System,
            },
        }
    }

    fn plug() -> EntityId {
        "switch.plug".parse().expect("a valid entity id")
    }

    #[test]
    fn changes_come_back_oldest_first() {
        let history = History::temporary();
        let first = now();
        history.record(plug(), state("switch.plug", true, first));
        history.record(plug(), state("switch.plug", false, later(first, 1)));
        let seen = history.last_day(&plug()).states;
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].state, Some(State::Switch(SwitchState { on: true })));
        assert_eq!(
            seen[1].state,
            Some(State::Switch(SwitchState { on: false }))
        );
    }

    #[test]
    fn an_entitys_history_is_its_own() {
        let history = History::temporary();
        let when = now();
        history.record(plug(), state("switch.plug", true, when));
        history.record(
            "switch.other".parse().expect("a valid entity id"),
            state("switch.other", false, later(when, 1)),
        );
        assert_eq!(history.last_day(&plug()).states.len(), 1);
    }

    #[test]
    fn unknown_entities_have_no_history() {
        let history = History::temporary();
        history.record(plug(), state("switch.plug", true, now()));
        assert!(
            history
                .last_day(&"switch.somewhere_else".parse().expect("a valid entity id"))
                .states
                .is_empty()
        );
    }

    #[test]
    fn the_page_asks_for_a_day_and_an_engine_can_ask_for_longer() {
        let history = History::temporary();
        let three_days_ago = Timestamp::from_jiff(
            jiff::Timestamp::now()
                .checked_sub((3 * PAGE_WINDOW_HOURS).hours())
                .expect("three days ago is in range"),
        );
        history.record(plug(), state("switch.plug", true, three_days_ago));
        history.record(plug(), state("switch.plug", false, now()));
        assert_eq!(
            history.last_day(&plug()).states.len(),
            1,
            "the page is the last day"
        );
        assert_eq!(
            history.changes(&plug(), at("2020-01-01T00:00:00Z")).len(),
            2,
            "an engine's since reaches the older row the page does not show"
        );
    }

    #[test]
    fn a_change_is_still_there_after_the_file_is_reopened() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("irori.db");
        let when = now();
        {
            let history = History::open(&path, irori_recorder::Retention::default())
                .expect("the diary opens");
            history.record(plug(), state("switch.plug", true, when));
            assert_eq!(history.last_day(&plug()).states.len(), 1);
        }
        let history =
            History::open(&path, irori_recorder::Retention::default()).expect("the diary reopens");
        let seen = history.last_day(&plug()).states;
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].last_updated, when);
        assert!(history.check());
    }

    /// At startup the home is still empty while a burst of events can overflow the bus. Falling
    /// behind then must not read "not in the home" as "removed" and delete everything.
    #[tokio::test]
    async fn falling_behind_keeps_the_history_already_recorded() {
        let history = History::temporary();
        let earlier = now();
        history.record(plug(), state("switch.plug", true, earlier));
        let core = Core::new(Arc::new(irori_core::SystemClock));
        assert!(core.entities().is_empty(), "the home has not filled in yet");
        let (sender, events) = broadcast::channel(2);
        for index in 0..5 {
            let new_state = state("switch.other", index % 2 == 0, later(earlier, index + 1));
            sender
                .send(Event::StateChanged {
                    entity_id: new_state.entity_id.clone(),
                    old_state: None,
                    new_state: Box::new(new_state),
                })
                .expect("the receiver is still open");
        }
        drop(sender);
        // The first receive is the lag; the close then ends the task.
        record(core, history.clone(), events).await;
        let kept = history.changes(&plug(), at("1970-01-01T00:00:00Z"));
        assert_eq!(kept.len(), 1, "the row from before the lag is still there");
        assert_eq!(kept[0].last_updated, earlier);
        // The channel kept its last two events; the task carried on and recorded them.
        let other: EntityId = "switch.other".parse().expect("a valid entity id");
        let after = history.changes(&other, at("1970-01-01T00:00:00Z"));
        assert_eq!(after.len(), 2, "the changes after the lag are recorded");
        assert_eq!(after[0].last_updated, later(earlier, 4));
    }

    /// A flood of the home's events, more than the bus keeps, reaches the listener that feeds
    /// history after it fell behind: what it never got is a hole in every entity's history,
    /// counted, and told to the core for the home page (issue #97).
    #[tokio::test]
    async fn a_flood_that_outruns_history_leaves_a_hole_a_person_can_see() {
        let history = History::temporary();
        let core = Core::new(Arc::new(irori_core::SystemClock));
        let (sender, events) = broadcast::channel(1024);
        let start = now();
        for index in 0..3000 {
            let new_state = state("switch.other", index % 2 == 0, later(start, index));
            sender
                .send(Event::StateChanged {
                    entity_id: new_state.entity_id.clone(),
                    old_state: None,
                    new_state: Box::new(new_state),
                })
                .expect("the receiver is still open");
        }
        drop(sender);
        record(core.clone(), history.clone(), events).await;

        assert_eq!(history.missed_events(), 1976, "3,000 sent, 1,024 kept");
        // Every entity's chart shows it: which ones changed in the lost events isn't known.
        let holes = history.holes(&plug());
        assert_eq!(holes.len(), 1, "{holes:?}");
        assert_eq!(holes[0].count, 1976);
        let told = core.fell_behind_since(at("1970-01-01T00:00:00Z"));
        assert!(
            told.iter()
                .any(|episode| episode.lost == Lost::History && episode.spell.count >= 1976),
            "{told:?}"
        );
    }

    /// A change the recorder couldn't take is a hole in that entity's history only, and a
    /// burst of them is one hole.
    #[test]
    fn a_dropped_change_is_a_hole_in_its_own_history() {
        let history = History::temporary();
        let when = now();
        history.holed(plug(), when);
        history.holed(plug(), later(when, 2_000));
        let holes = history.holes(&plug());
        assert_eq!(holes.len(), 1, "{holes:?}");
        assert_eq!(
            (holes[0].from, holes[0].to, holes[0].count),
            (when, later(when, 2_000), 2)
        );
        let other: EntityId = "switch.other".parse().expect("a valid entity id");
        assert!(history.holes(&other).is_empty());
        // A hole in everyone's history at the same moment is the same hole on this chart.
        history.missed(later(when, 3_000), later(when, 3_000), 5);
        let holes = history.holes(&plug());
        assert_eq!(holes.len(), 1, "{holes:?}");
        assert_eq!(holes[0].count, 7);
        assert_eq!(history.holes(&other).len(), 1);
        // An entity that leaves the home takes its own holes with it; everyone's stays.
        history.forget(&plug());
        assert_eq!(
            history.holes(&plug()).iter().map(|h| h.count).sum::<u64>(),
            5
        );
    }

    /// A table full of holes too old to show makes room for a new one; a table full of today's
    /// keeps them and lets the new one go to the notice alone.
    #[test]
    fn a_full_table_of_holes_lets_old_ones_go() {
        let history = History::temporary();
        let two_days_ago = Timestamp::from_jiff(
            jiff::Timestamp::now()
                .checked_sub(48.hours())
                .expect("a representable time"),
        );
        for n in 0..HOLED_ENTITIES {
            let id: EntityId = format!("sensor.old_{n}")
                .parse()
                .expect("a valid entity id");
            history.holed(id, two_days_ago);
        }
        history.holed(plug(), now());
        assert_eq!(history.holes(&plug()).len(), 1, "the old ones made room");

        let today = History::temporary();
        for n in 0..HOLED_ENTITIES {
            let id: EntityId = format!("sensor.new_{n}")
                .parse()
                .expect("a valid entity id");
            today.holed(id, now());
        }
        today.holed(plug(), now());
        assert!(today.holes(&plug()).is_empty(), "nothing old to let go");
    }

    /// A home that kept up has no holes, and nothing is told.
    #[tokio::test]
    async fn a_home_that_keeps_up_has_no_holes() {
        let history = History::temporary();
        let core = Core::new(Arc::new(irori_core::SystemClock));
        let (sender, events) = broadcast::channel(1024);
        let new_state = state("switch.plug", true, now());
        sender
            .send(Event::StateChanged {
                entity_id: plug(),
                old_state: None,
                new_state: Box::new(new_state),
            })
            .expect("the receiver is still open");
        drop(sender);
        record(core.clone(), history.clone(), events).await;
        assert!(history.holes(&plug()).is_empty());
        assert_eq!(history.missed_events(), 0);
        assert!(
            core.fell_behind_since(at("1970-01-01T00:00:00Z"))
                .is_empty()
        );
    }
}
