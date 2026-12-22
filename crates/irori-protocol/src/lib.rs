//! The protocol SDK: what a built-in protocol implements, and the handle it uses to talk
//! to the core. See `docs/specs/protocols.md`.
//!
//! A protocol implements [`Protocol`]. The core starts it with its settings and an
//! [`ProtocolContext`], which offers exactly the operations of the contract: describe devices
//! and entities, report state and availability, set health, and handle service calls.
//!
//! The other end of the context lives in the core ([`host`]); protocols never see it.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use irori_types::{
    Availability, DeviceDescription, EntityDescription, ExtensionManifest, ServiceCall,
    StateReport, UniqueId, Unmodeled, Waiting,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use tokio::sync::{Notify, mpsc, oneshot, watch};

pub use irori_types as types;

pub mod engine;
pub mod history;
pub mod home;
pub mod live;
mod process;
pub mod talk;
pub use bytes::Bytes;
pub use history::{IncomingHistory, Past, PastAsk, PastChange, PastHour};
pub use live::{IncomingLive, LiveChunk, LiveClosed, LiveFeed, Sent};
pub use process::{
    ExtProcess, FromExt, MAX_LINE, ProcessGroup, ToExt, WireCommand, schemas, serve, spawn,
};
pub use talk::{IncomingTalk, TalkLine, TalkWord};

/// A built-in protocol.
///
/// ```ignore
/// impl Protocol for Demo {
///     type Config = Config;
///     const MANIFEST: &'static str = include_str!("../irori-extension.toml");
///
///     async fn run(config: Config, ctx: ProtocolContext) -> Result<(), ProtocolError> {
///         describe_devices(&ctx).await?;
///         // … handle `ctx.next_call()` until it returns `None`
///         Ok(())
///     }
/// }
/// ```
pub trait Protocol: Send + 'static {
    /// Its settings. The core deserializes them before starting it; the config schema shown to
    /// people is generated from this type.
    type Config: DeserializeOwned + JsonSchema + Send + 'static;

    /// The extension manifest, usually `include_str!("../irori-extension.toml")`.
    const MANIFEST: &'static str;

    /// The icon the manifest names (`icon = "icon.svg"`), usually `Some(include_str!("../icon.svg"))`.
    /// A built-in has no package directory to read it from at runtime, so it carries the file.
    const ICON: Option<&'static str> = None;

    /// Runs until told to stop ([`ProtocolContext::next_call`] returns `None`). Returning an
    /// error, returning without being told to stop, or panicking marks it failed, and the core
    /// starts it again after a delay.
    fn run(
        config: Self::Config,
        ctx: ProtocolContext,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send;
}

/// The most a stored value may take, as JSON (spec §5). Small on purpose: this is for pairing
/// keys and remembered switches, not history, which the recorder keeps.
pub const MAX_STORED_VALUE: usize = 64 * 1024;

/// Where each protocol's small private values live (spec §5). The core holds one and checks
/// the limits; the binary backs it with the database, and tests use [`MemoryStorage`].
pub trait Storage: Send + Sync + fmt::Debug {
    fn load(
        &self,
        extension: &irori_types::ExtensionId,
        key: &str,
    ) -> Result<Option<serde_json::Value>, String>;

    /// `None` forgets the key.
    fn store(
        &self,
        extension: &irori_types::ExtensionId,
        key: &str,
        value: Option<&serde_json::Value>,
    ) -> Result<(), String>;

    /// Forgets every stored value for this extension (uninstall).
    fn clear(&self, extension: &irori_types::ExtensionId) -> Result<(), String>;

    /// Every key this extension has stored that starts with `prefix`, in order. A storage that
    /// can't list says so rather than answering that there are none.
    fn keys(
        &self,
        extension: &irori_types::ExtensionId,
        prefix: &str,
    ) -> Result<Vec<String>, String> {
        let _ = (extension, prefix);
        Err("this storage can't list its keys".into())
    }

    /// Several [`Storage::store`]s at once. A storage that can should write them together:
    /// the core keeps hundreds of these at the first start after an upgrade.
    fn store_many(
        &self,
        extension: &irori_types::ExtensionId,
        values: &[(String, Option<serde_json::Value>)],
    ) -> Result<(), String> {
        values
            .iter()
            .try_for_each(|(key, value)| self.store(extension, key, value.as_ref()))
    }
}

/// Storage that lasts as long as the process. For tests, and for a core nobody gave a database.
#[derive(Debug, Default)]
pub struct MemoryStorage(Mutex<BTreeMap<(irori_types::ExtensionId, String), serde_json::Value>>);

impl Storage for MemoryStorage {
    fn load(
        &self,
        extension: &irori_types::ExtensionId,
        key: &str,
    ) -> Result<Option<serde_json::Value>, String> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(extension.clone(), key.to_owned()))
            .cloned())
    }

    fn store(
        &self,
        extension: &irori_types::ExtensionId,
        key: &str,
        value: Option<&serde_json::Value>,
    ) -> Result<(), String> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (extension.clone(), key.to_owned());
        match value {
            Some(value) => all.insert(key, value.clone()),
            None => all.remove(&key),
        };
        Ok(())
    }

    fn clear(&self, extension: &irori_types::ExtensionId) -> Result<(), String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(id, _), _| id != extension);
        Ok(())
    }

    fn keys(
        &self,
        extension: &irori_types::ExtensionId,
        prefix: &str,
    ) -> Result<Vec<String>, String> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .filter(|(id, key)| id == extension && key.starts_with(prefix))
            .map(|(_, key)| key.clone())
            .collect())
    }
}

/// Settings for a protocol that has none. Accepts only an empty table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoSettings {}

/// Why a protocol stopped working. Shown to people, so say what went wrong in their terms.
pub struct ProtocolError(String);

impl ProtocolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// Any error converts, so `?` works in [`Protocol::run`].
impl<E: std::error::Error> From<E> for ProtocolError {
    fn from(error: E) -> Self {
        Self(error.to_string())
    }
}

/// The core refused an operation, e.g. an entity of a kind the manifest doesn't declare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected(pub String);

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

/// What the protocol says about itself (spec §6.5).
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Running,
    /// Working, with a problem worth showing, e.g. "2 of 5 devices unreachable".
    Degraded(String),
}

/// Which entities a change of availability applies to (spec §6.4).
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AvailabilityTarget {
    /// Every entity of this device.
    Device(UniqueId),
    Entities(Vec<UniqueId>),
}

/// A failed service call, as the protocol reports it (spec §7.3).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServiceError {
    pub code: ServiceErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceErrorCode {
    /// The device can't be reached right now.
    Unavailable,
    /// The device or service refused or failed.
    Failed,
}

impl ServiceError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            code: ServiceErrorCode::Unavailable,
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            code: ServiceErrorCode::Failed,
            message: message.into(),
        }
    }
}

/// A service call waiting for its result. Reply exactly once; dropping it without replying
/// reports a failure.
#[derive(Debug)]
pub struct IncomingCall {
    pub call: ServiceCall,
    reply: oneshot::Sender<Result<(), ServiceError>>,
}

impl IncomingCall {
    /// Replies once the device accepted the command. The new state comes as a state report,
    /// with `caused_by` set to `self.call.context.id`.
    pub fn reply(self, result: Result<(), ServiceError>) {
        // The core may have given up waiting (timeout); nothing to do then.
        let _ = self.reply.send(result);
    }
}

/// A picture from a camera, as its protocol sends it (`docs/specs/protocols.md` §5.2).
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    /// One of [`PICTURE_TYPES`].
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Picture({}, {} bytes)",
            self.content_type,
            self.bytes.len()
        )
    }
}

/// The most a picture may be. Pictures cross the extension pipe as text, a third bigger again.
pub const MAX_PICTURE: usize = 2 * 1024 * 1024;

/// What a picture may be. A page shows it as an image, so nothing that runs.
pub const PICTURE_TYPES: &[&str] = &["image/jpeg", "image/png", "image/webp", "image/svg+xml"];

impl Picture {
    /// Whether the core passes it on: a type it knows, no bigger than [`MAX_PICTURE`].
    pub fn check(&self) -> Result<(), String> {
        if !PICTURE_TYPES.contains(&self.content_type.as_str()) {
            return Err(format!(
                "a picture is one of {}, not {}",
                PICTURE_TYPES.join(", "),
                self.content_type
            ));
        }
        if self.bytes.is_empty() || self.bytes.len() > MAX_PICTURE {
            return Err(format!(
                "a picture is up to {MAX_PICTURE} bytes, and this one is {}",
                self.bytes.len()
            ));
        }
        Ok(())
    }
}

/// Where an action's answer goes: an action's or an unpair's says only whether it worked, a
/// picture's carries the picture.
#[derive(Debug)]
enum ActionReply {
    Done(oneshot::Sender<Result<(), String>>),
    Picture(oneshot::Sender<Result<Picture, String>>),
    History(oneshot::Sender<Result<Past, String>>),
    Answer(oneshot::Sender<Result<serde_json::Value, String>>),
}

/// What a person filled in for an action with ways: which way, and its fields by id. Empty for a
/// plain button.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filled {
    pub way: Option<String>,
    pub fields: BTreeMap<String, String>,
}

/// A UI-triggered action waiting for its result (`docs/specs/protocols.md` §5, the manifest's
/// `contributes.protocol.actions`). Reply exactly once; dropping it without replying reports a
/// failure.
#[derive(Debug)]
pub struct IncomingAction {
    pub action_id: String,
    /// Asked to end early an action it said is open (`set_action_open`): close the window
    /// rather than open it.
    pub stop: bool,
    /// Which of the action's ways the person picked (its manifest's `ways`), e.g. `new`.
    /// `None` for a plain button.
    pub way: Option<String>,
    /// What the person typed into that way's fields, by field id: `code`, say. Every field the
    /// way declares is here, trimmed and not empty; nothing else is.
    pub fields: BTreeMap<String, String>,
    /// Set when this isn't an action at all but an unpair, which travels the same way.
    /// [`ProtocolContext::next`] hands those out as [`Incoming::Unpair`].
    unpair: Option<(UniqueId, bool)>,
    /// Set when it's a page asking a camera for a picture, which travels the same way too.
    /// [`ProtocolContext::next`] hands those out as [`Incoming::Picture`].
    picture: Option<UniqueId>,
    /// Set when it's a page asking to watch a camera live, which travels the same way too.
    /// [`ProtocolContext::next`] hands those out as [`Incoming::Live`].
    live: Option<IncomingLive>,
    /// Set when it's a page asking to talk through a camera, which travels the same way too.
    /// [`ProtocolContext::next`] hands those out as [`Incoming::Talk`].
    talk: Option<IncomingTalk>,
    /// Set when it's the core asking for history from before Irori recorded an entity, which
    /// travels the same way too. [`ProtocolContext::next`] hands those out as
    /// [`Incoming::History`].
    history: Option<Box<PastAsk>>,
    /// Set when it's another extension asking this one something its manifest says it answers
    /// (`answers`), which travels the same way too. [`ProtocolContext::next`] hands those out
    /// as [`Incoming::Ask`].
    ask: Option<Question>,
    /// Set when the core is about to remove this extension and its manifest says it tidies up
    /// first (`tidies_up`). [`ProtocolContext::next`] hands those out as [`Incoming::Removing`].
    removing: bool,
    reply: ActionReply,
}

/// What another extension asked: a method and its parameters, and who asked.
#[derive(Debug, Clone)]
struct Question {
    from: String,
    method: String,
    params: serde_json::Value,
}

impl IncomingAction {
    /// What was typed into one of the way's fields.
    pub fn field(&self, id: &str) -> Option<&str> {
        self.fields.get(id).map(String::as_str)
    }

    pub fn reply(self, result: Result<(), String>) {
        match self.reply {
            ActionReply::Done(reply) => {
                let _ = reply.send(result);
            }
            ActionReply::Picture(reply) => {
                let _ = reply.send(result.and_then(|()| Err("it sent no picture".to_owned())));
            }
            ActionReply::History(reply) => {
                let _ = reply.send(result.and_then(|()| Err("it sent no history".to_owned())));
            }
            ActionReply::Answer(reply) => {
                let _ = reply.send(result.map(|()| serde_json::Value::Null));
            }
        }
    }

    /// Answers a question from another extension; for the host, which reads the answer off the
    /// pipe.
    pub fn reply_answer(self, result: Result<serde_json::Value, String>) {
        match self.reply {
            ActionReply::Answer(reply) => {
                let _ = reply.send(result);
            }
            ActionReply::Done(reply) => {
                let _ = reply.send(result.map(|_| ()));
            }
            ActionReply::Picture(reply) => {
                let _ = reply.send(result.and_then(|_| Err("it sent no picture".to_owned())));
            }
            ActionReply::History(reply) => {
                let _ = reply.send(result.and_then(|_| Err("it sent an answer".to_owned())));
            }
        }
    }

    /// The question, if that's what this is: who asked, the method and its parameters. For the
    /// host, which sends it as an `app_request`.
    pub fn asking(&self) -> Option<(&str, &str, &serde_json::Value)> {
        self.ask
            .as_ref()
            .map(|q| (q.from.as_str(), q.method.as_str(), &q.params))
    }

    /// Answers a picture request; for the host, which reads the answer off the pipe.
    pub fn reply_picture(self, result: Result<Picture, String>) {
        match self.reply {
            ActionReply::Picture(reply) => {
                let _ = reply.send(result);
            }
            ActionReply::Done(reply) => {
                let _ = reply.send(result.map(|_| ()));
            }
            ActionReply::History(reply) => {
                let _ = reply.send(result.and_then(|_| Err("it sent a picture".to_owned())));
            }
            ActionReply::Answer(reply) => {
                let _ = reply.send(result.and_then(|_| Err("it sent a picture".to_owned())));
            }
        }
    }

    /// Answers a history request; for the host, which reads the answer off the pipe.
    pub fn reply_history(self, result: Result<Past, String>) {
        match self.reply {
            ActionReply::History(reply) => {
                let _ = reply.send(result);
            }
            ActionReply::Done(reply) => {
                let _ = reply.send(result.map(|_| ()));
            }
            ActionReply::Picture(reply) => {
                let _ = reply.send(result.and_then(|_| Err("it sent history".to_owned())));
            }
            ActionReply::Answer(reply) => {
                let _ = reply.send(result.and_then(|_| Err("it sent history".to_owned())));
            }
        }
    }

    /// The history wanted, if that's what this is. For the host.
    pub fn remembering(&self) -> Option<&PastAsk> {
        self.history.as_deref()
    }

    /// Whether it's the core saying the extension is about to be removed. For the host.
    pub fn removing(&self) -> bool {
        self.removing
    }

    /// The device to unpair and whether to force it, if that's what this is. For the host,
    /// which sends the two differently.
    pub fn unpairing(&self) -> Option<(&UniqueId, bool)> {
        self.unpair.as_ref().map(|(device, force)| (device, *force))
    }

    /// The camera a picture is wanted from, if that's what this is. For the host.
    pub fn picturing(&self) -> Option<&UniqueId> {
        self.picture.as_ref()
    }

    /// The live stream wanted, if that's what this is. For the host.
    pub fn living(&self) -> Option<&IncomingLive> {
        self.live.as_ref()
    }

    /// Takes the live stream out, if that's what this is: the host keeps its feed and passes
    /// what the protocol sends into it.
    pub fn into_live(self) -> Option<IncomingLive> {
        self.live
    }

    /// Whether it's a talk, for the host.
    pub fn talking(&self) -> bool {
        self.talk.is_some()
    }

    /// Takes the talk out, if that's what this is: the host passes the sound to the protocol
    /// and its words back.
    pub fn into_talk(self) -> Option<IncomingTalk> {
        self.talk
    }

    fn sorted(self) -> Incoming {
        if let Some(live) = self.live {
            return Incoming::Live(live);
        }
        if let Some(talk) = self.talk {
            return Incoming::Talk(talk);
        }
        let reply = match (self.removing, self.reply) {
            (true, ActionReply::Done(reply)) => {
                return Incoming::Removing(IncomingRemoving { reply });
            }
            (_, reply) => reply,
        };
        let reply = match (self.history, reply) {
            (Some(ask), ActionReply::History(reply)) => {
                return Incoming::History(IncomingHistory {
                    unique_id: ask.unique_id,
                    since: ask.since,
                    until: ask.until,
                    hourly: ask.hourly,
                    reply,
                });
            }
            (_, reply) => reply,
        };
        let reply = match (self.ask, reply) {
            (Some(question), ActionReply::Answer(reply)) => {
                return Incoming::Ask(IncomingAsk {
                    from: question.from,
                    method: question.method,
                    params: question.params,
                    reply,
                });
            }
            (_, reply) => reply,
        };
        match (self.unpair, self.picture, reply) {
            (Some((unique_id, force)), _, ActionReply::Done(reply)) => {
                Incoming::Unpair(IncomingUnpair {
                    unique_id,
                    force,
                    reply,
                })
            }
            (_, Some(unique_id), ActionReply::Picture(reply)) => {
                Incoming::Picture(IncomingPicture { unique_id, reply })
            }
            (unpair, picture, reply) => Incoming::Action(Self {
                action_id: self.action_id,
                stop: self.stop,
                way: self.way,
                fields: self.fields,
                unpair,
                picture,
                live: None,
                talk: None,
                history: None,
                ask: None,
                removing: false,
                reply,
            }),
        }
    }
}

/// The core is about to remove this extension (`docs/specs/protocols.md` §5.6): only sent to one
/// whose manifest says `tidies_up`. Undo what it did outside Irori that only it can undo, then
/// reply: an error keeps the extension installed, with the error as the reason. Reply exactly
/// once; dropping it without replying refuses the removal too.
#[derive(Debug)]
pub struct IncomingRemoving {
    reply: oneshot::Sender<Result<(), String>>,
}

impl IncomingRemoving {
    pub fn reply(self, result: Result<(), String>) {
        let _ = self.reply.send(result);
    }
}

/// Another extension asking this one something (`docs/specs/protocols.md` §5.5): only sent to a
/// protocol whose manifest names the asker in `answers`. Reply exactly once; dropping it
/// without replying reports a failure.
#[derive(Debug)]
pub struct IncomingAsk {
    /// The extension that asked, as the core vouches for it.
    pub from: String,
    pub method: String,
    pub params: serde_json::Value,
    reply: oneshot::Sender<Result<serde_json::Value, String>>,
}

impl IncomingAsk {
    pub fn reply(self, result: Result<serde_json::Value, String>) {
        let _ = self.reply.send(result);
    }
}

/// A page asking one of this protocol's cameras for a picture of what it sees now
/// (`docs/specs/protocols.md` §5.2). Only sent for an entity of the `camera` kind. Reply exactly
/// once, quickly; dropping it without replying reports a failure.
#[derive(Debug)]
pub struct IncomingPicture {
    /// The camera entity's `unique_id`, as this protocol described it.
    pub unique_id: UniqueId,
    reply: oneshot::Sender<Result<Picture, String>>,
}

impl IncomingPicture {
    pub fn reply(self, result: Result<Picture, String>) {
        let _ = self.reply.send(result);
    }
}

/// A request to take one of this protocol's devices off its network, not just out of the home
/// (`docs/specs/protocols.md` §5, the manifest's `unpairs`). Only sent to a protocol that
/// declares it. Reply once the network has let the device go, and call `remove_device` for it
/// first, so it doesn't linger among what was found. Reply exactly once; dropping it without
/// replying reports a failure.
#[derive(Debug)]
pub struct IncomingUnpair {
    /// The device's `unique_id`, as this protocol described it.
    pub unique_id: UniqueId,
    /// The device didn't answer a plain unpair and the person said to drop it anyway: forget
    /// it on the network's side without waiting for it to agree.
    pub force: bool,
    reply: oneshot::Sender<Result<(), String>>,
}

impl IncomingUnpair {
    pub fn reply(self, result: Result<(), String>) {
        let _ = self.reply.send(result);
    }
}

/// Something delivered through [`ProtocolContext::next`]: either kind of call a protocol can
/// receive.
#[derive(Debug)]
pub enum Incoming {
    Call(IncomingCall),
    Action(IncomingAction),
    Unpair(IncomingUnpair),
    Picture(IncomingPicture),
    Live(IncomingLive),
    Talk(IncomingTalk),
    History(IncomingHistory),
    Ask(IncomingAsk),
    Removing(IncomingRemoving),
}

/// The protocol's handle to the core. Offers exactly the operations of the contract.
#[derive(Debug)]
pub struct ProtocolContext {
    ops: mpsc::Sender<host::Op>,
    reports: Arc<ReportQueue>,
    calls: mpsc::Receiver<IncomingCall>,
    actions: mpsc::Receiver<IncomingAction>,
    stop: watch::Receiver<bool>,
    /// The rest of the home, for a built-in whose manifest asks for API scopes.
    home: Option<Arc<dyn home::Home>>,
}

const CORE_GONE: &str = "the core is shutting down";

impl ProtocolContext {
    /// The rest of the home: other entities, their states and history, and calls to them.
    /// Only for a built-in whose manifest asks for API scopes; `None` for every other.
    pub fn home(&self) -> Option<Arc<dyn home::Home>> {
        self.home.clone()
    }

    /// Gives the protocol the rest of the home. The host does this for a built-in that asks.
    pub fn give_home(&mut self, home: Arc<dyn home::Home>) {
        self.home = Some(home);
    }

    async fn request(&self, op: impl FnOnce(host::Reply) -> host::Op) -> Result<(), Rejected> {
        let (reply, result) = oneshot::channel();
        self.ops
            .send(op(reply))
            .await
            .map_err(|_| Rejected(CORE_GONE.into()))?;
        result.await.map_err(|_| Rejected(CORE_GONE.into()))?
    }

    /// Adds a device, or updates the one with the same `unique_id`.
    pub async fn describe_device(&self, device: DeviceDescription) -> Result<(), Rejected> {
        self.request(|reply| host::Op::DescribeDevice(device, reply))
            .await
    }

    /// Adds an entity, or updates the one with the same `unique_id`. Describe its device first.
    pub async fn describe_entity(&self, entity: EntityDescription) -> Result<(), Rejected> {
        self.request(|reply| host::Op::DescribeEntity(entity, reply))
            .await
    }

    /// Removes a device and its entities.
    pub async fn remove_device(&self, unique_id: UniqueId) -> Result<(), Rejected> {
        self.request(|reply| host::Op::RemoveDevice(unique_id, reply))
            .await
    }

    pub async fn remove_entity(&self, unique_id: UniqueId) -> Result<(), Rejected> {
        self.request(|reply| host::Op::RemoveEntity(unique_id, reply))
            .await
    }

    pub async fn set_availability(
        &self,
        target: AvailabilityTarget,
        availability: Availability,
    ) -> Result<(), Rejected> {
        self.request(|reply| host::Op::SetAvailability(target, availability, reply))
            .await
    }

    pub async fn set_health(&self, health: Health) {
        // If the core is gone there's nobody to tell.
        let _ = self.ops.send(host::Op::SetHealth(health)).await;
    }

    /// Reads a value it stored earlier, or `None` if there isn't one (spec §5). Kept across
    /// restarts of the protocol and of Irori.
    pub async fn load(&self, key: &str) -> Result<Option<serde_json::Value>, Rejected> {
        let (reply, answer) = oneshot::channel();
        self.ops
            .send(host::Op::Load(key.to_owned(), reply))
            .await
            .map_err(|_| Rejected(CORE_GONE.into()))?;
        answer.await.map_err(|_| Rejected(CORE_GONE.into()))?
    }

    /// Keeps a small value under `key`, private to this protocol: at most
    /// [`MAX_STORED_VALUE`] bytes as JSON, under a key of 1–128 characters.
    pub async fn store(&self, key: &str, value: serde_json::Value) -> Result<(), Rejected> {
        self.request(|reply| host::Op::Store(key.to_owned(), Some(value), reply))
            .await
    }

    /// Forgets what was stored under `key`. Forgetting something that isn't there is fine.
    pub async fn forget(&self, key: &str) -> Result<(), Rejected> {
        self.request(|reply| host::Op::Store(key.to_owned(), None, reply))
            .await
    }

    /// Says what it has found but can't use until a person does something (spec §6.6): the
    /// whole list, replacing the last one. Send an empty list when nothing is waiting.
    ///
    /// Like health, send it when it changes rather than on every turn of a loop.
    pub async fn set_waiting(&self, waiting: Vec<Waiting>) {
        let _ = self.ops.send(host::Op::SetWaiting(waiting)).await;
    }

    /// Says what it found that Irori has no entity kind for yet (spec §6.7): the whole list,
    /// across all its devices, replacing the last one. Send an empty list when there's nothing.
    ///
    /// Like waiting, send it when it changes.
    pub async fn set_unmodeled(&self, unmodeled: Vec<Unmodeled>) {
        let _ = self.ops.send(host::Op::SetUnmodeled(unmodeled)).await;
    }

    /// Proposes floors and rooms for the home (spec §6.9): how the system it bridges divides the
    /// house, by name. The whole proposal, replacing the last one; an empty one withdraws it.
    ///
    /// Nothing is made until the owner accepts it, and then only the floors and rooms Irori
    /// doesn't have by those names yet. A device whose `suggested_area` names one of them lands
    /// in it once it exists. Send it when the layout changes, not on every turn of a loop.
    pub async fn suggest_layout(&self, layout: irori_types::SuggestedLayout) {
        let _ = self.ops.send(host::Op::SuggestLayout(layout)).await;
    }

    /// Draws its network (spec §6.8): what's on it and what reaches what, replacing the last
    /// map. The Devices page's network map draws it beside every other protocol's.
    ///
    /// Send it when the picture changes, not on every report: links in steps of quality, not raw
    /// signal strengths, keep it from changing all the time.
    pub async fn set_network(&self, network: irori_types::Network) {
        self.set_networks(vec![network]).await;
    }

    /// Draws each of its networks, for a protocol that runs more than one; replaces them all.
    /// An empty list says it has none to draw.
    pub async fn set_networks(&self, networks: Vec<irori_types::Network>) {
        let _ = self.ops.send(host::Op::SetNetworks(networks)).await;
    }

    /// Says which of its manifest-declared actions are usable right now, replacing the last
    /// list — an empty list when none are (the default, until a protocol calls this). E.g. the
    /// `zigbee` protocol only offers `permit_join` once it's actually found a Z2M bridge.
    pub async fn set_available_actions(&self, actions: Vec<String>) {
        let _ = self.ops.send(host::Op::SetAvailableActions(actions)).await;
    }

    /// Says one of its timed actions is open for `remaining` more (Zigbee's network accepting
    /// new devices), or with `None` that it has closed. The page counts down to it, and can
    /// ask for it to end early: that arrives as the same action with `stop` set.
    ///
    /// How long is left rather than when it ends, so the core counts on its own clock and
    /// never has to agree with this process about what time it is.
    pub async fn set_action_open(&self, action_id: &str, remaining: Option<std::time::Duration>) {
        let _ = self
            .ops
            .send(host::Op::SetActionOpen(action_id.to_owned(), remaining))
            .await;
    }

    /// Reports a new value for one of its entities. Never waits: if the core is behind, an
    /// older report for the same entity that it hasn't read yet is replaced by this one. At most
    /// [`MAX_PENDING_ENTITIES`] entities' reports wait at once; reports for further entities are
    /// dropped until the core catches up. The core logs dropped and rejected reports.
    pub fn report_state(&self, report: StateReport) {
        self.reports.push(report);
    }

    /// Stores authoritative hourly summaries for one of its numeric sensors, each at the hour it
    /// belongs to (`docs/specs/protocols.md` §5). Intended for meters and cloud services whose
    /// readings arrive late: writing an hour again updates it in place, and the recorder stops
    /// rolling arrival-time state changes into summaries for that entity.
    pub async fn record_hours(
        &self,
        unique_id: UniqueId,
        hours: Vec<PastHour>,
    ) -> Result<(), Rejected> {
        self.request(|reply| host::Op::RecordHours(unique_id, hours, reply))
            .await
    }

    /// The next service call, or `None` once the protocol should stop. After `None`, finish
    /// up and return from `run` within 5 seconds.
    pub async fn next_call(&mut self) -> Option<IncomingCall> {
        if *self.stop.borrow() {
            return None;
        }
        tokio::select! {
            biased;
            _ = self.stop.wait_for(|stop| *stop) => None,
            call = self.calls.recv() => call,
        }
    }

    /// The next action call (one this protocol declared and said is currently available), or
    /// `None` once the protocol should stop.
    pub async fn next_action(&mut self) -> Option<IncomingAction> {
        if *self.stop.borrow() {
            return None;
        }
        tokio::select! {
            biased;
            _ = self.stop.wait_for(|stop| *stop) => None,
            action = async {
                loop {
                    match self.actions.recv().await?.sorted() {
                        Incoming::Action(action) => return Some(action),
                        // A protocol that only reads actions never said it unpairs.
                        Incoming::Unpair(unpair) => {
                            unpair.reply(Err("this protocol cannot unpair a device".into()));
                        }
                        Incoming::Picture(picture) => {
                            picture.reply(Err("this protocol has no pictures".into()));
                        }
                        Incoming::Live(live) => {
                            live.feed.end(Some("this protocol has no live video".into()));
                        }
                        Incoming::Talk(talk) => {
                            talk.line.end(Some("this protocol cannot talk through a camera".into()));
                        }
                        Incoming::History(history) => {
                            history.reply(Err("this protocol keeps no history".into()));
                        }
                        Incoming::Ask(ask) => {
                            ask.reply(Err("this protocol answers no questions".into()));
                        }
                        // Nothing outside Irori to undo.
                        Incoming::Removing(removing) => removing.reply(Ok(())),
                        Incoming::Call(_) => {}
                    }
                }
            } => action,
        }
    }

    /// The next service call *or* action call, whichever comes first, or `None` once the
    /// protocol should stop. For a protocol that handles both: `next_call`/`next_action` each
    /// need their own `&mut self`, which can't both be borrowed in the same `tokio::select!` —
    /// this does the equivalent three-way select with exactly one borrow.
    pub async fn next(&mut self) -> Option<Incoming> {
        if *self.stop.borrow() {
            return None;
        }
        tokio::select! {
            biased;
            _ = self.stop.wait_for(|stop| *stop) => None,
            call = self.calls.recv() => call.map(Incoming::Call),
            action = self.actions.recv() => action.map(IncomingAction::sorted),
        }
    }

    /// Resolves once the protocol should stop. For protocols that don't take calls in the
    /// same loop.
    pub async fn stopped(&mut self) {
        let _ = self.stop.wait_for(|stop| *stop).await;
    }
}

/// How many entities can have a state report waiting for the core at once. Bounds the core's
/// memory even if a protocol reports for ever-new entities faster than the core keeps up.
pub const MAX_PENDING_ENTITIES: usize = 4096;

/// How many of one entity's occurrences (an event's presses) can wait for the core. Past this
/// the oldest is dropped, and counted like any other dropped report.
pub const MAX_PENDING_OCCURRENCES: usize = 64;

/// Pending state reports, per entity. For a value, a newer report replaces an unread older one:
/// only the latest matters. For an occurrence (an event's press) each one counts, so they wait in
/// order instead (`StateReport::is_occurrence`).
#[derive(Debug, Default)]
struct ReportQueue {
    pending: Mutex<BTreeMap<UniqueId, VecDeque<StateReport>>>,
    dropped: AtomicU64,
    ready: Notify,
}

impl ReportQueue {
    fn push(&self, report: StateReport) {
        {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if pending.len() >= MAX_PENDING_ENTITIES && !pending.contains_key(&report.unique_id) {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            } else {
                let waiting = pending.entry(report.unique_id.clone()).or_default();
                if report.is_occurrence() {
                    if waiting.len() >= MAX_PENDING_OCCURRENCES {
                        waiting.pop_front();
                        self.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    waiting.push_back(report);
                } else {
                    *waiting = VecDeque::from([report]);
                }
            }
        }
        // Wake the core for drops too, so it logs them even if nothing else is waiting.
        self.ready.notify_one();
    }

    fn is_empty(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    fn take(&self) -> Vec<StateReport> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner))
            .into_values()
            .flatten()
            .collect()
    }

    fn pop(&self) -> Option<StateReport> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let mut first = pending.first_entry()?;
        let report = first.get_mut().pop_front();
        if first.get().is_empty() {
            first.remove();
        }
        report
    }

    /// Puts a popped report back. A value goes back only if no newer one arrived meanwhile; an
    /// occurrence always does, ahead of any that came after it.
    fn restore_if_absent(&self, report: StateReport) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if report.is_occurrence() {
            pending
                .entry(report.unique_id.clone())
                .or_default()
                .push_front(report);
        } else {
            pending
                .entry(report.unique_id.clone())
                .or_insert_with(|| VecDeque::from([report]));
        }
    }
}

/// A built-in protocol, ready for the core to start.
pub struct Builtin {
    pub manifest: ExtensionManifest,
    /// JSON Schema for its settings, generated from its config type.
    pub config_schema: serde_json::Value,
    /// Its icon, an SVG document, when the manifest names one.
    pub icon: Option<&'static str>,
    start: StartFn,
}

type RunFuture = Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send>>;
type StartFn =
    Box<dyn Fn(serde_json::Value, ProtocolContext) -> Result<RunFuture, String> + Send + Sync>;

impl fmt::Debug for Builtin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builtin")
            .field("id", &self.manifest.extension.id)
            .finish_non_exhaustive()
    }
}

impl Builtin {
    /// Checks `config` against the protocol's config type, then returns the future that runs
    /// it. The error says what's wrong with the settings.
    pub fn start(
        &self,
        config: serde_json::Value,
        ctx: ProtocolContext,
    ) -> Result<RunFuture, String> {
        (self.start)(config, ctx)
    }
}

/// Prepares a built-in protocol: parses and checks its manifest, and generates its config
/// schema. Fails if the manifest is invalid or doesn't describe a built-in protocol.
pub fn builtin<I: Protocol>() -> Result<Builtin, String> {
    let manifest = parse_manifest(I::MANIFEST)?;
    let id = &manifest.extension.id;
    match manifest.contributes.protocol.as_slice() {
        [_] => {}
        _ => {
            return Err(format!(
                "extension `{id}`: a built-in protocol needs a `[[contributes.protocol]]` entry"
            ));
        }
    }
    let config_schema = serde_json::to_value(schemars::schema_for!(I::Config))
        .map_err(|e| format!("extension `{id}`: config schema: {e}"))?;
    // The manifest is what says there's an icon; the constant is only where a built-in keeps it.
    // Disagreeing is a mistake worth failing loudly over, not a missing picture.
    match (&manifest.extension.icon, I::ICON) {
        (Some(_), Some(svg)) if svg.trim_start().starts_with("<svg") => {}
        (Some(_), Some(_)) => {
            return Err(format!("extension `{id}`: its icon is not an SVG document"));
        }
        (Some(path), None) => {
            return Err(format!(
                "extension `{id}`: the manifest names the icon `{path}`, but the protocol \
                 does not embed it (`const ICON`)"
            ));
        }
        (None, Some(_)) => {
            return Err(format!(
                "extension `{id}`: the protocol embeds an icon the manifest does not name \
                 (`icon = \"icon.svg\"`)"
            ));
        }
        (None, None) => {}
    }
    Ok(Builtin {
        manifest,
        config_schema,
        icon: I::ICON,
        start: Box::new(|config, ctx| {
            let config: I::Config = serde_json::from_value(config).map_err(invalid_settings)?;
            Ok(Box::pin(I::run(config, ctx)))
        }),
    })
}

/// Why settings couldn't be turned into the protocol's config type. Names the shape, never a
/// value: settings hold secrets, and the reason is logged and shown (`docs/specs/protocols.md`
/// §3).
pub(crate) fn invalid_settings(err: serde_json::Error) -> String {
    format!("invalid settings: {}", redact_serde_value(&err.to_string()))
}

/// Drops quoted strings and numeric/boolean literals from a serde error. Field names in
/// backticks stay: they are keys, not values.
fn redact_serde_value(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut chars = message.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            out.push_str("\"…\"");
            let mut escaped = false;
            for next in chars.by_ref() {
                if escaped {
                    escaped = false;
                    continue;
                }
                match next {
                    '\\' => escaped = true,
                    '"' => break,
                    _ => {}
                }
            }
            continue;
        }
        out.push(c);
    }
    redact_serde_literals(&out)
}

fn redact_serde_literals(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some((at, kind)) = ["integer ", "float ", "boolean "]
        .into_iter()
        .filter_map(|kind| rest.find(kind).map(|at| (at, kind)))
        .min_by_key(|(at, _)| *at)
    {
        out.push_str(&rest[..at + kind.len()]);
        rest = &rest[at + kind.len()..];
        rest = match kind {
            "boolean " => skip_boolean(rest),
            _ => skip_number(rest),
        };
    }
    out.push_str(rest);
    out
}

fn skip_boolean(s: &str) -> &str {
    let (s, tick) = match s.strip_prefix('`') {
        Some(inner) => (inner, true),
        None => (s, false),
    };
    let s = s
        .strip_prefix("true")
        .or_else(|| s.strip_prefix("false"))
        .unwrap_or(s);
    if tick {
        s.strip_prefix('`').unwrap_or(s)
    } else {
        s
    }
}

fn skip_number(s: &str) -> &str {
    let (s, tick) = match s.strip_prefix('`') {
        Some(inner) => (inner, true),
        None => (s, false),
    };
    let s = s.trim_start_matches(['+', '-']);
    let s = s.trim_start_matches(|c: char| c.is_ascii_digit());
    let s = s
        .strip_prefix('.')
        .map(|frac| frac.trim_start_matches(|c: char| c.is_ascii_digit()))
        .unwrap_or(s);
    let s = match s.strip_prefix(['e', 'E']) {
        Some(exp) => exp
            .trim_start_matches(['+', '-'])
            .trim_start_matches(|c: char| c.is_ascii_digit()),
        None => s,
    };
    if tick {
        s.strip_prefix('`').unwrap_or(s)
    } else {
        s
    }
}

/// Reads `irori-extension.toml` text the way Irori reads every manifest: TOML into the JSON data
/// model, then the manifest types.
pub fn parse_manifest(toml_text: &str) -> Result<ExtensionManifest, String> {
    let json: serde_json::Value =
        toml::from_str(toml_text).map_err(|e| format!("manifest is not valid TOML: {e}"))?;
    serde_json::from_value(json).map_err(|e| format!("invalid manifest: {e}"))
}

/// The core's end of an [`ProtocolContext`]. Used by the core's extension host only.
pub mod host {
    use super::*;

    pub type Reply = oneshot::Sender<Result<(), Rejected>>;

    /// An operation from the protocol that needs the core's answer (spec §5).
    #[derive(Debug)]
    pub enum Op {
        DescribeDevice(DeviceDescription, Reply),
        DescribeEntity(EntityDescription, Reply),
        RemoveDevice(UniqueId, Reply),
        RemoveEntity(UniqueId, Reply),
        SetAvailability(AvailabilityTarget, Availability, Reply),
        SetHealth(Health),
        SetWaiting(Vec<Waiting>),
        SetUnmodeled(Vec<Unmodeled>),
        /// The floors and rooms it proposes; an empty one withdraws it.
        SuggestLayout(irori_types::SuggestedLayout),
        SetNetworks(Vec<irori_types::Network>),
        SetAvailableActions(Vec<String>),
        /// An action's window: open for this much longer, or `None` once closed.
        SetActionOpen(String, Option<std::time::Duration>),
        Load(
            String,
            oneshot::Sender<Result<Option<serde_json::Value>, Rejected>>,
        ),
        /// `None` forgets the key.
        Store(String, Option<serde_json::Value>, Reply),
        /// Authoritative hourly summaries for one entity, stored at each reading's hour.
        RecordHours(UniqueId, Vec<crate::PastHour>, Reply),
    }

    /// Bounded, so a runaway protocol waits instead of growing the core's memory.
    const OPS_CAPACITY: usize = 256;
    const CALLS_CAPACITY: usize = 64;

    #[derive(Debug)]
    pub struct HostEnd {
        pub ops: mpsc::Receiver<Op>,
        pub reports: Reports,
        pub calls: mpsc::Sender<IncomingCall>,
        pub actions: mpsc::Sender<IncomingAction>,
        pub stop: watch::Sender<bool>,
    }

    /// State reports waiting for the core.
    #[derive(Debug)]
    pub struct Reports(Arc<ReportQueue>);

    impl Reports {
        /// Waits until there's something to do: reports pending, or reports dropped. Takes
        /// nothing, so dropping this future (as a losing `select!` branch, say) loses nothing;
        /// call [`Reports::drain`] once the caller commits to handling them.
        pub async fn ready(&self) {
            loop {
                if !self.0.is_empty() || self.0.dropped.load(Ordering::Relaxed) > 0 {
                    return;
                }
                self.0.ready.notified().await;
            }
        }

        /// Takes whatever is pending, without waiting.
        pub fn drain(&self) -> Vec<StateReport> {
            self.0.take()
        }

        /// One pending report, oldest id first. The external runner uses this so a report that
        /// does not fit on the stdout queue can be put back and still be replaced.
        pub fn pop(&self) -> Option<StateReport> {
            self.0.pop()
        }

        /// Puts `report` back unless a newer one for the same entity arrived while it was out.
        pub fn restore_if_absent(&self, report: StateReport) {
            self.0.restore_if_absent(report);
        }

        /// How many reports were dropped because too many entities were waiting, since the last
        /// call.
        pub fn take_dropped(&self) -> u64 {
            self.0.dropped.swap(0, Ordering::Relaxed)
        }
    }

    /// A connected pair: the context goes to the protocol, the other end stays in the core.
    pub fn connect() -> (ProtocolContext, HostEnd) {
        let (ops_tx, ops_rx) = mpsc::channel(OPS_CAPACITY);
        let (calls_tx, calls_rx) = mpsc::channel(CALLS_CAPACITY);
        let (actions_tx, actions_rx) = mpsc::channel(CALLS_CAPACITY);
        let (stop_tx, stop_rx) = watch::channel(false);
        let reports = Arc::new(ReportQueue::default());
        let ctx = ProtocolContext {
            ops: ops_tx,
            reports: Arc::clone(&reports),
            calls: calls_rx,
            actions: actions_rx,
            stop: stop_rx,
            home: None,
        };
        let host = HostEnd {
            ops: ops_rx,
            reports: Reports(reports),
            calls: calls_tx,
            actions: actions_tx,
            stop: stop_tx,
        };
        (ctx, host)
    }

    /// Builds a call for the protocol, with the channel its reply comes back on.
    pub fn incoming_call(
        call: ServiceCall,
    ) -> (IncomingCall, oneshot::Receiver<Result<(), ServiceError>>) {
        let (reply, result) = oneshot::channel();
        (IncomingCall { call, reply }, result)
    }

    /// Builds an action call for the protocol, with the channel its reply comes back on.
    pub fn incoming_action(
        action_id: String,
    ) -> (IncomingAction, oneshot::Receiver<Result<(), String>>) {
        let (reply, result) = oneshot::channel();
        let incoming = IncomingAction {
            action_id,
            stop: false,
            way: None,
            fields: BTreeMap::new(),
            unpair: None,
            picture: None,
            live: None,
            talk: None,
            history: None,
            ask: None,
            removing: false,
            reply: ActionReply::Done(reply),
        };
        (incoming, result)
    }

    /// The same, carrying the way the person picked and what they typed into its fields.
    pub fn incoming_action_with(
        action_id: String,
        filled: Filled,
    ) -> (IncomingAction, oneshot::Receiver<Result<(), String>>) {
        let (mut incoming, result) = incoming_action(action_id);
        incoming.way = filled.way;
        incoming.fields = filled.fields;
        (incoming, result)
    }

    /// The same, asking for an open action to end early.
    pub fn incoming_stop(
        action_id: String,
    ) -> (IncomingAction, oneshot::Receiver<Result<(), String>>) {
        let (mut incoming, result) = incoming_action(action_id);
        incoming.stop = true;
        (incoming, result)
    }

    /// Builds the core's word that the extension is about to be removed, as it travels: on the
    /// actions channel. [`ProtocolContext::next`] hands it out as [`Incoming::Removing`].
    pub fn incoming_removing() -> (IncomingAction, oneshot::Receiver<Result<(), String>>) {
        let (mut incoming, result) = incoming_action(String::new());
        incoming.removing = true;
        (incoming, result)
    }

    /// Builds an unpair for the protocol, as it travels: on the actions channel.
    /// [`ProtocolContext::next`] hands it out as [`Incoming::Unpair`].
    pub fn incoming_unpair(
        unique_id: UniqueId,
        force: bool,
    ) -> (IncomingAction, oneshot::Receiver<Result<(), String>>) {
        let (mut incoming, result) = incoming_action(String::new());
        incoming.unpair = Some((unique_id, force));
        (incoming, result)
    }

    /// Builds a picture request for the protocol, as it travels: on the actions channel.
    /// [`ProtocolContext::next`] hands it out as [`Incoming::Picture`].
    pub fn incoming_picture(
        unique_id: UniqueId,
    ) -> (IncomingAction, oneshot::Receiver<Result<Picture, String>>) {
        let (reply, result) = oneshot::channel();
        let incoming = IncomingAction {
            action_id: String::new(),
            stop: false,
            way: None,
            fields: BTreeMap::new(),
            unpair: None,
            picture: Some(unique_id),
            live: None,
            talk: None,
            history: None,
            ask: None,
            removing: false,
            reply: ActionReply::Picture(reply),
        };
        (incoming, result)
    }

    /// Builds a history request for the protocol, as it travels: on the actions channel.
    /// [`ProtocolContext::next`] hands it out as [`Incoming::History`].
    pub fn incoming_history(
        ask: crate::PastAsk,
    ) -> (
        IncomingAction,
        oneshot::Receiver<Result<crate::Past, String>>,
    ) {
        let (reply, result) = oneshot::channel();
        let incoming = IncomingAction {
            action_id: String::new(),
            stop: false,
            way: None,
            fields: BTreeMap::new(),
            unpair: None,
            picture: None,
            live: None,
            talk: None,
            history: Some(Box::new(ask)),
            ask: None,
            removing: false,
            reply: ActionReply::History(reply),
        };
        (incoming, result)
    }

    /// Builds a request to watch a camera live, as it travels: on the actions channel, with the
    /// receiving end of its feed. [`ProtocolContext::next`] hands it out as [`Incoming::Live`].
    /// Dropping the receiver tells the protocol to stop.
    pub fn incoming_live(
        unique_id: UniqueId,
        quality: irori_types::LiveQuality,
        accepts: Vec<String>,
    ) -> (IncomingAction, mpsc::Receiver<crate::LiveChunk>) {
        let (feed, chunks) = crate::LiveFeed::channel(crate::live::LIVE_QUEUE);
        // Nobody waits on this: the stream itself is the answer.
        let (reply, _) = oneshot::channel();
        let incoming = IncomingAction {
            action_id: String::new(),
            stop: false,
            way: None,
            fields: BTreeMap::new(),
            unpair: None,
            picture: None,
            live: Some(crate::IncomingLive {
                unique_id,
                quality,
                accepts,
                feed,
            }),
            talk: None,
            history: None,
            ask: None,
            removing: false,
            reply: ActionReply::Done(reply),
        };
        (incoming, chunks)
    }

    /// Builds a request to talk through a camera, as it travels: on the actions channel. The
    /// sound goes in the sender (dropping it ends the talk) and the protocol's words come back
    /// on the receiver.
    pub fn incoming_talk(
        unique_id: UniqueId,
    ) -> (
        IncomingAction,
        mpsc::Sender<Vec<u8>>,
        mpsc::Receiver<crate::TalkWord>,
    ) {
        let (audio_tx, audio) = mpsc::channel(crate::talk::TALK_QUEUE);
        let (line, words) = crate::TalkLine::channel();
        // Nobody waits on this: the line is the answer.
        let (reply, _) = oneshot::channel();
        let incoming = IncomingAction {
            action_id: String::new(),
            stop: false,
            way: None,
            fields: BTreeMap::new(),
            unpair: None,
            picture: None,
            live: None,
            talk: Some(crate::IncomingTalk {
                unique_id,
                audio,
                line,
            }),
            history: None,
            ask: None,
            removing: false,
            reply: ActionReply::Done(reply),
        };
        (incoming, audio_tx, words)
    }

    /// Builds another extension's question for the protocol, as it travels: on the actions
    /// channel. [`ProtocolContext::next`] hands it out as [`Incoming::Ask`]. `from` is the
    /// extension that asked, as the core knows it.
    pub fn incoming_ask(
        from: String,
        method: String,
        params: serde_json::Value,
    ) -> (
        IncomingAction,
        oneshot::Receiver<Result<serde_json::Value, String>>,
    ) {
        let (reply, result) = oneshot::channel();
        let incoming = IncomingAction {
            action_id: String::new(),
            stop: false,
            way: None,
            fields: BTreeMap::new(),
            unpair: None,
            picture: None,
            live: None,
            talk: None,
            history: None,
            ask: Some(crate::Question {
                from,
                method,
                params,
            }),
            removing: false,
            reply: ActionReply::Answer(reply),
        };
        (incoming, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irori_types::{State, SwitchState};

    fn report(unique_id: &str, on: bool) -> StateReport {
        StateReport {
            unique_id: UniqueId::try_from(unique_id).expect("valid"),
            state: Some(State::Switch(SwitchState { on })),
            attributes: BTreeMap::new(),
            caused_by: None,
            replayed: false,
        }
    }

    fn press(unique_id: &str, event_type: &str) -> StateReport {
        StateReport {
            state: Some(State::Event(crate::types::EventState {
                event_type: event_type.into(),
            })),
            ..report(unique_id, true)
        }
    }

    /// A value can stand in for an older one; a press can't, so every one reaches the core in
    /// order, up to a bound.
    #[tokio::test]
    async fn every_press_waits_its_turn_while_values_are_replaced() {
        let (ctx, host) = host::connect();
        ctx.report_state(press("remote", "single"));
        ctx.report_state(press("remote", "double"));
        ctx.report_state(report("plug", true));
        ctx.report_state(report("plug", false));
        let got: Vec<_> = host
            .reports
            .drain()
            .into_iter()
            .map(|r| (r.unique_id.to_string(), r.state))
            .collect();
        assert_eq!(
            got,
            [
                ("plug".to_owned(), report("plug", false).state),
                ("remote".to_owned(), press("remote", "single").state),
                ("remote".to_owned(), press("remote", "double").state),
            ]
        );

        // A popped press put back goes ahead of those that came after it.
        ctx.report_state(press("remote", "single"));
        ctx.report_state(press("remote", "long"));
        let first = host.reports.pop().expect("a press");
        host.reports.restore_if_absent(first.clone());
        assert_eq!(host.reports.drain(), [first, press("remote", "long")]);

        for _ in 0..MAX_PENDING_OCCURRENCES + 3 {
            ctx.report_state(press("remote", "single"));
        }
        assert_eq!(host.reports.drain().len(), MAX_PENDING_OCCURRENCES);
        assert_eq!(host.reports.take_dropped(), 3);
    }

    #[tokio::test]
    async fn newer_reports_replace_unread_ones_for_the_same_entity() {
        let (ctx, host) = host::connect();
        ctx.report_state(report("a", true));
        ctx.report_state(report("b", true));
        ctx.report_state(report("a", false));
        host.reports.ready().await;
        assert_eq!(
            host.reports.drain(),
            vec![report("a", false), report("b", true)]
        );
        assert!(host.reports.drain().is_empty());
    }

    #[tokio::test]
    async fn waiting_reports_are_bounded() {
        let (ctx, host) = host::connect();
        for i in 0..MAX_PENDING_ENTITIES + 10 {
            ctx.report_state(report(&format!("e{i}"), true));
        }
        // An entity that's already waiting can still be updated.
        ctx.report_state(report("e0", false));
        let batch = host.reports.drain();
        assert_eq!(batch.len(), MAX_PENDING_ENTITIES);
        assert!(batch.contains(&report("e0", false)));
        assert_eq!(host.reports.take_dropped(), 10);
        assert_eq!(host.reports.take_dropped(), 0);

        // Drops alone still wake the core, so it can log them.
        for i in 0..MAX_PENDING_ENTITIES + 1 {
            ctx.report_state(report(&format!("f{i}"), true));
        }
        host.reports.ready().await;
        assert_eq!(host.reports.drain().len(), MAX_PENDING_ENTITIES);
        tokio::time::timeout(std::time::Duration::from_secs(1), host.reports.ready())
            .await
            .expect("woken by the drop alone");
        assert!(host.reports.drain().is_empty());
        assert_eq!(host.reports.take_dropped(), 1);
    }

    /// Readiness must take nothing: a `select!` that drops this branch loses no reports.
    #[tokio::test]
    async fn readiness_takes_nothing() {
        let (ctx, host) = host::connect();
        ctx.report_state(report("a", true));
        tokio::select! {
            () = host.reports.ready() => {}
            () = std::future::ready(()) => {}
        }
        assert_eq!(host.reports.drain(), vec![report("a", true)]);
    }

    #[tokio::test]
    async fn next_call_ends_when_told_to_stop() {
        let (mut ctx, host) = host::connect();
        host.stop.send(true).expect("context alive");
        assert!(ctx.next_call().await.is_none());
    }

    #[tokio::test]
    async fn operations_fail_cleanly_once_the_core_is_gone() {
        let (ctx, host) = host::connect();
        drop(host);
        let err = ctx
            .remove_entity(UniqueId::try_from("a").expect("valid"))
            .await
            .expect_err("no core");
        assert_eq!(err, Rejected(CORE_GONE.into()));
    }

    struct NoRun;
    impl Protocol for NoRun {
        type Config = NoSettings;
        const MANIFEST: &'static str = r#"
            [extension]
            id = "external_thing"
            name = "External thing"
            version = "0.1.0"
            irori = ">=0.1.0"

            [[contributes.protocol]]
            iot_class = "local_push"
            entity_kinds = ["switch"]
            run = { command = "bin/thing" }
        "#;
        async fn run(_: NoSettings, _: ProtocolContext) -> Result<(), ProtocolError> {
            Ok(())
        }
    }

    #[test]
    fn builtins_may_have_a_run_command() {
        // Official packages declare `run` so the host can start them as a process. The same
        // crate can still be started in-process in tests; `run` is ignored then.
        assert!(builtin::<NoRun>().is_ok());
    }

    macro_rules! with_icon {
        ($name:ident, $manifest_icon:expr, $icon:expr) => {
            struct $name;
            impl Protocol for $name {
                type Config = NoSettings;
                const MANIFEST: &'static str = concat!(
                    "[extension]\nid = \"lamp\"\nname = \"Lamp\"\nversion = \"0.1.0\"\n",
                    "irori = \">=0.0.0\"\n",
                    $manifest_icon,
                    "\n[[contributes.protocol]]\niot_class = \"local_push\"\n",
                    "entity_kinds = [\"light\"]\n"
                );
                const ICON: Option<&'static str> = $icon;
                async fn run(_: NoSettings, _: ProtocolContext) -> Result<(), ProtocolError> {
                    Ok(())
                }
            }
        };
    }
    with_icon!(
        Agreed,
        "icon = \"icon.svg\"",
        Some("<svg xmlns=\"http://www.w3.org/2000/svg\"/>")
    );
    with_icon!(NamedNotEmbedded, "icon = \"icon.svg\"", None);
    with_icon!(EmbeddedNotNamed, "", Some("<svg/>"));
    with_icon!(
        NotAnSvg,
        "icon = \"icon.svg\"",
        Some("<script>alert(1)</script>")
    );

    /// The manifest says whether there's an icon; a built-in carries the file. They have to
    /// agree, and the file has to be an SVG.
    #[test]
    fn a_builtins_icon_is_the_one_its_manifest_names() {
        assert!(builtin::<Agreed>().expect("valid").icon.is_some());
        for (err, says) in [
            (
                builtin::<NamedNotEmbedded>().expect_err("missing"),
                "does not embed",
            ),
            (
                builtin::<EmbeddedNotNamed>().expect_err("unnamed"),
                "does not name",
            ),
            (builtin::<NotAnSvg>().expect_err("not svg"), "is not an SVG"),
        ] {
            assert!(err.contains(says), "{err}");
        }
    }

    /// Settings errors are shown. They must name the field and the type, never the value that
    /// was there — that's where secrets live.
    #[test]
    fn a_settings_error_names_the_shape_not_the_value() {
        #[derive(Debug, serde::Deserialize)]
        struct NeedsString {
            #[allow(dead_code)]
            key: String,
        }
        #[derive(Debug, serde::Deserialize)]
        struct NeedsNumber {
            #[allow(dead_code)]
            key: i64,
        }

        let number = invalid_settings(
            serde_json::from_value::<NeedsString>(serde_json::json!({"key": 1})).expect_err("type"),
        );
        assert!(number.starts_with("invalid settings:"), "{number}");
        assert!(!number.contains('1'), "{number}");
        assert!(number.contains("integer"), "{number}");

        let secret = invalid_settings(
            serde_json::from_value::<NeedsNumber>(serde_json::json!({"key": "s3cret"}))
                .expect_err("type"),
        );
        assert!(!secret.contains("s3cret"), "{secret}");
        assert!(secret.contains("\"…\""), "{secret}");
    }
}
