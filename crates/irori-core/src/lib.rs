//! The core: registry, live state, events, service calls, and the extension host. Contains no
//! protocol code; devices arrive through protocols (`docs/specs/protocols.md`).

pub mod behind;
mod clock;
mod context_id;
mod engine;
mod events;
mod home;
mod home_access;
mod host;
mod installs;
mod live;
mod past;
mod people;
mod reach;
mod services;
mod talk;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use irori_protocol::host::{Op, incoming_call};
use irori_protocol::{IncomingAction, IncomingCall, Rejected, ServiceErrorCode};
use irori_types::{
    ApiScope, Area, AreaId, Context, ContextId, Description, Device, DeviceId, Entity, EntityId,
    EntityKind, EntityState, ExtensionId, ExtensionSettings, IotClass, Name, Origin, PackagePath,
    ProtocolId, Service, ServiceCall, Settings, SettingsKey, StateReport, Timestamp, UniqueId,
    Version, Waiting,
};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc, watch};

pub use clock::{Clock, SystemClock};
pub use events::Event;
pub use host::{
    ExtensionHost, InboundLink, NotRemoved, PackageClaim, PackageWork, Timing, Underway,
};
pub use people::{NOTE_ACTIONS, Notes, Person};
pub use reach::{Reach, Rooms, Seen};
pub use services::{CallError, Command};

pub use home::{SYSTEM_PROTOCOL, device_id_for, new_area_id, new_floor_id};

pub use home::HeldDevice;
pub use installs::QueuedInstall;
pub use live::{LIVE_GRACE, LIVE_START_TIMEOUT};
pub use talk::{TALK_START_TIMEOUT, TalkError, Talking};

use home::{Home, Stamp};

/// How long a service call may take before the caller gets [`CallError::Timeout`].
pub const SERVICE_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// How often an install that was sent is looked in on ([`installs`]).
const INSTALL_CHECKED_EVERY: Duration = Duration::from_secs(15);

/// How long what the home keeps of itself waits before it's written, so a burst of changes
/// (an extension describing every device as it starts) is one write, not one per change.
const KEEP_AFTER: Duration = Duration::from_secs(2);

/// Where the skipped versions of updates are kept, among the system extension's stored values.
const SKIPPED_UPDATES: &str = "skipped_updates";

/// Irori's own extension, which owns what the core stores for itself.
fn system_extension() -> Result<ExtensionId, Rejected> {
    SYSTEM_PROTOCOL
        .parse()
        .map_err(|_| Rejected("the system extension has no id".into()))
}

/// How long an unpair may take. Longer than a service call: the protocol waits for the device
/// itself to answer, and a network gives a device several seconds to do it.
pub const UNPAIR_TIMEOUT: Duration = Duration::from_secs(25);

/// How long a page waits for a camera's picture. Longer than a live view can bear.
pub const PICTURE_TIMEOUT: Duration = Duration::from_secs(5);

pub use past::{
    Borrowed, BorrowedChanges, BorrowedHours, Joined, PAST_CHANGES_DAYS, PAST_ENTITIES_PER_ASK,
    PAST_HOURS_DAYS, PAST_TIMEOUT,
};
/// How long an extension asking another waits for the answer: the one asked may have to read
/// it from the system it bridges (`docs/specs/protocols.md` §5.5).
pub const ASK_TIMEOUT: Duration = Duration::from_secs(20);

/// How long an extension that tidies up before it's removed may take (`docs/specs/protocols.md`
/// §5.6): it may have to reach the system it bridges, once per thing it undoes.
pub const TIDY_UP_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an extension's page waits for its engine to answer. Longer than a service call: a
/// backtest replays a day of history (`docs/specs/automations.md` §B3).
pub const APP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Where the recent history of entity states comes from, for engines that ask for it
/// (`history:read`). The binary keeps it; the core passes it on, and tells it when an entity
/// leaves the home.
pub trait HistorySource: Send + Sync + fmt::Debug {
    /// This entity's states since `since`, oldest first.
    fn changes(&self, entity_id: &EntityId, since: Timestamp) -> Vec<EntityState>;

    /// When this source's own record of an entity begins: its first kept change, or with
    /// `hourly` its first hourly summary. `None` when it keeps nothing for it yet. History
    /// borrowed from a bridged system only ever comes from before this
    /// (`docs/specs/protocols.md` §5.7). Only asked about an entity whose protocol can lend
    /// history, so a home without one never asks.
    fn began(&self, entity_id: &EntityId, hourly: bool) -> Option<Timestamp>;

    /// Deletes what is kept for an entity that has left the home. The core calls it as the
    /// entity is removed, before the removal goes out as an event, so the deletion does not
    /// depend on a listener keeping up with the event bus. Called from wherever the home
    /// changes, so it must not block.
    fn forget(&self, entity_id: &EntityId);

    /// The newest state kept for this entity, however old: what it last was before a restart.
    /// `None` when nothing is kept.
    fn last(&self, entity_id: &EntityId) -> Option<EntityState> {
        let _ = entity_id;
        None
    }

    /// Stores authoritative hourly summaries pushed by a protocol, each at the hour it belongs
    /// to rather than when it arrived.
    fn record_hours(
        &self,
        entity_id: &EntityId,
        class: irori_types::StateClass,
        hours: Vec<irori_protocol::PastHour>,
    ) {
        let _ = (entity_id, class, hours);
    }
}

/// A question from an extension's page to its engine, on its way to the engine's process.
#[derive(Debug)]
pub struct AppCall {
    pub method: String,
    pub params: serde_json::Value,
    /// Who asked. Only sent on to an engine that limits what a regular user can do.
    pub caller: Option<irori_protocol::engine::Caller>,
    pub reply: tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>,
}

/// Why a page's question didn't get an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRequestError {
    /// No such extension, it has no engine, or it isn't running.
    NotRunning(ExtensionId),
    /// The engine answered with an error.
    Failed(String),
    /// Didn't answer within [`APP_REQUEST_TIMEOUT`].
    Timeout,
}

impl fmt::Display for AppRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning(extension) => write!(f, "`{extension}` is not running"),
            Self::Failed(why) => f.write_str(why),
            Self::Timeout => f.write_str("the extension did not answer within 30 seconds"),
        }
    }
}

impl std::error::Error for AppRequestError {}

/// Events waiting for a slow listener before it starts missing them.
const EVENT_BUFFER: usize = 1024;

/// What the UI and CLI show for an extension (`docs/specs/extensions.md` §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ExtensionStatus {
    Disabled,
    Starting,
    Running,
    Degraded {
        reason: String,
    },
    Failed {
        reason: String,
        /// When the core will try again; absent when it won't (e.g. incompatible version).
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_at: Option<Timestamp>,
    },
    /// Not started, and not a failure: a setting it can't run without hasn't been given yet.
    /// Retrying wouldn't help — only a person can fix this — so the core doesn't, and says
    /// which settings are missing rather than letting the extension crash on its own
    /// deserialization and reporting that as an exit status.
    NeedsSetup {
        /// The `config_schema`-required settings that aren't set, by their own field names.
        missing: Vec<String>,
    },
    /// Installed, and waiting for its own program to dial in (`docs/specs/api.md` §6).
    /// Not a failure: nothing is wrong until that program connects.
    Waiting {
        reason: String,
    },
}

/// What an extension is, from its manifest. Shown wherever a person picks one: its own name
/// rather than its id, and what it says it's for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionInfo {
    pub name: Name,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<Description>,
    pub version: Version,
    /// Which kinds of entity its protocol can provide, from the manifest. Empty for an
    /// extension that contributes no protocol.
    pub entity_kinds: Vec<EntityKind>,
    /// Where its devices live and what they need: `local_push`, `cloud_polling`, and so on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iot_class: Option<IotClass>,
    /// Its icon, an SVG document. Sent as `has_icon`, not inline: the page loads it as an image
    /// from its own address, where it can't run script (`docs/specs/extensions.md`).
    #[serde(rename = "has_icon", serialize_with = "is_present")]
    pub icon: Option<String>,
    /// Its settings' JSON Schema, for a generic settings form. `None` for an extension with
    /// nothing to configure. A built-in extension's is generated from its Rust config type; an
    /// external one's comes from its manifest's `config_schema` (`docs/specs/extensions.md` §5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<serde_json::Value>,
    /// Actions it declares in its manifest (static — whether each is *currently* usable is
    /// `ExtensionOverview::available_actions`). Empty for an extension with none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<irori_types::ProtocolAction>,
    /// Whether removing one of its devices unpairs it from the protocol's own network (the
    /// manifest's `unpairs`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unpairs: bool,
    /// What to check when a device isn't found (the manifest's `missing_hint`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_hint: Option<String>,
    /// Whether it can read the history the system it bridges kept before Irori did (the
    /// manifest's `history`). Not sent: the history pages say where a stretch came from.
    #[serde(skip)]
    pub history: bool,
    /// Its page in the sidebar, if it has one (`docs/specs/automations.md` §B3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<AppInfo>,
    /// Whether it's an automation engine.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub engine: bool,
    /// The extensions its protocol answers questions from (the manifest's `answers`). Not
    /// served: it's the core's to check.
    #[serde(skip)]
    pub answers: Vec<ExtensionId>,
    /// Whether it's asked to tidy up before it's removed (the manifest's `tidies_up`). Not
    /// served: it's the core's to act on.
    #[serde(skip)]
    pub tidies_up: bool,
}

/// An extension's page, as the shell lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppInfo {
    /// The sidebar entry's text.
    pub label: Name,
    /// The page, relative to the package.
    pub entry: PackagePath,
    /// The API scopes it declared: what the shell's bridge may hand its page.
    pub api: Vec<ApiScope>,
    /// The entity format its page reads, as its manifest says (`irori_types::format`).
    pub entity_format: u32,
    /// Whether its manifest asks for regular users to open it (`docs/specs/access.md` §4.1).
    /// The home honours that only for the extensions it trusts with it: [`Core::limits_people`].
    pub users: bool,
}

fn is_present<S: serde::Serializer>(
    icon: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(icon.is_some())
}

/// An extension as the Extensions page shows it: what it is, its status, and how many of its
/// state reports were lost since Irori started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionOverview {
    /// Absent only for an extension the core heard about before its manifest was read, which
    /// shouldn't happen for built-ins.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub info: Option<ExtensionInfo>,
    #[serde(flatten)]
    pub status: ExtensionStatus,
    /// Reports the core refused, e.g. a value that doesn't fit the entity. Each is logged.
    pub rejected_reports: u64,
    /// Reports dropped because too many entities were waiting for the core.
    pub dropped_reports: u64,
    /// What it has found but can't use until a person helps (`docs/specs/protocols.md`
    /// §6.6). Empty while it isn't running: a list from a stopped protocol is out of date.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Waiting>,
    /// What it found that Irori has no entity kind for yet (`docs/specs/protocols.md` §6.7),
    /// across its devices. Cleared when it stops, like `waiting`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unmodeled: Vec<irori_types::Unmodeled>,
    /// The floors and rooms it proposes (`docs/specs/protocols.md` §6.9). Kept as it was said;
    /// [`Core::extensions`] answers with only those the home doesn't have yet, and leaves it out
    /// when that's nothing. Cleared when it stops, like `waiting`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_layout: Option<irori_types::SuggestedLayout>,
    /// Which of its manifest-declared actions are usable right now, as the protocol itself
    /// says (`set_available_actions`). Empty by default, and cleared when it stops — same
    /// reasoning as `waiting`: a list from a stopped protocol is out of date.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub available_actions: Vec<String>,
    /// Its timed actions that are open right now (`set_action_open`), each with how long is
    /// left as of when this was read. Worked out on reading, never stored: what's stored is
    /// when each closes.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub open_actions: BTreeMap<String, OpenAction>,
    /// How many times it has been started since Irori started: the first start, and every
    /// restart after a failure or a change to its settings. Something that changed its settings
    /// and waits for it to be back watches this go up.
    pub starts: u64,
}

/// A timed action that's open: Zigbee's network accepting new devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OpenAction {
    /// How long until it closes on its own, counted from when this was answered. A length
    /// rather than a time of day, so a browser whose clock is off still counts down right.
    pub closes_in_ms: u64,
}

/// A stored value's key: 1–128 characters, no control characters.
fn check_key(key: &str) -> Result<(), Rejected> {
    let length = key.chars().count();
    if !(1..=128).contains(&length) || key.chars().any(char::is_control) {
        return Err(Rejected(format!(
            "`{key}` is not a storage key: 1–128 characters, none of them control characters"
        )));
    }
    Ok(())
}

/// Whether a log line is an extension's ordinary chatter rather than something it was trying to
/// tell anyone. Matched loosely on purpose: extensions log in whatever format they please, and
/// the cost of being wrong is one line of a reason, not a wrong decision.
fn is_routine(line: &str) -> bool {
    ["INFO", "DEBUG", "TRACE"]
        .iter()
        .any(|level| line.contains(level))
}

/// A line without its terminal colour codes. An extension logging in colour — anything built on
/// `tracing` writing to a pipe it believes is a terminal — otherwise puts raw escape sequences
/// into a reason the page shows as text.
pub(crate) fn without_colour(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // `ESC [ … <final>`: parameters and separators, ended by any letter or `@`-range byte.
        if chars.next() != Some('[') {
            continue;
        }
        for c in chars.by_ref() {
            if !matches!(c, '0'..='9' | ';' | ':' | '?') {
                break;
            }
        }
    }
    out
}

/// Drops an entity's call lock from the map once nobody else is waiting for it, so the map
/// doesn't grow with every entity ever called.
struct ReleaseWhenIdle<'a> {
    core: &'a Core,
    entity_id: EntityId,
}

impl Drop for ReleaseWhenIdle<'_> {
    fn drop(&mut self) {
        let mut busy = self
            .core
            .0
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // 2 = the map's copy and this call's. Anything more means another call is waiting.
        if busy
            .get(&self.entity_id)
            .is_some_and(|lock| Arc::strong_count(lock) <= 2)
        {
            busy.remove(&self.entity_id);
        }
    }
}

/// Forgets a recorded call unless it was delivered, whatever ends the call: an error, a timeout,
/// or the caller dropping the future.
struct Delivery<'a> {
    core: &'a Core,
    protocol: ProtocolId,
    context_id: ContextId,
    entity_id: EntityId,
    delivered: bool,
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        if !self.delivered {
            self.core
                .forget_call(&self.protocol, &self.context_id, &self.entity_id);
        }
    }
}

/// A device its protocol removed, and the entities it had, by protocol and unique id.
#[derive(Debug, Clone)]
pub struct Retired {
    pub device: DeviceId,
    pub entities: Vec<(ProtocolId, UniqueId)>,
    /// Set when the protocol took it away on its own, without a person asking, and it was in
    /// the home: what to write down so it's kept rather than forgotten (`gone.toml`,
    /// `docs/specs/config.md` §3.2). `None` when a person unpaired it, or it was only found:
    /// then it's forgotten as a device a person removed is.
    pub gone: Option<irori_types::GoneDevice>,
}

/// How long after a person asks to unpair a device its protocol's removal of it is taken as
/// that person's: the unpair's own wait, the server's watch for a late answer, and room to
/// spare.
const UNPAIR_ASKED_FOR: Duration = Duration::from_secs(10 * 60);

/// What each list of rooms holds, with the revision of the home it was worked out at.
type ReachCache = BTreeMap<Vec<AreaId>, (u64, Arc<Rooms>)>;

/// A handle to the core. Cheap to clone; all clones share the same home.
#[derive(Debug, Clone)]
pub struct Core(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    clock: Arc<dyn Clock>,
    version: Version,
    // Never held across an `.await`: every change is a short synchronous step.
    home: RwLock<Home>,
    events: broadcast::Sender<Event>,
    /// Devices their own protocol removed, with the entities they had.
    retired: broadcast::Sender<Retired>,
    /// Devices a person asked to unpair, until when a removal of each by its protocol is
    /// theirs: forgotten for good, rather than kept as gone.
    unpairing: Mutex<HashMap<DeviceId, std::time::Instant>>,
    links: RwLock<HashMap<ProtocolId, mpsc::Sender<IncomingCall>>>,
    /// Keyed by extension id rather than protocol id: an action is triggered on the extension
    /// itself, not resolved through an entity the way a service call is (D25 makes the two ids
    /// equal in practice, but this table's key says what it's actually keyed by).
    action_links: RwLock<HashMap<ExtensionId, mpsc::Sender<IncomingAction>>>,
    /// When each extension's open actions close (`set_action_open`). On this process's own
    /// monotonic clock: the extension says how long is left, not what time it thinks it is.
    action_windows: RwLock<HashMap<ExtensionId, BTreeMap<String, std::time::Instant>>>,
    /// Each running extension's last maps of its networks (`set_networks`).
    networks: RwLock<HashMap<ExtensionId, Vec<irori_types::Network>>>,
    /// Running engines that have a page, keyed by extension id: where the page's questions go.
    app_links: RwLock<HashMap<ExtensionId, mpsc::Sender<AppCall>>>,
    /// Where `history:read` is answered from; nothing until the binary provides it.
    history: RwLock<Option<Arc<dyn HistorySource>>>,
    /// History borrowed from bridged systems, kept for a few minutes (`past.rs`).
    past: past::PastCache,
    /// The config directory, handed to engines whose permissions name it.
    config_dir: RwLock<Option<PathBuf>>,
    /// Where the home is and its time zone (`home.toml`), for engines that fire by the clock.
    place: RwLock<irori_types::HomeSettings>,
    /// One lock per entity, so calls on the same entity happen one after another.
    busy: Mutex<HashMap<EntityId, Arc<tokio::sync::Mutex<()>>>>,
    /// The cameras being watched live, and who watches each.
    live: Arc<live::LiveHub>,
    /// The cameras someone is talking through.
    talking: Arc<talk::TalkSlots>,
    /// Which update is installing on each protocol, and which wait their turn.
    installs: Mutex<installs::Installs>,
    extensions: RwLock<BTreeMap<ExtensionId, ExtensionOverview>>,
    /// Each extension's settings. A watch channel, because the host has to notice a change and
    /// restart the extension with it.
    extension_settings: watch::Sender<ExtensionSettings>,
    /// Extensions a person has turned off (`irori.toml`). Watched like settings: turning one off
    /// stops it, turning it back on starts it.
    disabled: watch::Sender<BTreeSet<ExtensionId>>,
    /// Each protocol's small private values (`docs/specs/protocols.md` §5).
    storage: RwLock<Arc<dyn irori_protocol::Storage>>,
    /// Held while what the home keeps of itself is taken and written, so two writers can't
    /// land in the other order and leave the older one kept (`home::known`).
    keeping: Mutex<()>,
    /// A write of what the home keeps is waiting to happen (`KEEP_AFTER`).
    keep_due: AtomicBool,
    /// The last lines each extension wrote to its own stderr, newest last. An extension that
    /// fails says why in its own words and nowhere else; keeping the tail is what lets the card
    /// show a real reason instead of an exit status, and what the log window reads.
    logs: RwLock<BTreeMap<ExtensionId, VecDeque<String>>>,
    /// Counts the changes to the registry and to what a person said about it: what a person's
    /// rooms are worked out from. Counted before the event that announces the change goes out,
    /// so whoever hears it and asks gets an answer that includes it.
    registry_revision: AtomicU64,
    /// What each list of rooms holds, as of the revision it was worked out at.
    reaches: Mutex<ReachCache>,
    /// Who is in the home and what each can reach, as the one who reads `users.toml` said.
    people: RwLock<Vec<Person>>,
    /// Which extensions the home trusts to limit what a regular user can do with their page.
    /// Asked each time, so a package that is replaced stops being trusted at once.
    trusted_with_people: RwLock<Option<people::Trust>>,
    /// Where an engine's remarks go, for the activity log.
    notes: RwLock<Option<Arc<dyn Notes>>>,
    /// What was lost because Irori fell behind, since this start (issue #97). Written only
    /// when something is.
    behind: Mutex<behind::Ledger>,
}

/// How many lines of an extension's own output are kept. Enough for a stack trace or a
/// configuration dump to be readable in full, few enough that a chatty extension — Zigbee2MQTT
/// forwards everything it prints — can't grow this without bound.
pub const LOG_LINES_KEPT: usize = 400;

/// The longest line kept, in bytes. A runaway line is truncated rather than dropped: its start
/// is usually the part that says what happened.
const LOG_LINE_MAX: usize = 4096;

/// Why an action call didn't happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallActionError {
    /// No such extension, or it's not running (or declares no such action — the API layer
    /// checks the action id is one the extension actually declared before calling this deep).
    NotRunning(ExtensionId),
    /// The extension says the action failed.
    Failed(String),
    /// Didn't answer within [`SERVICE_CALL_TIMEOUT`], or the action's own
    /// `answer_within_seconds`.
    Timeout,
}

impl fmt::Display for CallActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning(extension) => write!(f, "`{extension}` is not running"),
            Self::Failed(why) => f.write_str(why),
            Self::Timeout => f.write_str("the extension did not answer in time"),
        }
    }
}

impl std::error::Error for CallActionError {}

fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Core {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let version = Version::try_from(irori_types::VERSION)
            .expect("the resolved build version is a valid semantic version");
        Self::with_version(clock, version)
    }

    /// For tests of version compatibility.
    pub fn with_version(clock: Arc<dyn Clock>, version: Version) -> Self {
        Self(Arc::new(Shared {
            clock,
            version,
            home: RwLock::default(),
            events: broadcast::channel(EVENT_BUFFER).0,
            retired: broadcast::channel(EVENT_BUFFER).0,
            unpairing: Mutex::default(),
            links: RwLock::default(),
            action_links: RwLock::default(),
            action_windows: RwLock::default(),
            networks: RwLock::default(),
            app_links: RwLock::default(),
            history: RwLock::default(),
            past: past::PastCache::default(),
            config_dir: RwLock::default(),
            place: RwLock::default(),
            busy: Mutex::default(),
            live: Arc::default(),
            talking: Arc::default(),
            installs: Mutex::default(),
            extensions: RwLock::default(),
            extension_settings: watch::Sender::new(ExtensionSettings::default()),
            disabled: watch::Sender::new(BTreeSet::new()),
            storage: RwLock::new(Arc::new(irori_protocol::MemoryStorage::default())),
            keeping: Mutex::default(),
            keep_due: AtomicBool::new(false),
            logs: RwLock::new(BTreeMap::new()),
            registry_revision: AtomicU64::new(0),
            reaches: Mutex::default(),
            people: RwLock::default(),
            trusted_with_people: RwLock::default(),
            notes: RwLock::default(),
            behind: Mutex::default(),
        }))
    }

    pub fn version(&self) -> &Version {
        &self.0.version
    }

    pub fn now(&self) -> Timestamp {
        self.0.clock.now()
    }

    /// Notes that `count` changes, events or reports were lost between `from` and `to` because
    /// Irori fell behind, for the home page's notice (issue #97). Only for a loss: nothing
    /// that arrives in time comes here.
    pub fn fell_behind(&self, lost: behind::Lost, count: u64, from: Timestamp, to: Timestamp) {
        self.0
            .behind
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .note(lost, count, from, to);
    }

    /// What was lost since `since`, oldest first. Empty in a home that kept up.
    pub fn fell_behind_since(&self, since: Timestamp) -> Vec<behind::Episode> {
        self.0
            .behind
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .since(since)
    }

    /// A fresh context for something that starts here, e.g. a command from the UI. Use the
    /// context that caused it instead when there is one (`docs/specs/entities.md` §6).
    pub fn new_context(&self, origin: Origin) -> Context {
        Context {
            id: context_id::new_context_id(self.now()),
            parent_id: None,
            origin,
        }
    }

    /// Every event from now on. A listener that falls more than 1024 events behind skips ahead
    /// and is told how many it missed.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.0.events.subscribe()
    }

    /// How many events some listener has yet to read. Work that publishes a great many at once
    /// (adding a couple of hundred devices) waits for this to fall before publishing more, so no
    /// listener falls far enough behind to miss any. Reading it changes nothing.
    pub fn events_waiting(&self) -> usize {
        self.0.events.len()
    }

    /// How many events a listener can fall behind before it starts missing them.
    pub const fn event_buffer() -> usize {
        EVENT_BUFFER
    }

    /// Devices their protocol removed for good (`docs/specs/protocols.md` §4, *Remove a
    /// device*), for the config files to forget as they would a device a person removed.
    /// Taking a device out of the home, which puts it back among what was found, isn't this.
    pub fn retired(&self) -> broadcast::Receiver<Retired> {
        self.0.retired.subscribe()
    }

    pub fn devices(&self) -> Vec<Device> {
        read(&self.0.home).devices().cloned().collect()
    }

    pub fn entities(&self) -> Vec<Entity> {
        read(&self.0.home).entities().cloned().collect()
    }

    /// One entity, when it is in the home.
    pub fn entity(&self, id: &EntityId) -> Option<Entity> {
        read(&self.0.home).entity(id).cloned()
    }

    pub fn states(&self) -> Vec<EntityState> {
        read(&self.0.home).states().cloned().collect()
    }

    pub fn state(&self, entity_id: &EntityId) -> Option<EntityState> {
        read(&self.0.home).state(entity_id).cloned()
    }

    pub fn extensions(&self) -> BTreeMap<ExtensionId, ExtensionOverview> {
        let mut extensions = read(&self.0.extensions).clone();
        let now = std::time::Instant::now();
        for (extension, windows) in read(&self.0.action_windows).iter() {
            let Some(overview) = extensions.get_mut(extension) else {
                continue;
            };
            for (action, closes) in windows {
                let left = closes.saturating_duration_since(now);
                if !left.is_zero() {
                    let closes_in_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
                    overview
                        .open_actions
                        .insert(action.clone(), OpenAction { closes_in_ms });
                }
            }
        }
        // Only a proposal sends this looking at the home; a home whose extensions propose
        // nothing is answered as before.
        if extensions
            .values()
            .any(|overview| overview.suggested_layout.is_some())
        {
            let home = read(&self.0.home);
            for overview in extensions.values_mut() {
                overview.suggested_layout = overview
                    .suggested_layout
                    .take()
                    .map(|layout| layout.missing_from(home.settings()))
                    .filter(|missing| !missing.is_empty());
            }
        }
        extensions
    }

    /// The floors and rooms `extension` proposes and the home doesn't have yet, by name.
    /// `None` for an extension Irori doesn't know; an empty layout when it proposes nothing
    /// new.
    pub fn missing_layout(&self, extension: &ExtensionId) -> Option<irori_types::SuggestedLayout> {
        let layout = read(&self.0.extensions)
            .get(extension)?
            .suggested_layout
            .clone()
            .unwrap_or_default();
        Some(layout.missing_from(read(&self.0.home).settings()))
    }

    /// An extension's icon, if it has one.
    pub fn extension_icon(&self, extension: &ExtensionId) -> Option<String> {
        read(&self.0.extensions)
            .get(extension)?
            .info
            .as_ref()?
            .icon
            .clone()
    }

    /// Whether [`Self::extension_icon`] would return `Some`, without cloning the SVG just to
    /// throw it away — the catalog checks this for every entry on every request.
    pub fn has_extension_icon(&self, extension: &ExtensionId) -> bool {
        read(&self.0.extensions)
            .get(extension)
            .and_then(|overview| overview.info.as_ref())
            .is_some_and(|info| info.icon.is_some())
    }

    /// The rooms of the home, as the config directory has them.
    pub fn areas(&self) -> Vec<Area> {
        read(&self.0.home).areas().to_vec()
    }

    /// What a person can see and use. `rooms` is their list from `users.toml`: `None` is the
    /// whole home, and so is anybody who isn't held to one (`docs/specs/access.md` §1).
    ///
    /// Worked out once per list and revision of the home, so asking again is a lookup.
    pub fn reach_for(&self, rooms: Option<&[AreaId]>) -> Reach {
        let Some(rooms) = rooms else {
            return Reach::Whole;
        };
        let mut wanted = rooms.to_vec();
        wanted.sort();
        wanted.dedup();
        // The revision first: a change that lands while this is worked out leaves the answer
        // looking older than it is, which is asked again, never newer.
        let revision = self.0.registry_revision.load(Ordering::SeqCst);
        let mut cache = self
            .0
            .reaches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((at, held)) = cache.get(&wanted)
            && *at == revision
        {
            return Reach::Rooms(held.clone());
        }
        let held = Arc::new(Rooms::of(&read(&self.0.home), &wanted));
        // A list nobody asks for any more is dropped with the rest of what is out of date.
        cache.retain(|_, (at, _)| *at == revision);
        cache.insert(wanted, (revision, held.clone()));
        Reach::Rooms(held)
    }

    /// The levels of the home, lowest first.
    pub fn floors(&self) -> Vec<irori_types::Floor> {
        let mut floors = read(&self.0.home).floors().to_vec();
        floors.sort_by(|a, b| (a.level, &a.id).cmp(&(b.level, &b.id)));
        floors
    }

    /// The home as it is drawn: walls, their doors and windows, and where the devices are.
    /// Blank until somebody draws one.
    pub fn floorplan(&self) -> irori_types::Floorplan {
        read(&self.0.home).floorplan().clone()
    }

    /// What a person has said about this home (`docs/specs/config.md`).
    pub fn settings(&self) -> Settings {
        read(&self.0.home).settings().clone()
    }

    /// Devices a person has chosen to keep out of the home, to list so they can be let back in.
    pub fn held_devices(&self) -> Vec<HeldDevice> {
        read(&self.0.home).held_devices()
    }

    /// The held devices of `protocol` that would bring any of `entities` ([`HeldDevice`]).
    pub fn held_bringing(&self, protocol: &ProtocolId, entities: &[UniqueId]) -> Vec<HeldDevice> {
        read(&self.0.home).held_bringing(protocol, entities)
    }

    pub fn entity_key(&self, id: &EntityId) -> Option<SettingsKey> {
        read(&self.0.home).entity_key(id)
    }

    /// The devices handed over to another way of reaching them (`handovers.toml`), by the id
    /// of the one that stepped aside.
    pub fn handovers(&self) -> BTreeMap<DeviceId, irori_types::Handover> {
        read(&self.0.home).settings().handovers.clone()
    }

    /// The entities this one took over from, each with the handover that says when: what they
    /// recorded in that span is shown as this one's history (`Handover::spans`). Empty in a
    /// home that never handed a device over.
    pub fn took_over_from(&self, entity: &EntityId) -> Vec<(EntityId, irori_types::Handover)> {
        let home = read(&self.0.home);
        home.settings()
            .handovers
            .values()
            .flat_map(|handover| {
                handover
                    .entities
                    .iter()
                    .filter(|(_, now)| *now == entity)
                    .map(|(before, _)| (before.clone(), handover.clone()))
            })
            .collect()
    }

    /// The entities standing for those of devices that stepped aside and came through
    /// `protocol`: what that protocol lends of them is theirs to keep once it's gone.
    pub fn standing_for_devices_of(&self, protocol: &ProtocolId) -> Vec<EntityId> {
        let home = read(&self.0.home);
        home.settings()
            .handovers
            .iter()
            .filter(|(from, _)| home.found_protocol(from).as_ref() == Some(protocol))
            .flat_map(|(_, handover)| handover.entities.values().cloned())
            .collect()
    }

    /// Whether this entity's history stays although it left the home: its device was handed
    /// over to another way of reaching it, or its protocol took it away without a person asking
    /// (`docs/specs/config.md` §3.2).
    pub fn keeps_history(&self, entity: &EntityId) -> bool {
        read(&self.0.home).keeps_history(entity)
    }

    /// Whether two devices are one piece of hardware that two extensions reach
    /// (`docs/specs/protocols.md` §6.1).
    pub fn same_hardware(&self, one: &DeviceId, other: &DeviceId) -> bool {
        read(&self.0.home).same_hardware(one, other)
    }

    /// Brings the registry in line with what a person has said, publishing what changed.
    ///
    /// This is the only way settings reach the core, whether they came from a UI edit or from
    /// someone editing the files (`irori-config`). The core itself never touches the disk.
    pub fn apply_settings(&self, settings: Settings) {
        let stamp = self.stamp();
        let events = write(&self.0.home).apply_settings(settings, &stamp);
        self.keep_known();
        self.publish(events);
    }

    /// Puts back every device and entity the home had when Irori last ran, before any
    /// extension starts: unavailable, with the value it last had, under the id it had, until
    /// its extension describes it again (`home::known`, issue #92). Call it once, after
    /// [`Self::use_storage`], [`Self::use_history`], the settings and the turned-off extensions,
    /// and before the extension host starts. `builtins` are the protocols built into Irori:
    /// they describe everything as they start, so nothing of theirs is kept.
    pub fn restore_home(&self, builtins: impl IntoIterator<Item = ProtocolId>) {
        let Ok(system) = system_extension() else {
            return;
        };
        let storage = Arc::clone(&read(&self.0.storage));
        let keys = match storage.keys(&system, home::known::PREFIX) {
            Ok(keys) => keys,
            Err(error) => {
                tracing::warn!(%error, "could not read the stored device records; devices will appear when their extensions describe them");
                return;
            }
        };
        let mut kept = Vec::with_capacity(keys.len());
        for key in keys {
            if !key.starts_with(home::known::DEVICE_PREFIX)
                && !key.starts_with(home::known::ENTITY_PREFIX)
            {
                continue;
            }
            match storage.load(&system, &key) {
                Ok(Some(value)) => kept.push((key, value)),
                Ok(None) => {}
                Err(error) => tracing::warn!(%key, %error, "could not read a stored device record"),
            }
        }
        let waiting: BTreeSet<ProtocolId> = self
            .0
            .disabled
            .borrow()
            .iter()
            .filter_map(|extension| ProtocolId::try_from(extension.as_str()).ok())
            .collect();
        let history = read(&self.0.history).clone();
        let last = |id: &EntityId| history.as_ref().and_then(|history| history.last(id));
        let stamp = self.stamp();
        let restored = write(&self.0.home).restore_known(
            kept,
            builtins.into_iter().collect(),
            &waiting,
            &last,
            &stamp,
        );
        tracing::info!(
            devices = restored.devices,
            entities = restored.entities,
            dropped = restored.dropped.len(),
            "restored devices and entities from the previous run; each is unavailable until its extension describes it again"
        );
        let dropped: Vec<(String, Option<serde_json::Value>)> = restored
            .dropped
            .into_iter()
            .map(|key| (key, None))
            .collect();
        if !dropped.is_empty()
            && let Err(error) = storage.store_many(&system, &dropped)
        {
            tracing::warn!(%error, "could not delete expired device records");
        }
        self.keep_known();
        self.publish(restored.events);
    }

    /// Writes what changed in what the home keeps of itself (`home::known`), soon: a moment later, together
    /// with whatever else changes meanwhile, off the async runtime. With no runtime (a test),
    /// at once.
    fn keep_known(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.flush_known();
            return;
        };
        if self.0.keep_due.swap(true, Ordering::SeqCst) {
            return;
        }
        let core = self.clone();
        runtime.spawn(async move {
            tokio::time::sleep(KEEP_AFTER).await;
            core.0.keep_due.store(false, Ordering::SeqCst);
            let writing = tokio::task::spawn_blocking(move || core.flush_known());
            if let Err(error) = writing.await {
                tracing::warn!(%error, "could not save device records for the next start");
            }
        });
    }

    /// Writes what changed in what the home keeps of itself now, in one batch. Called as Irori
    /// stops, so the last few changes aren't left waiting (`home::known`).
    pub fn flush_known(&self) {
        let _keeping = self
            .0
            .keeping
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = self.now();
        let values = write(&self.0.home).known_to_store(now);
        if values.is_empty() {
            return;
        }
        let stored = system_extension().and_then(|system| {
            read(&self.0.storage)
                .store_many(&system, &values)
                .map_err(Rejected)
        });
        if let Err(error) = stored {
            tracing::warn!(%error, "could not save device records for the next start");
        }
    }

    /// Says where the home is and what its time zone is. Engines that read the registry are
    /// told when it changes, so a time trigger moves with the zone it's read in.
    pub fn apply_home(&self, home: irori_types::HomeSettings) {
        {
            let mut place = write(&self.0.place);
            if *place == home {
                return;
            }
            *place = home.clone();
        }
        self.publish(vec![Event::PlaceChanged { home }]);
    }

    /// Where the home is and its time zone, as last said.
    pub fn place(&self) -> irori_types::HomeSettings {
        read(&self.0.place).clone()
    }

    /// What `extension` is started with now: its settings and its secrets, as one table. Compared
    /// before and after a change, it says whether the change restarts it, by the same rule the
    /// host uses. Never logged or sent anywhere: it holds secrets.
    pub fn extension_settings_of(&self, extension: &ExtensionId) -> serde_json::Value {
        self.0.extension_settings.borrow().of(extension)
    }

    /// Replaces every extension's settings. An extension whose own settings changed is restarted
    /// with the new ones; the rest aren't touched (`docs/specs/protocols.md` §3).
    ///
    /// Like [`Core::apply_settings`], this is how settings reach the core whether they were typed
    /// into a file or sent from the UI; the core never reads the disk.
    pub fn apply_extension_settings(&self, settings: ExtensionSettings) {
        self.0.extension_settings.send_if_modified(|current| {
            if *current == settings {
                return false;
            }
            *current = settings;
            true
        });
    }

    pub(crate) fn extension_settings(&self) -> watch::Receiver<ExtensionSettings> {
        self.0.extension_settings.subscribe()
    }

    /// Where protocols' stored values are kept. Until this is called they last only as long as
    /// the process; set it before starting extensions.
    pub fn use_storage(&self, storage: Arc<dyn irori_protocol::Storage>) {
        *write(&self.0.storage) = storage;
        self.restore_skips();
    }

    fn load(
        &self,
        extension: &ExtensionId,
        key: &str,
    ) -> Result<Option<serde_json::Value>, Rejected> {
        check_key(key)?;
        read(&self.0.storage)
            .load(extension, key)
            .map_err(|e| Rejected(format!("could not read `{key}`: {e}")))
    }

    fn store(
        &self,
        extension: &ExtensionId,
        key: &str,
        value: Option<&serde_json::Value>,
    ) -> Result<(), Rejected> {
        check_key(key)?;
        if let Some(value) = value {
            let size = serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len());
            if size > irori_protocol::MAX_STORED_VALUE {
                return Err(Rejected(format!(
                    "`{key}` is {size} bytes as JSON; stored values are at most {} bytes",
                    irori_protocol::MAX_STORED_VALUE
                )));
            }
        }
        read(&self.0.storage)
            .store(extension, key, value)
            .map_err(|e| Rejected(format!("could not store `{key}`: {e}")))
    }

    /// Which extensions stay off. One that's running and is now named here is stopped; one that
    /// was named and no longer is starts.
    pub fn apply_disabled_extensions(&self, disabled: BTreeSet<ExtensionId>) {
        self.0.disabled.send_if_modified(|current| {
            if *current == disabled {
                return false;
            }
            *current = disabled;
            true
        });
    }

    pub(crate) fn disabled_extensions(&self) -> watch::Receiver<BTreeSet<ExtensionId>> {
        self.0.disabled.subscribe()
    }

    /// Asks an entity to do something, and waits for its protocol's answer (at most
    /// [`SERVICE_CALL_TIMEOUT`]). `context` says who's asking.
    ///
    /// Three things an update is asked are answered here rather than by its protocol: skipping a
    /// version and taking that back, which only Irori remembers, and an install while another
    /// is running on the same protocol, which waits its turn ([`installs`]) and is `Ok` at once.
    pub async fn call_service(
        &self,
        entity_id: &EntityId,
        command: Command,
        context: Context,
    ) -> Result<(), CallError> {
        self.call(entity_id, command, context, false).await
    }

    /// `its_turn` is for an install coming off the line: it's sent without asking for a turn,
    /// and whoever took it off the line sees to what happens next.
    async fn call(
        &self,
        entity_id: &EntityId,
        command: Command,
        context: Context,
        its_turn: bool,
    ) -> Result<(), CallError> {
        // The whole call, queueing included, fits in SERVICE_CALL_TIMEOUT.
        let deadline = tokio::time::Instant::now() + SERVICE_CALL_TIMEOUT;

        // One call at a time per entity: two toggles arriving together must not both read the
        // same "off" and both turn it on. Held until the protocol answers, so the second
        // toggle sees the result of the first.
        let busy = Arc::clone(
            self.0
                .busy
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(entity_id.clone())
                .or_default(),
        );
        let _release = ReleaseWhenIdle {
            core: self,
            entity_id: entity_id.clone(),
        };
        let _turn = tokio::time::timeout_at(deadline, busy.lock())
            .await
            .map_err(|_| CallError::Timeout)?;

        let resolved = read(&self.0.home).resolve(entity_id, command)?;
        let installing = match resolved.service {
            Service::UpdateSkip | Service::UpdateClearSkipped => {
                return self.answer_skip(entity_id, &resolved.service, context);
            }
            Service::UpdateInstall => {
                if !its_turn && !self.take_turn(entity_id, &resolved.protocol, &context)? {
                    return Ok(());
                }
                let stamp = self.stamp();
                let events = write(&self.0.home).begin_update(entity_id, &stamp);
                self.publish(events);
                true
            }
            _ => false,
        };
        let protocol = resolved.protocol.clone();
        let outcome = self.dispatch(entity_id, resolved, context, deadline).await;
        if installing && !its_turn && outcome.is_err() {
            // The caller is told why; the next in line shouldn't wait for it.
            self.install_over(&protocol, entity_id);
        }
        outcome
    }

    /// Sends a resolved call to its protocol and waits for the answer, until `deadline`.
    async fn dispatch(
        &self,
        entity_id: &EntityId,
        resolved: home::Resolved,
        context: Context,
        deadline: tokio::time::Instant,
    ) -> Result<(), CallError> {
        let sender = read(&self.0.links)
            .get(&resolved.protocol)
            .cloned()
            .ok_or_else(|| CallError::NotRunning(resolved.protocol.clone()))?;
        // Both recorded before sending, because the protocol may answer and report before
        // this task runs again. The guard undoes them unless the call is delivered, including
        // when the caller drops this future mid-send.
        {
            let mut home = write(&self.0.home);
            home.record_call(&resolved.protocol, context.id.clone(), self.now());
            home.record_command(entity_id, &resolved.service);
        }
        let mut delivery = Delivery {
            core: self,
            protocol: resolved.protocol.clone(),
            context_id: context.id.clone(),
            entity_id: entity_id.clone(),
            delivered: false,
        };

        let called = Event::ServiceCalled {
            entity_id: entity_id.clone(),
            service: resolved.service.name(),
            context: context.clone(),
        };
        let (incoming, result) = incoming_call(ServiceCall {
            unique_id: resolved.unique_id.clone(),
            service: resolved.service.clone(),
            context,
        });
        let protocol = resolved.protocol.clone();
        // The registry can change while a call is being prepared (a protocol re-describing
        // or removing the entity), so check again right before sending. A change after this
        // point reaches the protocol, which answers with an error like any other device
        // trouble (`docs/specs/protocols.md` §7.3).
        if !read(&self.0.home).still_dispatchable(entity_id, &resolved) {
            return Err(CallError::NotSupported(format!(
                "`{entity_id}` changed while the call was being prepared; try again"
            )));
        }
        let sent = tokio::time::timeout_at(deadline, sender.send(incoming)).await;
        if !matches!(sent, Ok(Ok(()))) {
            return Err(match sent {
                Err(_) => CallError::Timeout,
                _ => CallError::NotRunning(protocol),
            });
        }
        delivery.delivered = true;
        // Only once the protocol has it: a call that never went out wasn't made.
        self.publish(vec![called]);

        let outcome = match tokio::time::timeout_at(deadline, result).await {
            Err(_) => Err(CallError::Timeout),
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(match e.code {
                ServiceErrorCode::Unavailable => CallError::Unavailable(e.message),
                ServiceErrorCode::Failed => CallError::Failed(e.message),
            }),
            Ok(Err(_)) => Err(CallError::Failed(
                "the protocol dropped the call without answering".into(),
            )),
        };
        if outcome.is_err() {
            // It didn't happen, so the entity is whatever it last reported.
            write(&self.0.home).forget_command(entity_id);
        }
        outcome
    }

    /// Skipping a version and taking that back: the core's own, and never sent to a protocol.
    fn answer_skip(
        &self,
        entity_id: &EntityId,
        service: &Service,
        context: Context,
    ) -> Result<(), CallError> {
        let stamp = self.stamp();
        let events = {
            let mut home = write(&self.0.home);
            match service {
                Service::UpdateSkip => home.skip_update(entity_id, &context, &stamp)?,
                _ => home.clear_skipped_update(entity_id, &context, &stamp)?,
            }
        };
        let left = matches!(service, Service::UpdateSkip) && self.installs().leave(entity_id);
        let mut events = events;
        events.push(Event::ServiceCalled {
            entity_id: entity_id.clone(),
            service: service.name(),
            context,
        });
        if left {
            events.push(Event::InstallsChanged);
        }
        self.publish(events);
        self.store_skips();
        Ok(())
    }

    /// Whether an install asked for now can be sent now. `false` when it waits its turn behind
    /// another on the same protocol, or was already asked for.
    fn take_turn(
        &self,
        entity_id: &EntityId,
        protocol: &ProtocolId,
        context: &Context,
    ) -> Result<bool, CallError> {
        let installed = {
            let home = read(&self.0.home);
            let update = home.update(entity_id);
            if update.is_some_and(|update| update.in_progress) {
                return Err(CallError::NotSupported(format!(
                    "`{entity_id}` is already installing"
                )));
            }
            // A device with nothing to install takes the message and does nothing, which would
            // hold the line until it was given up on. One that hasn't said is given the chance.
            if let Some(update) = update.filter(|update| !update.available) {
                return Err(CallError::NotSupported(if update.is_skipped() {
                    format!("`{entity_id}` has a skipped version; undo the skip to install it")
                } else {
                    format!("`{entity_id}` has no update to install")
                }));
            }
            update.and_then(|update| update.installed_version.clone())
        };
        let asked = self.installs().ask(
            protocol,
            entity_id,
            context,
            installed.as_deref(),
            tokio::time::Instant::now(),
        );
        match asked {
            installs::Asked::Waits => self.publish(vec![Event::InstallsChanged]),
            // Watched from the moment it has the turn, not from when it's sent: whoever asked
            // can walk away mid-call, and the line must still move.
            installs::Asked::Go => self.watch_install(protocol.clone(), entity_id.clone()),
        }
        Ok(asked == installs::Asked::Go)
    }

    /// The updates waiting their turn to install.
    pub fn queued_installs(&self) -> Vec<QueuedInstall> {
        self.installs().waiting()
    }

    fn installs(&self) -> std::sync::MutexGuard<'_, installs::Installs> {
        self.0
            .installs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The install of `entity_id` on `protocol` is over, however it went: sends the next in
    /// line. Says nothing when `entity_id` isn't the one installing there.
    fn install_over(&self, protocol: &ProtocolId, entity_id: &EntityId) {
        let Some(next) = self.next_install(protocol, entity_id) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (core, protocol) = (self.clone(), protocol.clone());
        runtime.spawn(async move { core.run_line(protocol, next).await });
    }

    /// Ends `entity_id`'s install on `protocol` and names the next in line, now the one
    /// installing. `None` when nothing waits, or `entity_id` wasn't the one installing.
    fn next_install(
        &self,
        protocol: &ProtocolId,
        entity_id: &EntityId,
    ) -> Option<(EntityId, Context)> {
        let next = {
            let home = read(&self.0.home);
            self.installs().next(
                protocol,
                entity_id,
                |next| home.update(next)?.installed_version.clone(),
                tokio::time::Instant::now(),
            )
        };
        if let Some((next, _)) = &next {
            self.publish(vec![Event::InstallsChanged]);
            self.watch_install(protocol.clone(), next.clone());
        }
        next
    }

    /// Sends installs off the line until one is taken, each as whoever asked for it. One that
    /// can't be sent says why on its entity, since nobody is waiting for the answer any more.
    async fn run_line(self, protocol: ProtocolId, first: (EntityId, Context)) {
        let mut next = Some(first);
        while let Some((entity_id, context)) = next.take() {
            // It may have been installed some other way, or skipped, while it waited.
            let nothing_to_install = read(&self.0.home)
                .update(&entity_id)
                .is_some_and(|update| !update.available);
            if nothing_to_install {
                next = self.next_install(&protocol, &entity_id);
                continue;
            }
            match self
                .call(&entity_id, Command::new("install"), context, true)
                .await
            {
                Ok(()) => return,
                Err(error) => {
                    self.fail_update(&entity_id, &format!("The install request failed: {error}."));
                    next = self.next_install(&protocol, &entity_id);
                }
            }
        }
    }

    /// Keeps an eye on an install from the moment it has its turn: one that never starts, or
    /// goes quiet for too long, failed, and the next in line goes. It stops by itself once
    /// `entity_id` isn't the one installing.
    fn watch_install(&self, protocol: ProtocolId, entity_id: EntityId) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let core = self.clone();
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(INSTALL_CHECKED_EVERY).await;
                let watch =
                    core.installs()
                        .watch(&protocol, &entity_id, tokio::time::Instant::now());
                match watch {
                    installs::Watch::Fine => {}
                    installs::Watch::Over => return,
                    installs::Watch::Overdue(why) => {
                        core.fail_update(&entity_id, why);
                        core.install_over(&protocol, &entity_id);
                        return;
                    }
                }
            }
        });
    }

    fn fail_update(&self, entity_id: &EntityId, why: &str) {
        let stamp = self.stamp();
        let events = write(&self.0.home).fail_update(entity_id, why, &stamp);
        self.publish(events);
    }

    /// Keeps the skipped versions, when they've changed.
    fn store_skips(&self) {
        let Some(skips) = write(&self.0.home).skips_to_store() else {
            return;
        };
        let stored = system_extension().and_then(|system| {
            let value = serde_json::to_value(&skips).map_err(|e| Rejected(e.to_string()))?;
            self.store(&system, SKIPPED_UPDATES, Some(&value))
        });
        if let Err(error) = stored {
            tracing::warn!(%error, "could not keep which updates were skipped");
        }
    }

    fn restore_skips(&self) {
        let stored = system_extension().and_then(|system| self.load(&system, SKIPPED_UPDATES));
        match stored.map(|value| value.map(serde_json::from_value)) {
            Ok(Some(Ok(skips))) => write(&self.0.home).restore_skips(skips),
            Ok(None) => {}
            Ok(Some(Err(error))) => {
                tracing::warn!(%error, "could not read which updates were skipped");
            }
            Err(error) => tracing::warn!(%error, "could not read which updates were skipped"),
        }
    }

    /// Hands what is asked of `extension`'s engine to the caller instead of a process, until the
    /// receiver is dropped. For tests of what asks an engine (the server's handover asks
    /// Automations), which have no engine binary to start.
    #[doc(hidden)]
    pub fn answer_app_requests_here(&self, extension: &ExtensionId) -> mpsc::Receiver<AppCall> {
        let (calls, asked) = mpsc::channel(16);
        write(&self.0.app_links).insert(extension.clone(), calls);
        asked
    }

    /// Asks an extension's engine something on behalf of its page, and waits for the answer (at
    /// most [`APP_REQUEST_TIMEOUT`]).
    pub async fn app_request(
        &self,
        extension: &ExtensionId,
        method: String,
        params: serde_json::Value,
        caller: irori_protocol::engine::Caller,
    ) -> Result<serde_json::Value, AppRequestError> {
        // An engine that doesn't limit what a regular user can do is never told there is one
        // asking: one that ignored the field would take them for the home.
        if !caller.owner && !self.limits_people(extension) {
            return Err(AppRequestError::Failed(format!(
                "`{extension}` is not for regular users"
            )));
        }
        let sender = read(&self.0.app_links)
            .get(extension)
            .cloned()
            .ok_or_else(|| AppRequestError::NotRunning(extension.clone()))?;
        let (reply, result) = tokio::sync::oneshot::channel();
        let deadline = tokio::time::Instant::now() + APP_REQUEST_TIMEOUT;
        let call = AppCall {
            method,
            params,
            caller: (!caller.owner).then_some(caller),
            reply,
        };
        let sent = tokio::time::timeout_at(deadline, sender.send(call)).await;
        if !matches!(sent, Ok(Ok(()))) {
            return Err(match sent {
                Err(_) => AppRequestError::Timeout,
                _ => AppRequestError::NotRunning(extension.clone()),
            });
        }
        match tokio::time::timeout_at(deadline, result).await {
            Err(_) => Err(AppRequestError::Timeout),
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(why))) => Err(AppRequestError::Failed(why)),
            Ok(Err(_)) => Err(AppRequestError::NotRunning(extension.clone())),
        }
    }

    /// Asks a protocol extension something on another extension's behalf
    /// (`docs/specs/protocols.md` §5.5), and waits for its answer (at most [`ASK_TIMEOUT`]).
    /// Only a protocol whose manifest names the asker in `answers` is asked.
    pub async fn ask_extension(
        &self,
        asker: &ExtensionId,
        extension: &ExtensionId,
        method: String,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let answers = read(&self.0.extensions)
            .get(extension)
            .and_then(|overview| overview.info.as_ref())
            .is_some_and(|info| info.answers.contains(asker));
        if !answers {
            return Err(format!(
                "`{extension}` does not accept requests from `{asker}`"
            ));
        }
        let sender = read(&self.0.action_links)
            .get(extension)
            .cloned()
            .ok_or_else(|| format!("`{extension}` is not running"))?;
        let (incoming, result) =
            irori_protocol::host::incoming_ask(asker.as_str().to_owned(), method, params);
        let deadline = tokio::time::Instant::now() + ASK_TIMEOUT;
        match tokio::time::timeout_at(deadline, sender.send(incoming)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(format!("`{extension}` is not running")),
            Err(_) => return Err(format!("`{extension}` is too busy to answer")),
        }
        match tokio::time::timeout_at(deadline, result).await {
            Err(_) => Err(format!("`{extension}` did not respond in time")),
            Ok(Err(_)) => Err(format!(
                "`{extension}` dropped the question without answering"
            )),
            Ok(Ok(answer)) => answer,
        }
    }

    /// Where engines' history questions are answered from. Set it before starting extensions.
    pub fn use_history(&self, history: Arc<dyn HistorySource>) {
        *write(&self.0.history) = Some(history);
    }

    /// An entity's states since `since`, oldest first; empty when nobody keeps history.
    pub fn history(&self, entity_id: &EntityId, since: Timestamp) -> Vec<EntityState> {
        read(&self.0.history)
            .as_ref()
            .map(|history| history.changes(entity_id, since))
            .unwrap_or_default()
    }

    /// The config directory, for engines whose permissions name it. Set it before starting
    /// extensions.
    pub fn use_config_dir(&self, dir: PathBuf) {
        *write(&self.0.config_dir) = Some(dir);
    }

    pub(crate) fn config_dir(&self) -> Option<PathBuf> {
        read(&self.0.config_dir).clone()
    }

    /// Triggers one of an extension's declared actions — the Zigbee `zigbee` protocol's
    /// `permit_join`, say — and waits for its answer: at most [`SERVICE_CALL_TIMEOUT`], or the
    /// action's own `answer_within_seconds` when it declares one (Matter's adding a device).
    /// Unlike a service call, there's no entity to resolve through: the extension id is all
    /// that's needed. `filled` is the way the person picked and what they typed into its fields,
    /// for an action with ways; empty for a plain button.
    pub async fn call_action(
        &self,
        extension: &ExtensionId,
        action_id: &str,
        filled: irori_protocol::Filled,
    ) -> Result<(), CallActionError> {
        let wait = self.action_wait(extension, action_id);
        let asked = irori_protocol::host::incoming_action_with(action_id.to_owned(), filled);
        self.ask(extension, asked, wait).await
    }

    /// How long to wait for an action's answer: what its manifest says, or the usual.
    fn action_wait(&self, extension: &ExtensionId, action_id: &str) -> Duration {
        read(&self.0.extensions)
            .get(extension)
            .and_then(|overview| overview.info.as_ref())
            .and_then(|info| info.actions.iter().find(|action| action.id == action_id))
            .and_then(|action| action.answer_within_seconds)
            .map(|seconds| {
                Duration::from_secs(u64::from(
                    seconds.min(irori_types::MAX_ACTION_ANSWER_SECONDS),
                ))
            })
            .unwrap_or(SERVICE_CALL_TIMEOUT)
    }

    /// Asks an extension to end early an action it said is open: close Zigbee's network
    /// before its minute is up.
    pub async fn stop_action(
        &self,
        extension: &ExtensionId,
        action_id: &str,
    ) -> Result<(), CallActionError> {
        let asked = irori_protocol::host::incoming_stop(action_id.to_owned());
        self.ask(extension, asked, SERVICE_CALL_TIMEOUT).await
    }

    /// Asks an extension that is about to be removed to undo what it changed outside Irori, when
    /// its manifest says `tidies_up` (`docs/specs/protocols.md` §5.6). `Ok` at once for any
    /// other. An error is the extension's reason it can't go yet: it stays installed.
    pub async fn tidy_up(&self, extension: &ExtensionId) -> Result<(), String> {
        let tidies_up = read(&self.0.extensions)
            .get(extension)
            .and_then(|overview| overview.info.as_ref())
            .is_some_and(|info| info.tidies_up);
        if !tidies_up {
            return Ok(());
        }
        let asked = irori_protocol::host::incoming_removing();
        self.ask(extension, asked, TIDY_UP_TIMEOUT)
            .await
            .map_err(|why| match why {
                CallActionError::NotRunning(_) => format!(
                    "`{extension}` must be running to revert its changes outside Irori before \
                     removal: start it, then remove it. Removing it anyway leaves those changes \
                     in place"
                ),
                CallActionError::Timeout => format!(
                    "`{extension}` did not revert its changes outside Irori in time, so it was \
                     not removed. Removing it anyway leaves the remaining changes in place"
                ),
                CallActionError::Failed(why) => why,
            })
    }

    /// Whether removing this device has to unpair it: its protocol's manifest says `unpairs`.
    pub fn unpairs(&self, id: &DeviceId) -> bool {
        let Some((protocol, _)) = read(&self.0.home).device_key(id) else {
            return false;
        };
        read(&self.0.extensions)
            .iter()
            .any(|(extension, overview)| {
                extension.as_str() == protocol.as_str()
                    && overview.info.as_ref().is_some_and(|info| info.unpairs)
            })
    }

    /// Asks a device's protocol to take it off its network (`docs/specs/protocols.md` §5), for
    /// a device in the home or one only found. The protocol removes the device itself once the
    /// network has let it go. `force` drops it without the device agreeing, for one that
    /// doesn't answer.
    pub async fn unpair_device(&self, id: &DeviceId, force: bool) -> Result<(), CallActionError> {
        let (protocol, unique_id) = read(&self.0.home)
            .device_key(id)
            .ok_or_else(|| CallActionError::Failed(format!("there is no device `{id}`")))?;
        let extension = ExtensionId::try_from(protocol.as_str())
            .map_err(|e| CallActionError::Failed(e.to_string()))?;
        let asked = irori_protocol::host::incoming_unpair(unique_id, force);
        // Marked before asking: the protocol removes the device before it answers. Kept after
        // a timeout, because the network can still let it go late, and that's this person's
        // removal too.
        lock(&self.0.unpairing).insert(id.clone(), std::time::Instant::now() + UNPAIR_ASKED_FOR);
        let answer = self.ask(&extension, asked, UNPAIR_TIMEOUT).await;
        if matches!(
            answer,
            Err(CallActionError::Failed(_) | CallActionError::NotRunning(_))
        ) {
            lock(&self.0.unpairing).remove(id);
        }
        answer
    }

    /// Whether a person asked for this device to be unpaired lately, so its protocol removing
    /// it is theirs.
    fn unpair_asked(&self, id: &DeviceId) -> bool {
        let now = std::time::Instant::now();
        let mut unpairing = lock(&self.0.unpairing);
        unpairing.retain(|_, until| *until > now);
        unpairing.contains_key(id)
    }

    /// [`Self::unpair_asked`], for the removal the person asked for: the mark is used up, so the
    /// network dropping the device on its own after it's paired again keeps it as gone.
    fn unpair_answered(&self, id: &DeviceId) -> bool {
        let asked = self.unpair_asked(id);
        lock(&self.0.unpairing).remove(id);
        asked
    }

    /// Forgets an entity's history for good: a device kept as gone has been forgotten.
    pub fn forget_history(&self, entity: &EntityId) {
        let history = read(&self.0.history).clone();
        if let Some(history) = history {
            history.forget(entity);
        }
    }

    /// Lets go of the ids kept for entities that have been forgotten for good.
    pub fn release_kept(&self, entities: &[EntityId]) {
        write(&self.0.home).release_kept(entities);
    }

    /// Devices kept as gone, by id, as `gone.toml` says.
    pub fn gone_devices(&self) -> BTreeMap<DeviceId, irori_types::GoneDevice> {
        read(&self.0.home).settings().gone.clone()
    }

    /// A picture of what a camera sees now, or the one an image keeps, from its protocol
    /// (`docs/specs/protocols.md` §5.2).
    /// Checked before it's passed on: an image type a page can show and nothing bigger than
    /// [`irori_protocol::MAX_PICTURE`].
    pub async fn camera_picture(
        &self,
        entity_id: &EntityId,
    ) -> Result<irori_protocol::Picture, CallActionError> {
        if !matches!(entity_id.kind(), EntityKind::Camera | EntityKind::Image) {
            return Err(CallActionError::Failed(format!(
                "`{entity_id}` is not a camera or an image"
            )));
        }
        let (protocol, unique_id) = {
            let home = read(&self.0.home);
            let entity = home
                .entity(entity_id)
                .ok_or_else(|| CallActionError::Failed(format!("there is no `{entity_id}`")))?;
            (entity.protocol.clone(), entity.unique_id.clone())
        };
        let extension = ExtensionId::try_from(protocol.as_str())
            .map_err(|e| CallActionError::Failed(e.to_string()))?;
        let sender = read(&self.0.action_links)
            .get(&extension)
            .cloned()
            .ok_or_else(|| CallActionError::NotRunning(extension.clone()))?;
        let (incoming, result) = irori_protocol::host::incoming_picture(unique_id);
        let deadline = tokio::time::Instant::now() + PICTURE_TIMEOUT;
        match tokio::time::timeout_at(deadline, sender.send(incoming)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(CallActionError::NotRunning(extension)),
            Err(_) => return Err(CallActionError::Timeout),
        }
        let picture = match tokio::time::timeout_at(deadline, result).await {
            Err(_) => return Err(CallActionError::Timeout),
            Ok(Err(_)) => {
                return Err(CallActionError::Failed(
                    "the extension dropped the request without answering".into(),
                ));
            }
            Ok(Ok(answer)) => answer.map_err(CallActionError::Failed)?,
        };
        picture.check().map_err(CallActionError::Failed)?;
        Ok(picture)
    }

    /// Starts watching a camera live (`docs/specs/protocols.md` §5.3): its chunks arrive on the
    /// receiver, init segment first, until an end. Joins the stream already running for the
    /// same camera, quality and codecs, if there is one. Dropping the receiver stops watching.
    pub fn watch_live(
        &self,
        entity_id: &EntityId,
        quality: irori_types::LiveQuality,
        accepts: Vec<String>,
    ) -> Result<mpsc::Receiver<irori_protocol::LiveChunk>, CallActionError> {
        irori_protocol::live::check_accepts(&accepts).map_err(CallActionError::Failed)?;
        let accepts = irori_protocol::live::known_accepts(accepts);
        let (protocol, unique_id) = {
            let home = read(&self.0.home);
            let entity = home
                .entity(entity_id)
                .ok_or_else(|| CallActionError::Failed(format!("there is no `{entity_id}`")))?;
            let irori_types::Capabilities::Camera(camera) = &entity.capabilities else {
                return Err(CallActionError::Failed(format!(
                    "`{entity_id}` is not a camera"
                )));
            };
            if !camera.live {
                return Err(CallActionError::Failed(format!(
                    "`{entity_id}` does not support live video"
                )));
            }
            if !camera.qualities.contains(&quality) {
                return Err(CallActionError::Failed(format!(
                    "`{entity_id}` does not support {} quality",
                    quality.as_str()
                )));
            }
            (entity.protocol.clone(), entity.unique_id.clone())
        };
        let extension = ExtensionId::try_from(protocol.as_str())
            .map_err(|e| CallActionError::Failed(e.to_string()))?;
        let key = live::StreamKey::new(entity_id.clone(), quality, accepts);
        let accepts = key.accepts.clone();
        let (joined, chunks) = self.0.live.join(key);
        let live::Joined::Start(starting) = joined else {
            return Ok(chunks);
        };
        let Some(sender) = read(&self.0.action_links).get(&extension).cloned() else {
            starting.fail(format!("`{extension}` is not running"));
            return Ok(chunks);
        };
        let (incoming, from_protocol) =
            irori_protocol::host::incoming_live(unique_id, quality, accepts);
        tokio::spawn(async move {
            match tokio::time::timeout(PICTURE_TIMEOUT, sender.send(incoming)).await {
                Ok(Ok(())) => starting.run(from_protocol).await,
                Ok(Err(_)) => starting.fail(format!("`{extension}` is not running")),
                Err(_) => starting.fail(format!("`{extension}` is too busy to start the video")),
            }
        });
        Ok(chunks)
    }

    /// Starts talking through a camera (`docs/specs/protocols.md` §5.4): one person at a time
    /// per camera. The protocol's words (ready, then the end) arrive on the [`Talking`]; dropping
    /// it ends the talk.
    pub async fn talk(&self, entity_id: &EntityId) -> Result<Talking, TalkError> {
        let (protocol, unique_id) = {
            let home = read(&self.0.home);
            let entity = home
                .entity(entity_id)
                .ok_or_else(|| TalkError::Cant(format!("there is no `{entity_id}`")))?;
            let talks = matches!(
                &entity.capabilities,
                irori_types::Capabilities::Camera(camera) if camera.talk
            );
            if !talks {
                return Err(TalkError::Cant(format!(
                    "`{entity_id}` has no speaker to talk through"
                )));
            }
            (entity.protocol.clone(), entity.unique_id.clone())
        };
        let extension =
            ExtensionId::try_from(protocol.as_str()).map_err(|e| TalkError::Cant(e.to_string()))?;
        let slot = self.0.talking.take(entity_id).ok_or(TalkError::Busy)?;
        let sender = read(&self.0.action_links)
            .get(&extension)
            .cloned()
            .ok_or_else(|| TalkError::NotRunning(format!("`{extension}` is not running")))?;
        let (incoming, audio, words) = irori_protocol::host::incoming_talk(unique_id);
        match tokio::time::timeout(PICTURE_TIMEOUT, sender.send(incoming)).await {
            Ok(Ok(())) => Ok(Talking::new(audio, words, slot)),
            Ok(Err(_)) => Err(TalkError::NotRunning(format!(
                "`{extension}` is not running"
            ))),
            Err(_) => Err(TalkError::NotRunning(format!(
                "`{extension}` is too busy to start talking"
            ))),
        }
    }

    /// Whether an entity's protocol can lend history from before Irori recorded it: its
    /// manifest says `history` and it's running. Cheap, and false for every entity of a home
    /// without such a protocol.
    pub fn lends_history(&self, entity_id: &EntityId) -> bool {
        self.lender(entity_id).is_some()
    }

    /// The extension that would lend an entity's history, its name, and the entity's
    /// `unique_id` there. For an entity that took over from one that stepped aside, and whose
    /// own extension lends nothing, the one it took over from's: what a bridge kept from before
    /// Irori is the history of the device, whichever way Irori now reaches it.
    fn lender(&self, entity_id: &EntityId) -> Option<(ExtensionId, String, UniqueId)> {
        let (own, earlier) = {
            let home = read(&self.0.home);
            let own = home
                .entity(entity_id)
                .map(|entity| (entity.protocol.clone(), entity.unique_id.clone()));
            let earlier: Vec<(ProtocolId, UniqueId)> = home
                .settings()
                .handovers
                .iter()
                .flat_map(|(from, handover)| {
                    handover
                        .entities
                        .iter()
                        .filter(|(_, now)| *now == entity_id)
                        .filter_map(|(before, _)| {
                            Some((
                                home.found_protocol(from)?,
                                handover.unique_ids.get(before)?.clone(),
                            ))
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
            (own?, earlier)
        };
        std::iter::once(own)
            .chain(earlier)
            .find_map(|(protocol, unique_id)| self.lends(&protocol, unique_id))
    }

    /// Whether `protocol` lends history, by its name, with what it calls the entity.
    fn lends(
        &self,
        protocol: &ProtocolId,
        unique_id: UniqueId,
    ) -> Option<(ExtensionId, String, UniqueId)> {
        let extension = ExtensionId::try_from(protocol.as_str()).ok()?;
        let name = read(&self.0.extensions)
            .get(&extension)
            .and_then(|overview| overview.info.as_ref())
            .filter(|info| info.history)
            .map(|info| info.name.to_string())?;
        read(&self.0.action_links)
            .contains_key(&extension)
            .then_some(())?;
        Some((extension, name, unique_id))
    }

    /// Where Irori's own record of an entity begins, asked of the history source once it has
    /// one.
    fn own_began(&self, entity_id: &EntityId, hourly: bool) -> Option<Timestamp> {
        if let Some(at) = self.0.past.began(entity_id, hourly) {
            return Some(at);
        }
        let history = read(&self.0.history).clone()?;
        let at = history.began(entity_id, hourly)?;
        self.0.past.note_began(entity_id, hourly, at);
        Some(at)
    }

    /// An entity's changes from `since` up to where Irori's own record of it begins, read from
    /// the system its protocol bridges (`docs/specs/protocols.md` §5.7). `None` when its
    /// protocol can't lend history, Irori's record already covers `since`, the system kept
    /// nothing, or it didn't answer by `deadline`: past it, nothing more is asked, though an
    /// answer kept from before is still used. Never more than [`past::PAST_CHANGES_DAYS`] back,
    /// nor more than [`irori_protocol::history::MAX_PAST_CHANGES`] changes, the newest kept.
    /// Each is checked against the entity, as a report would be.
    pub async fn past_changes(
        &self,
        entity_id: &EntityId,
        since: Timestamp,
        deadline: tokio::time::Instant,
    ) -> Option<past::BorrowedChanges> {
        let (extension, from, unique_id) = self.lender(entity_id)?;
        let (since, until, open) =
            self.past_stretch(entity_id, since, false, past::PAST_CHANGES_DAYS)?;
        let (answer, fresh) = self
            .ask_past(
                &extension, entity_id, unique_id, since, until, false, deadline,
            )
            .await?;
        let entity = self.entity(entity_id)?;
        let protocol = entity.protocol.clone();
        let mut changes: Vec<irori_protocol::PastChange> = answer
            .changes
            .into_iter()
            .filter(|change| change.at >= since && change.at < until)
            .filter(|change| {
                change
                    .state
                    .as_ref()
                    .is_none_or(|state| entity.capabilities.fits(state).is_ok())
            })
            .collect();
        changes.sort_by_key(|change| change.at);
        let extra = changes
            .len()
            .saturating_sub(irori_protocol::history::MAX_PAST_CHANGES);
        changes.drain(..extra);
        // What's kept is what the core checked and cut, not what the extension sent.
        if fresh {
            self.0.past.put(
                entity_id,
                false,
                since,
                until,
                open,
                irori_protocol::Past {
                    changes: changes.clone(),
                    hours: Vec::new(),
                },
            );
        }
        let mut states: Vec<EntityState> = Vec::with_capacity(changes.len());
        for change in changes {
            let last_changed = match states.last() {
                Some(before)
                    if before.state == change.state
                        && before.availability == change.availability =>
                {
                    before.last_changed
                }
                _ => change.at,
            };
            states.push(EntityState {
                entity_id: entity_id.clone(),
                availability: change.availability,
                state: change.state,
                attributes: irori_types::Attributes::new(),
                last_changed,
                last_updated: change.at,
                last_reported: change.at,
                context: Context {
                    id: context_id::new_context_id(change.at),
                    parent_id: None,
                    origin: Origin::Device {
                        protocol: protocol.clone(),
                    },
                },
            });
        }
        (!states.is_empty()).then_some(past::BorrowedChanges {
            states,
            borrowed: past::Borrowed { from, until },
        })
    }

    /// Irori's own changes of an entity, `own` as its history source read them since `since`,
    /// with what the system its protocol bridges kept from before Irori recorded it, by
    /// [`Self::past_changes`]. Nothing is borrowed when `own_cut`, Irori's own were cut to the
    /// newest of them: the borrowed would end where Irori's record begins, and there would be
    /// a stretch between that and the oldest of `own` that neither covers.
    pub async fn with_past_changes(
        &self,
        entity_id: &EntityId,
        since: Timestamp,
        own: Vec<EntityState>,
        own_cut: bool,
        deadline: tokio::time::Instant,
    ) -> past::Joined {
        let past = if own_cut {
            None
        } else {
            self.past_changes(entity_id, since, deadline).await
        };
        match past {
            Some(past) => {
                let (states, cut) = past::join(past.states, own);
                past::Joined {
                    states,
                    borrowed: Some(past.borrowed),
                    cut,
                }
            }
            None => past::Joined {
                states: own,
                borrowed: None,
                cut: own_cut,
            },
        }
    }

    /// An entity's hourly summaries from `since` up to Irori's own first one, read from the
    /// system its protocol bridges. As [`Self::past_changes`], at most
    /// [`past::PAST_HOURS_DAYS`] back.
    pub async fn past_hours(
        &self,
        entity_id: &EntityId,
        since: Timestamp,
    ) -> Option<past::BorrowedHours> {
        let (extension, from, unique_id) = self.lender(entity_id)?;
        let (since, until, open) =
            self.past_stretch(entity_id, since, true, past::PAST_HOURS_DAYS)?;
        let deadline = tokio::time::Instant::now() + past::PAST_TIMEOUT;
        let (answer, fresh) = self
            .ask_past(
                &extension, entity_id, unique_id, since, until, true, deadline,
            )
            .await?;
        let mut hours: Vec<irori_protocol::PastHour> = answer
            .hours
            .into_iter()
            .filter(|hour| hour.start >= since && hour.start < until)
            .filter(|hour| {
                hour.value.is_finite()
                    && hour.min.is_none_or(f64::is_finite)
                    && hour.max.is_none_or(f64::is_finite)
            })
            .collect();
        hours.sort_by_key(|hour| hour.start);
        hours.dedup_by_key(|hour| hour.start);
        let extra = hours
            .len()
            .saturating_sub(irori_protocol::history::MAX_PAST_HOURS);
        hours.drain(..extra);
        if fresh {
            self.0.past.put(
                entity_id,
                true,
                since,
                until,
                open,
                irori_protocol::Past {
                    changes: Vec::new(),
                    hours: hours.clone(),
                },
            );
        }
        (!hours.is_empty()).then_some(past::BorrowedHours {
            hours,
            borrowed: past::Borrowed { from, until },
        })
    }

    /// The stretch to borrow: from `since`, no further back than `days`, up to where Irori's own
    /// record begins, or now. `None` when there's nothing before Irori's own.
    fn past_stretch(
        &self,
        entity_id: &EntityId,
        since: Timestamp,
        hourly: bool,
        days: i64,
    ) -> Option<(Timestamp, Timestamp, bool)> {
        let now = self.now();
        let began = self.own_began(entity_id, hourly);
        let until = began.map_or(now, |began| began.min(now));
        let earliest = Timestamp::from_jiff(
            until
                .as_jiff()
                .checked_sub(jiff::SignedDuration::from_hours(days * 24))
                .ok()?,
        );
        let since = since.max(earliest);
        (since < until).then_some((since, until, began.is_none()))
    }

    /// The answer for this stretch, and whether it's fresh from the extension rather than kept.
    /// Nothing is asked once `deadline` has passed.
    #[allow(clippy::too_many_arguments)]
    async fn ask_past(
        &self,
        extension: &ExtensionId,
        entity_id: &EntityId,
        unique_id: UniqueId,
        since: Timestamp,
        until: Timestamp,
        hourly: bool,
        deadline: tokio::time::Instant,
    ) -> Option<(irori_protocol::Past, bool)> {
        if let Some(kept) = self.0.past.get(entity_id, hourly, since, until) {
            return Some((kept, false));
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        // Taken in turn across the home: a page of many sensors, or a backtest of many
        // entities, doesn't become as many questions at once to the bridged system.
        let _turn = tokio::time::timeout_at(deadline, self.0.past.at_once.acquire())
            .await
            .ok()?
            .ok()?;
        // Someone else may have asked while this waited its turn.
        if let Some(kept) = self.0.past.get(entity_id, hourly, since, until) {
            return Some((kept, false));
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        let sender = read(&self.0.action_links).get(extension).cloned()?;
        let (incoming, result) = irori_protocol::host::incoming_history(irori_protocol::PastAsk {
            unique_id,
            since,
            until,
            hourly,
        });
        let answer = match tokio::time::timeout_at(deadline, sender.send(incoming)).await {
            Ok(Ok(())) => tokio::time::timeout_at(deadline, result).await,
            _ => return None,
        };
        match answer {
            Ok(Ok(Ok(past))) => Some((past, true)),
            Ok(Ok(Err(why))) => {
                tracing::debug!(%extension, %entity_id, why, "no history from before Irori");
                None
            }
            Ok(Err(_)) | Err(_) => {
                tracing::debug!(%extension, %entity_id, "no history from before Irori in time");
                None
            }
        }
    }

    async fn ask(
        &self,
        extension: &ExtensionId,
        (incoming, result): (
            IncomingAction,
            tokio::sync::oneshot::Receiver<Result<(), String>>,
        ),
        wait: Duration,
    ) -> Result<(), CallActionError> {
        let sender = read(&self.0.action_links)
            .get(extension)
            .cloned()
            .ok_or_else(|| CallActionError::NotRunning(extension.clone()))?;
        let deadline = tokio::time::Instant::now() + wait;
        let sent = tokio::time::timeout_at(deadline, sender.send(incoming)).await;
        if !matches!(sent, Ok(Ok(()))) {
            return Err(match sent {
                Err(_) => CallActionError::Timeout,
                _ => CallActionError::NotRunning(extension.clone()),
            });
        }
        match tokio::time::timeout_at(deadline, result).await {
            Err(_) => Err(CallActionError::Timeout),
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(why))) => Err(CallActionError::Failed(why)),
            Ok(Err(_)) => Err(CallActionError::Failed(
                "the extension dropped the call without answering".into(),
            )),
        }
    }

    fn forget_call(&self, protocol: &ProtocolId, context_id: &ContextId, entity_id: &EntityId) {
        let mut home = write(&self.0.home);
        home.forget_call(protocol, context_id);
        home.forget_command(entity_id);
    }

    fn stamp(&self) -> Stamp {
        let now = self.now();
        Stamp {
            now,
            context_id: context_id::new_context_id(now),
        }
    }

    fn publish(&self, events: Vec<Event>) {
        for event in events {
            if matches!(
                event,
                Event::DeviceAdded { .. }
                    | Event::DeviceUpdated { .. }
                    | Event::DeviceRemoved { .. }
                    | Event::EntityAdded { .. }
                    | Event::EntityUpdated { .. }
                    | Event::EntityRemoved { .. }
                    | Event::SettingsChanged
            ) {
                self.0.registry_revision.fetch_add(1, Ordering::SeqCst);
            }
            if let Event::StateChanged {
                entity_id,
                new_state,
                ..
            } = &event
                && entity_id.kind() == EntityKind::Update
            {
                let update = match &new_state.state {
                    Some(irori_types::State::Update(update)) => Some(update),
                    _ => None,
                };
                let ended = self
                    .installs()
                    .heard(entity_id, update, tokio::time::Instant::now());
                if let Some(protocol) = ended {
                    self.install_over(&protocol, entity_id);
                }
            }
            // History is told directly: a listener that falls behind the bus would miss the
            // event, and the entity's rows would outlive it.
            // Not for an entity whose history is kept: a handed-over device's, or one its
            // protocol took away on its own.
            if let Event::EntityRemoved { entity_id } = &event
                && !self.keeps_history(entity_id)
            {
                let history = read(&self.0.history).clone();
                if let Some(history) = history {
                    history.forget(entity_id);
                }
                self.0.past.forget(entity_id);
            }
            // No listeners is fine.
            let _ = self.0.events.send(event);
        }
    }

    /// Applies one change to the home and publishes what it caused.
    fn change(
        &self,
        f: impl FnOnce(&mut Home, &Stamp) -> Result<Vec<Event>, Rejected>,
    ) -> Result<(), Rejected> {
        let stamp = self.stamp();
        let events = f(&mut write(&self.0.home), &stamp)?;
        self.keep_known();
        self.publish(events);
        Ok(())
    }

    fn apply_op(
        &self,
        extension: &ExtensionId,
        protocol: &ProtocolId,
        kinds: &[EntityKind],
        op: Op,
    ) {
        let (result, reply) = match op {
            Op::DescribeDevice(device, reply) => (
                self.change(|home, stamp| {
                    let unique_id = device.unique_id.clone();
                    let events = home.describe_device(protocol, device)?;
                    home.heard_device(protocol, &unique_id, stamp.now);
                    Ok(events)
                }),
                reply,
            ),
            Op::DescribeEntity(entity, reply) => (
                self.change(|home, stamp| home.describe_entity(protocol, kinds, entity, stamp)),
                reply,
            ),
            Op::RemoveDevice(unique_id, reply) => {
                let device = home::device_id_for(protocol, &unique_id);
                let entities = self.device_entity_keys(&device).unwrap_or_default();
                let removed = if self.unpair_answered(&device) {
                    // A person asked: it goes for good, history and all.
                    self.change(|home, _| home.remove_device(protocol, &unique_id))
                        .map(|()| None)
                } else {
                    // Its protocol said so on its own: a network letting it go, a broker's
                    // discovery cleared by another tool. Nothing a person said about it is lost
                    // (`docs/specs/config.md` §3.2).
                    let mut gone = None;
                    self.change(|home, stamp| {
                        let (events, kept) =
                            home.remove_device_keeping(protocol, &unique_id, stamp.now)?;
                        gone = kept;
                        Ok(events)
                    })
                    .map(|()| gone)
                };
                let result = removed.map(|gone| {
                    // No listeners is fine.
                    let _ = self.0.retired.send(Retired {
                        device,
                        entities,
                        gone,
                    });
                });
                (result, reply)
            }
            // An entity its protocol takes away keeps its history and its id until it's back,
            // unless a person is unpairing its device: a protocol may drop the entities first.
            Op::RemoveEntity(unique_id, reply) => {
                let unpairing = read(&self.0.home)
                    .entity_device(protocol, &unique_id)
                    .is_some_and(|device| self.unpair_asked(&device));
                let result = if unpairing {
                    self.change(|home, _| home.remove_entity(protocol, &unique_id))
                } else {
                    self.change(|home, _| home.remove_entity_keeping(protocol, &unique_id))
                };
                (result, reply)
            }
            Op::SetAvailability(target, availability, reply) => (
                self.change(|home, stamp| {
                    home.set_availability(protocol, target, availability, stamp)
                }),
                reply,
            ),
            Op::RecordHours(unique_id, hours, reply) => {
                let result = self.record_hours(protocol, &unique_id, hours);
                (result, reply)
            }
            Op::Load(key, reply) => {
                let _ = reply.send(self.load(extension, &key));
                return;
            }
            Op::Store(key, value, reply) => (self.store(extension, &key, value.as_ref()), reply),
            Op::SetWaiting(waiting) => {
                self.set_waiting(extension, waiting);
                return;
            }
            Op::SetUnmodeled(unmodeled) => {
                self.set_unmodeled(extension, unmodeled);
                return;
            }
            Op::SuggestLayout(layout) => {
                self.set_layout(extension, layout);
                return;
            }
            Op::SetNetworks(networks) => {
                match irori_types::Network::validate_all(&networks) {
                    Ok(()) => self.set_networks(extension, networks),
                    Err(why) => tracing::warn!(%extension, %why, "refused its network map"),
                }
                return;
            }
            Op::SetAvailableActions(actions) => {
                self.set_available_actions(extension, actions);
                return;
            }
            Op::SetActionOpen(action, remaining) => {
                self.set_action_open(extension, &action, remaining);
                return;
            }
            Op::SetHealth(health) => {
                self.set_status(
                    extension,
                    match health {
                        irori_protocol::Health::Running => ExtensionStatus::Running,
                        irori_protocol::Health::Degraded(reason) => {
                            ExtensionStatus::Degraded { reason }
                        }
                    },
                );
                return;
            }
        };
        if let Err(rejected) = &result {
            tracing::warn!(%extension, %rejected, "rejected an operation from a protocol");
        }
        let _ = reply.send(result);
    }

    /// Validates and records authoritative hourly summaries pushed by `protocol` for `unique_id`.
    fn record_hours(
        &self,
        protocol: &ProtocolId,
        unique_id: &UniqueId,
        hours: Vec<irori_protocol::PastHour>,
    ) -> Result<(), Rejected> {
        if hours.len() > irori_protocol::history::MAX_PAST_HOURS {
            return Err(Rejected(format!(
                "hourly readings for `{unique_id}`: at most {} hours per call, got {}",
                irori_protocol::history::MAX_PAST_HOURS,
                hours.len()
            )));
        }
        for hour in &hours {
            if !hour.value.is_finite()
                || !hour.min.is_none_or(f64::is_finite)
                || !hour.max.is_none_or(f64::is_finite)
            {
                return Err(Rejected(format!(
                    "hourly readings for `{unique_id}`: values must be finite numbers"
                )));
            }
        }
        let target = read(&self.0.home).entity_for_hours(protocol, unique_id)?;
        let Some((entity_id, class)) = target else {
            return Ok(());
        };
        if hours.is_empty() {
            return Ok(());
        }
        let history = read(&self.0.history).clone();
        if let Some(history) = history {
            history.record_hours(&entity_id, class, hours);
        }
        Ok(())
    }

    fn apply_reports(
        &self,
        extension: &ExtensionId,
        protocol: &ProtocolId,
        reports: Vec<StateReport>,
        dropped: u64,
    ) {
        if dropped > 0 {
            tracing::warn!(
                %extension,
                dropped,
                "dropped state reports: too many entities were waiting for the core"
            );
        }
        let mut rejected_count = 0;
        for report in reports {
            if let Err(rejected) =
                self.change(|home, stamp| home.report_state(protocol, report, stamp))
            {
                tracing::warn!(%extension, %rejected, "rejected a state report");
                rejected_count += 1;
            }
        }
        self.store_skips();
        if dropped > 0 {
            let now = self.now();
            self.fell_behind(behind::Lost::Reports, dropped, now, now);
        }
        if (dropped > 0 || rejected_count > 0)
            && let Some(overview) = write(&self.0.extensions).get_mut(extension)
        {
            overview.dropped_reports += dropped;
            overview.rejected_reports += rejected_count;
        }
    }

    fn mark_unavailable(&self, protocol: &ProtocolId) {
        let stamp = self.stamp();
        let events = write(&self.0.home).mark_unavailable(protocol, &stamp);
        self.publish(events);
    }

    /// Removes every device this protocol brought in, including ignored ones.
    pub fn remove_protocol(&self, protocol: &ProtocolId) {
        let mut events = write(&self.0.home).remove_protocol(protocol);
        self.keep_known();
        if self.installs().forget(protocol) {
            events.push(Event::InstallsChanged);
        }
        self.publish(events);
    }

    /// Removes a device from the home: out of the registry, and back among what its protocol has
    /// found, so "+ Add device" lists it again straight away (`docs/specs/config.md` §3.2).
    pub fn forget_device(&self, id: &DeviceId) -> Result<(), Rejected> {
        self.change(|home, _| home.forget_device(id))
    }

    /// The entities a device keeps — in the home, or remembered for a found one — as protocol
    /// and unique id pairs, the two fields an `entities.toml` key is made of.
    /// Whose a device is and what that protocol calls it, in the home or only found.
    pub fn device_key(&self, id: &DeviceId) -> Option<(ProtocolId, UniqueId)> {
        read(&self.0.home).device_key(id)
    }

    pub fn device_entity_keys(&self, id: &DeviceId) -> Option<Vec<(ProtocolId, UniqueId)>> {
        read(&self.0.home).device_entity_keys(id)
    }

    /// Forgets an extension's overview so it no longer appears as installed.
    pub fn forget_extension(&self, extension: &ExtensionId) {
        write(&self.0.extensions).remove(extension);
    }

    /// Drops the protocol's private stored values (pairing keys, helper states, …).
    pub fn clear_extension_storage(&self, extension: &ExtensionId) {
        let _ = read(&self.0.storage).clear(extension);
    }

    fn link(&self, protocol: &ProtocolId, calls: mpsc::Sender<IncomingCall>) {
        write(&self.0.links).insert(protocol.clone(), calls);
    }

    fn unlink(&self, protocol: &ProtocolId) {
        write(&self.0.links).remove(protocol);
    }

    fn link_action(&self, extension: &ExtensionId, actions: mpsc::Sender<IncomingAction>) {
        write(&self.0.action_links).insert(extension.clone(), actions);
    }

    fn link_app(&self, extension: &ExtensionId, calls: mpsc::Sender<AppCall>) {
        write(&self.0.app_links).insert(extension.clone(), calls);
    }

    fn unlink_app(&self, extension: &ExtensionId) {
        write(&self.0.app_links).remove(extension);
    }

    fn unlink_action(&self, extension: &ExtensionId) {
        write(&self.0.action_links).remove(extension);
        // A stopped protocol's open window is out of date, like its available actions.
        write(&self.0.action_windows).remove(extension);
    }

    /// Records what an extension is, before it starts. Called once per extension by the host.
    pub(crate) fn describe_extension(&self, extension: &ExtensionId, info: ExtensionInfo) {
        let mut extensions = write(&self.0.extensions);
        match extensions.get_mut(extension) {
            Some(overview) => overview.info = Some(info),
            None => {
                extensions.insert(
                    extension.clone(),
                    ExtensionOverview {
                        info: Some(info),
                        status: ExtensionStatus::Starting,
                        rejected_reports: 0,
                        dropped_reports: 0,
                        waiting: Vec::new(),
                        unmodeled: Vec::new(),
                        suggested_layout: None,
                        available_actions: Vec::new(),
                        open_actions: BTreeMap::new(),
                        starts: 0,
                    },
                );
            }
        }
    }

    /// Replaces what an extension says is waiting. A change is published as a status change, so
    /// anything watching extensions sees it the same way.
    ///
    /// A `SecretRequest` with an empty path (or an empty key in it) has its secret dropped: the
    /// UI would otherwise ask for a secret that [`irori_types::ExtensionSettings::set`] refuses.
    pub(crate) fn set_waiting(&self, extension: &ExtensionId, waiting: Vec<Waiting>) {
        let waiting = sanitize_waiting(extension, waiting);
        let status = {
            let mut extensions = write(&self.0.extensions);
            let Some(overview) = extensions.get_mut(extension) else {
                return;
            };
            if overview.waiting == waiting {
                return;
            }
            overview.waiting = waiting;
            overview.status.clone()
        };
        self.publish(vec![Event::ExtensionStatusChanged {
            extension_id: extension.clone(),
            status,
        }]);
    }

    /// Replaces what an extension says it found and Irori has no kind for. Like waiting, a
    /// change is published as a status change.
    pub(crate) fn set_unmodeled(
        &self,
        extension: &ExtensionId,
        unmodeled: Vec<irori_types::Unmodeled>,
    ) {
        let status = {
            let mut extensions = write(&self.0.extensions);
            let Some(overview) = extensions.get_mut(extension) else {
                return;
            };
            if overview.unmodeled == unmodeled {
                return;
            }
            overview.unmodeled = unmodeled;
            overview.status.clone()
        };
        self.publish(vec![Event::ExtensionStatusChanged {
            extension_id: extension.clone(),
            status,
        }]);
    }

    /// Keeps the floors and rooms an extension proposes, replacing what it proposed before. A
    /// name said twice is kept once; an empty proposal withdraws it. Published as a status
    /// change, like `waiting`, so the owner's page shows it.
    pub(crate) fn set_layout(&self, extension: &ExtensionId, layout: irori_types::SuggestedLayout) {
        let layout = Some(layout.tidied()).filter(|layout| !layout.is_empty());
        let status = {
            let mut extensions = write(&self.0.extensions);
            let Some(overview) = extensions.get_mut(extension) else {
                return;
            };
            if overview.suggested_layout == layout {
                return;
            }
            overview.suggested_layout = layout;
            overview.status.clone()
        };
        self.publish(vec![Event::ExtensionStatusChanged {
            extension_id: extension.clone(),
            status,
        }]);
    }

    /// Keeps the maps an extension last drew of its networks; an empty list forgets them, as
    /// when it stops. Not published: a map changes far more often than anything else on the
    /// page, and only the network map asks for it, while it's showing.
    pub(crate) fn set_networks(
        &self,
        extension: &ExtensionId,
        networks: Vec<irori_types::Network>,
    ) {
        let mut all = write(&self.0.networks);
        if networks.is_empty() {
            all.remove(extension);
        } else {
            all.insert(extension.clone(), networks);
        }
    }

    /// Every running extension's networks, by extension, in the order of their ids.
    pub fn networks(&self) -> Vec<(ExtensionId, Vec<irori_types::Network>)> {
        let mut all: Vec<_> = read(&self.0.networks)
            .iter()
            .map(|(extension, networks)| (extension.clone(), networks.clone()))
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    /// Records that one of an extension's actions is open for `remaining` more, or closed.
    /// `None` for the action closes every one of the extension's, for when it stops.
    pub(crate) fn set_action_open(
        &self,
        extension: &ExtensionId,
        action: &str,
        remaining: Option<Duration>,
    ) {
        {
            let mut windows = write(&self.0.action_windows);
            match remaining.filter(|left| !left.is_zero()) {
                Some(left) => {
                    windows
                        .entry(extension.clone())
                        .or_default()
                        .insert(action.to_owned(), std::time::Instant::now() + left);
                }
                None => {
                    let had = windows
                        .get_mut(extension)
                        .is_some_and(|open| open.remove(action).is_some());
                    if !had {
                        return;
                    }
                }
            }
        }
        // Said like a status change, which is what tells the page to read the extension again.
        let Some(status) = read(&self.0.extensions)
            .get(extension)
            .map(|overview| overview.status.clone())
        else {
            return;
        };
        self.publish(vec![Event::ExtensionStatusChanged {
            extension_id: extension.clone(),
            status,
        }]);
    }

    /// Replaces which of an extension's declared actions are usable right now.
    pub(crate) fn set_available_actions(&self, extension: &ExtensionId, actions: Vec<String>) {
        let status = {
            let mut extensions = write(&self.0.extensions);
            let Some(overview) = extensions.get_mut(extension) else {
                return;
            };
            if overview.available_actions == actions {
                return;
            }
            overview.available_actions = actions;
            overview.status.clone()
        };
        self.publish(vec![Event::ExtensionStatusChanged {
            extension_id: extension.clone(),
            status,
        }]);
    }

    fn set_status(&self, extension: &ExtensionId, status: ExtensionStatus) {
        let changed = {
            let mut extensions = write(&self.0.extensions);
            match extensions.get_mut(extension) {
                Some(overview) => {
                    // Every start counts, even one straight after another.
                    let starting = status == ExtensionStatus::Starting;
                    if starting {
                        overview.starts += 1;
                    }
                    if overview.status == status {
                        starting
                    } else {
                        overview.status = status.clone();
                        true
                    }
                }
                None => {
                    extensions.insert(
                        extension.clone(),
                        ExtensionOverview {
                            info: None,
                            status: status.clone(),
                            rejected_reports: 0,
                            dropped_reports: 0,
                            waiting: Vec::new(),
                            unmodeled: Vec::new(),
                            suggested_layout: None,
                            available_actions: Vec::new(),
                            open_actions: BTreeMap::new(),
                            starts: u64::from(status == ExtensionStatus::Starting),
                        },
                    );
                    true
                }
            }
        };
        if changed {
            self.publish(vec![Event::ExtensionStatusChanged {
                extension_id: extension.clone(),
                status,
            }]);
        }
    }

    /// Keeps one line an extension wrote to its own stderr, dropping the oldest once
    /// [`LOG_LINES_KEPT`] are held.
    pub fn log_line(&self, extension: &ExtensionId, line: &str) {
        let line = without_colour(line.trim_end());
        if line.is_empty() {
            return;
        }
        let mut line = line;
        if line.len() > LOG_LINE_MAX {
            line.truncate(
                (0..=LOG_LINE_MAX)
                    .rev()
                    .find(|at| line.is_char_boundary(*at))
                    .unwrap_or(0),
            );
            line.push('…');
        }
        let mut logs = write(&self.0.logs);
        let kept = logs.entry(extension.clone()).or_default();
        if kept.len() >= LOG_LINES_KEPT {
            kept.pop_front();
        }
        kept.push_back(line);
    }

    /// What an extension has said for itself lately, oldest first. Empty for one that has said
    /// nothing, and for a built-in, which has no process of its own to write anywhere.
    pub fn log(&self, extension: &ExtensionId) -> Vec<String> {
        read(&self.0.logs)
            .get(extension)
            .map(|kept| kept.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The last thing an extension said that was worth saying, for a failure that would
    /// otherwise read only as an exit status. `None` when it said nothing at all.
    ///
    /// Not simply the final line: a dying process often prints its actual complaint and then goes
    /// on logging routine things while it unwinds — a broker noticing the connection drop, say.
    /// Lines an extension itself marked `INFO`, `DEBUG` or `TRACE` are skipped in favour of the
    /// last one it didn't, which is either an error it logged or something it wrote straight to
    /// stderr on its way out. If everything it said was routine, the last line stands: an
    /// unhelpful reason still beats none.
    pub fn last_words(&self, extension: &ExtensionId) -> Option<String> {
        let logs = read(&self.0.logs);
        let kept = logs.get(extension)?;
        kept.iter()
            .rev()
            .find(|line| !is_routine(line))
            .or_else(|| kept.back())
            .cloned()
    }

    /// Forgets what an extension said — on uninstall, so a reinstall doesn't inherit the last
    /// install's complaints.
    pub fn forget_log(&self, extension: &ExtensionId) {
        write(&self.0.logs).remove(extension);
    }
}

fn sanitize_waiting(extension: &ExtensionId, waiting: Vec<Waiting>) -> Vec<Waiting> {
    waiting
        .into_iter()
        .map(|mut item| {
            if let Some(secret) = &item.secret
                && let Err(why) = secret.validate()
            {
                tracing::warn!(
                    %extension,
                    unique_id = %item.unique_id,
                    reason = %why,
                    "dropping secret request the UI could not answer"
                );
                item.secret = None;
            }
            item
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a list of rooms holds is worked out once and kept, and a change to the home or to
    /// what was said about it makes the next answer new.
    #[test]
    fn a_reach_follows_the_home_it_is_asked_of() {
        let core = Core::new(Arc::new(SystemClock));
        let study = AreaId::try_from("study").expect("valid");
        let rooms = std::slice::from_ref(&study);
        assert!(core.reach_for(None).is_whole());
        assert!(
            !core.reach_for(Some(rooms)).sees_area(&study),
            "no such room yet"
        );
        core.apply_settings(Settings {
            areas: vec![Area {
                id: study.clone(),
                name: Name::try_from("Study").expect("valid"),
                floor_id: None,
            }],
            ..Settings::default()
        });
        assert!(core.reach_for(Some(rooms)).sees_area(&study));
        assert!(
            core.reach_for(Some(rooms)).sees_area(&study),
            "asked again, the same"
        );
        core.apply_settings(Settings::default());
        assert!(!core.reach_for(Some(rooms)).sees_area(&study));
    }

    /// Whatever ends a call before it's delivered (an error, a timeout, or the caller walking
    /// away mid-send), the recorded context must not stay valid for `caused_by`.
    #[test]
    fn an_undelivered_call_is_forgotten() {
        let core = Core::new(Arc::new(SystemClock));
        let protocol = ProtocolId::try_from("demo").expect("valid");
        let context_id = context_id::new_context_id(core.now());
        let record = || {
            write(&core.0.home).record_call(&protocol, context_id.clone(), core.now());
            assert!(read(&core.0.home).knows_call(&protocol, &context_id));
        };
        let guard = |delivered| Delivery {
            core: &core,
            protocol: protocol.clone(),
            context_id: context_id.clone(),
            entity_id: EntityId::try_from("light.lamp").expect("valid"),
            delivered,
        };

        record();
        drop(guard(false));
        assert!(!read(&core.0.home).knows_call(&protocol, &context_id));

        record();
        drop(guard(true));
        assert!(read(&core.0.home).knows_call(&protocol, &context_id));
    }
}
