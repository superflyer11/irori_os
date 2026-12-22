//! What the host does for automation engines (`docs/specs/automations.md` §B2): answers their
//! requests for the registry, states and history, forwards the events they subscribed to, makes
//! their service calls as `Origin::Automation`, and carries their page's questions to them.
//!
//! Every request is checked against the API scopes the extension declared. A protocol extension
//! gets the same treatment: the scopes are what count, not the kind of extension.

use std::collections::HashMap;
use std::path::PathBuf;

use irori_protocol::{FromExt, ToExt};
use irori_types::{
    ApiScope, Context, EntityId, EntityState, ExtensionId, ExtensionManifest, Origin, format,
};
use serde_json::json;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::{AppCall, AppInfo, CallError, Command, Core, Event};

/// The engine side of one running extension process: its scopes, what it subscribed to, and
/// the messages waiting to go to it.
pub(crate) struct EngineLink {
    scopes: Vec<ApiScope>,
    /// The entity format it reads: entities and states it's sent are in this one
    /// (`irori_types::format`), so an engine built before a kind or field existed isn't sent it.
    format: u32,
    is_protocol: bool,
    out_tx: mpsc::UnboundedSender<ToExt>,
    out_rx: mpsc::UnboundedReceiver<ToExt>,
    app_tx: mpsc::Sender<AppCall>,
    app_rx: mpsc::Receiver<AppCall>,
    pending_app: HashMap<u64, oneshot::Sender<Result<serde_json::Value, String>>>,
    next_app: u64,
    events: Option<broadcast::Receiver<Event>>,
    states: bool,
    registry: bool,
}

/// Where the ids of a page's requests start, clear of the questions the host numbers from 0.
const PAGE_IDS: u64 = 1 << 62;

impl EngineLink {
    pub(crate) fn new(manifest: &ExtensionManifest) -> Self {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (app_tx, app_rx) = mpsc::channel(64);
        Self {
            scopes: manifest.permissions.api.clone(),
            format: manifest.extension.entity_format,
            is_protocol: !manifest.contributes.protocol.is_empty(),
            out_tx,
            out_rx,
            app_tx,
            app_rx,
            pending_app: HashMap::new(),
            // An extension that is also a protocol answers other extensions' questions with
            // `app_answer` too, numbered from 0 by the host: its page's are numbered apart.
            next_app: if manifest.contributes.protocol.is_empty() {
                0
            } else {
                PAGE_IDS
            },
            events: None,
            states: false,
            registry: false,
        }
    }

    /// Where the core sends the page's questions for this process.
    pub(crate) fn app_sender(&self) -> mpsc::Sender<AppCall> {
        self.app_tx.clone()
    }

    /// The next message for the process: an answer, a subscribed event, or a page's question.
    /// Cancel-safe, so the host can `select!` on it.
    pub(crate) async fn next_outgoing(&mut self, core: &Core) -> Option<ToExt> {
        loop {
            tokio::select! {
                biased;
                Some(message) = self.out_rx.recv() => return Some(message),
                Some(call) = self.app_rx.recv() => {
                    let id = self.next_app;
                    self.next_app += 1;
                    // Questions whose asker gave up (timed out, went away) are dropped here, so
                    // an engine that never answers can't grow this without bound.
                    self.pending_app.retain(|_, reply| !reply.is_closed());
                    self.pending_app.insert(id, call.reply);
                    return Some(ToExt::AppRequest {
                        id,
                        method: call.method,
                        params: call.params,
                        caller: call.caller,
                        from: None,
                    });
                }
                event = next_event(&mut self.events) => match event {
                    Ok(event) => {
                        if let Some(message) = self.forward(core, event) {
                            return Some(message);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "an engine fell behind the home's events; telling it to read the home again");
                        // What it knows is out of date: the nudge makes it ask again for the
                        // registry and the states (`docs/specs/automations.md` §B2).
                        if self.states || self.registry {
                            // Kept for the home page too: a flow may not have run (issue #97).
                            let now = core.now();
                            core.fell_behind(crate::behind::Lost::Automations, missed, now, now);
                            return Some(ToExt::RegistryChanged { missed: Some(missed) });
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        self.events = None;
                    }
                },
            }
        }
    }

    /// Whether this engine is never sent the entity or its states (`format::hides`).
    fn hidden(&self, core: &Core, entity_id: &EntityId) -> bool {
        self.format < irori_types::format::ENTITY_FORMAT
            && core
                .entity(entity_id)
                .is_some_and(|entity| format::hides(self.format, &entity.capabilities))
    }

    /// A state this engine can read: what `GetStates` would send it.
    fn readable_state(&self, state: &EntityState) -> bool {
        format::state_for(self.format, state).is_some()
    }

    fn forward(&self, core: &Core, event: Event) -> Option<ToExt> {
        match event {
            Event::StateChanged {
                entity_id,
                old_state,
                new_state,
            } if self.states
                && format::readable(self.format, entity_id.kind())
                // The same gate as `GetStates`: a state in a value the engine's format lacks (a
                // water heater's own mode, format 29) would stop an older engine's parser.
                && self.readable_state(&new_state)
                && old_state.as_deref().is_none_or(|old| self.readable_state(old))
                && !self.hidden(core, &entity_id) =>
            {
                Some(ToExt::StateChanged {
                    entity_id,
                    old_state,
                    new_state,
                })
            }
            Event::DeviceAdded { .. }
            | Event::DeviceUpdated { .. }
            | Event::DeviceRemoved { .. }
            | Event::EntityAdded { .. }
            | Event::EntityUpdated { .. }
            | Event::EntityRemoved { .. }
            | Event::PlaceChanged { .. }
            | Event::SettingsChanged
                if self.registry =>
            {
                Some(ToExt::RegistryChanged { missed: None })
            }
            _ => None,
        }
    }

    fn answer(&self, id: u64, result: Result<serde_json::Value, String>) {
        let (value, error) = match result {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(error)),
        };
        let _ = self.out_tx.send(ToExt::Answer { id, value, error });
    }

    fn allowed(&self, scope: ApiScope) -> Result<(), String> {
        if self.scopes.contains(&scope) {
            Ok(())
        } else {
            Err(format!("this extension did not request {scope}"))
        }
    }

    /// Takes the engine messages, and the protocol messages an engine may not send; hands every
    /// other message back for the protocol path.
    pub(crate) fn handle(
        &mut self,
        core: &Core,
        extension: &ExtensionId,
        from: FromExt,
    ) -> Option<FromExt> {
        match from {
            FromExt::GetRegistry { id } => {
                let result = self.allowed(ApiScope::RegistryRead).map(|()| {
                    let entities: Vec<serde_json::Value> = core
                        .entities()
                        .iter()
                        .filter_map(|entity| format::entity_for(self.format, entity))
                        .collect();
                    // What `home.toml` says (rules.md K13). The flags are what older engines
                    // read; `place` is what one needs to actually tell the time.
                    let home = core.place();
                    json!({
                        "entities": entities,
                        "timezone": home.time_zone.is_some(),
                        "location": home.location.is_some(),
                        "place": irori_protocol::engine::Place::of(&home),
                    })
                });
                self.answer(id, result);
            }
            FromExt::GetStates { id } => {
                let result = self.allowed(ApiScope::StatesRead).map(|()| {
                    json!(
                        core.states()
                            .iter()
                            .filter(|state| !self.hidden(core, &state.entity_id))
                            .filter_map(|state| format::state_for(self.format, state))
                            .collect::<Vec<_>>()
                    )
                });
                self.answer(id, result);
            }
            FromExt::GetHistory {
                id,
                entities,
                since,
            } => {
                if let Err(why) = self.allowed(ApiScope::HistoryRead) {
                    self.answer(id, Err(why));
                    return None;
                }
                // An entity the engine can't read has no history it could read either.
                let entities: Vec<EntityId> = entities
                    .into_iter()
                    .filter(|entity| {
                        format::readable(self.format, entity.kind()) && !self.hidden(core, entity)
                    })
                    .collect();
                // A bridged entity's history from before Irori recorded it is asked of its
                // protocol, which takes a moment: the answer goes out when it's in, and this
                // engine's other messages are read meanwhile. Nothing is asked in a home
                // without such a protocol, and the answer is made here as it always was.
                let lending: Vec<bool> = entities
                    .iter()
                    .map(|entity| core.lends_history(entity))
                    .collect();
                let format = self.format;
                if !lending.contains(&true) {
                    let history = own_history(core, format, &entities, since);
                    self.answer(id, Ok(history));
                    return None;
                }
                let core = core.clone();
                let out = self.out_tx.clone();
                tokio::spawn(async move {
                    let mut history = serde_json::Map::new();
                    let mut asked = 0;
                    // One wait for the whole question, not one per entity: a bridged system that
                    // hangs costs a backtest seconds, not minutes. What's left past it gets
                    // Irori's own history alone.
                    let deadline = tokio::time::Instant::now() + crate::PAST_TIMEOUT;
                    for (entity, lends) in entities.iter().zip(lending) {
                        let own = core.history(entity, since);
                        // Irori's own were cut to the newest: nothing is borrowed, so there's no
                        // stretch between the two that neither covers, nor a question wasted.
                        let own_cut = own.len() >= irori_protocol::history::MAX_PAST_CHANGES;
                        let states = if lends && !own_cut && asked < crate::PAST_ENTITIES_PER_ASK {
                            asked += 1;
                            core.with_past_changes(entity, since, own, false, deadline)
                                .await
                                .states
                        } else {
                            own
                        };
                        let states: Vec<serde_json::Value> = states
                            .iter()
                            .filter_map(|state| format::state_for(format, state))
                            .collect();
                        history.insert(entity.as_str().to_owned(), json!(states));
                    }
                    let _ = out.send(ToExt::Answer {
                        id,
                        value: Some(serde_json::Value::Object(history)),
                        error: None,
                    });
                });
            }
            FromExt::Subscribe {
                id,
                states,
                registry,
            } => {
                let result = self.allowed(ApiScope::EventsRead).map(|()| {
                    self.states |= states;
                    self.registry |= registry;
                    if self.events.is_none() && (self.states || self.registry) {
                        self.events = Some(core.subscribe());
                    }
                    serde_json::Value::Null
                });
                self.answer(id, result);
            }
            FromExt::GetReach { id, user } => {
                // Who can reach what is the home's to say, and an extension that doesn't
                // limit what a regular user can do has no use for it.
                let result = if core.limits_people(extension) {
                    serde_json::to_value(core.person_reach(&user)).map_err(|e| e.to_string())
                } else {
                    Err("this extension does not provide access control".to_owned())
                };
                self.answer(id, result);
            }
            FromExt::Note {
                action,
                target,
                detail,
            } => {
                if core.limits_people(extension) {
                    core.note(extension, &action, &target, &detail);
                }
            }
            FromExt::CallService {
                id,
                entity_id,
                command,
                data,
                run_id,
                parent_id,
            } => {
                if let Err(error) = self.allowed(ApiScope::ServicesCall) {
                    self.answer(id, Err(format!("not_allowed: {error}")));
                    return None;
                }
                let command = Command {
                    action: command,
                    data: data.unwrap_or_default(),
                };
                // The core says who's asking: this extension, as this run. An engine can't
                // claim to be a person or another extension.
                let mut context = core.new_context(Origin::Automation {
                    extension: extension.clone(),
                    run_id,
                });
                context.parent_id = parent_id;
                let core = core.clone();
                let out = self.out_tx.clone();
                tokio::spawn(async move {
                    let error = call(&core, &entity_id, command, context).await.err();
                    let _ = out.send(ToExt::Answer {
                        id,
                        value: error.is_none().then_some(serde_json::Value::Null),
                        error,
                    });
                });
            }
            FromExt::AskExtension {
                id,
                extension: asked,
                method,
                params,
            } => {
                // Who may ask is the asked extension's to say (its manifest's `answers`), so no
                // scope is needed; the core vouches for who is asking.
                let core = core.clone();
                let asker = extension.clone();
                let out = self.out_tx.clone();
                tokio::spawn(async move {
                    let (value, error) =
                        match core.ask_extension(&asker, &asked, method, params).await {
                            Ok(value) => (Some(value), None),
                            Err(error) => (None, Some(error)),
                        };
                    let _ = out.send(ToExt::Answer { id, value, error });
                });
            }
            // A protocol's answers to another extension's questions go to the protocol path.
            FromExt::AppAnswer { id, .. }
                if self.is_protocol && !self.pending_app.contains_key(&id) =>
            {
                return Some(from);
            }
            FromExt::AppAnswer { id, value, error } => {
                if let Some(reply) = self.pending_app.remove(&id) {
                    let _ = reply.send(match error {
                        None => Ok(value.unwrap_or(serde_json::Value::Null)),
                        Some(error) => Err(error),
                    });
                }
            }
            FromExt::DescribeDevice { id, .. }
            | FromExt::DescribeEntity { id, .. }
            | FromExt::RemoveDevice { id, .. }
            | FromExt::RemoveEntity { id, .. }
            | FromExt::SetAvailability { id, .. }
            | FromExt::RecordHours { id, .. }
                if !self.is_protocol =>
            {
                let _ = self.out_tx.send(ToExt::Reply {
                    id,
                    error: Some(
                        "this extension contributes no protocol, so it has no devices".into(),
                    ),
                });
            }
            FromExt::StateReport { .. }
            | FromExt::SetWaiting { .. }
            | FromExt::SetAvailableActions { .. }
                if !self.is_protocol =>
            {
                tracing::warn!(%extension, "ignored a protocol message from an extension with no protocol");
            }
            other => return Some(other),
        }
        None
    }
}

/// Every entity's states since `since`, from Irori's own history, as the engine reads them.
fn own_history(
    core: &Core,
    format: u32,
    entities: &[EntityId],
    since: irori_types::Timestamp,
) -> serde_json::Value {
    let history: serde_json::Map<String, serde_json::Value> = entities
        .iter()
        .map(|entity| {
            let states: Vec<serde_json::Value> = core
                .history(entity, since)
                .iter()
                .filter_map(|state| format::state_for(format, state))
                .collect();
            (entity.as_str().to_owned(), json!(states))
        })
        .collect();
    serde_json::Value::Object(history)
}

async fn next_event(
    events: &mut Option<broadcast::Receiver<Event>>,
) -> Result<Event, broadcast::error::RecvError> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

/// A service call, with the error given the code the spec promises at its start.
async fn call(
    core: &Core,
    entity_id: &irori_types::EntityId,
    command: Command,
    context: Context,
) -> Result<(), String> {
    core.call_service(entity_id, command, context)
        .await
        .map_err(|error| {
            let code = match &error {
                CallError::UnknownEntity(_) => "unknown_entity",
                CallError::NotSupported(_) => "not_supported",
                CallError::NotRunning(_) => "not_running",
                CallError::Unavailable(_) => "unavailable",
                CallError::Failed(_) => "failed",
                CallError::Timeout => "timeout",
            };
            format!("{code}: {error}")
        })
}

/// The extension's page, as the shell lists it.
pub(crate) fn app_info(manifest: &ExtensionManifest) -> Option<AppInfo> {
    manifest.app().map(|app| AppInfo {
        label: app.label.clone(),
        entry: app.entry.clone(),
        api: manifest.permissions.api.clone(),
        entity_format: manifest.extension.entity_format,
        users: app.users,
    })
}

/// Environment for the extension's process beyond `IRORI_EXTENSION_DATA`: the config directory,
/// when its permissions name it.
pub(crate) fn process_env(core: &Core, manifest: &ExtensionManifest) -> Vec<(String, PathBuf)> {
    let wants_config = manifest.permissions.host_fs.iter().any(|path| {
        let path = path.as_str();
        path == "$CONFIG" || path.starts_with("$CONFIG/")
    });
    match core.config_dir() {
        Some(dir) if wants_config => {
            let dir = std::path::absolute(&dir).unwrap_or(dir);
            vec![("IRORI_CONFIG_DIR".to_owned(), dir)]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> EngineLink {
        engine_reading(1)
    }

    fn engine_reading(entity_format: u32) -> EngineLink {
        let manifest = irori_protocol::parse_manifest(&format!(
            r#"
            [extension]
            id = "rules"
            name = "Rules"
            version = "0.1.0"
            irori = ">=0.0.0"
            entity_format = {entity_format}
            "#
        ))
        .expect("a manifest");
        EngineLink::new(&manifest)
    }

    fn heater_state(mode: &str) -> Box<EntityState> {
        Box::new(
            serde_json::from_value(json!({
                "entity_id": "water_heater.tank", "availability": "available",
                "state": {"kind": "water_heater", "operation_mode": mode},
                "last_changed": "2026-11-01T08:21:54Z", "last_updated": "2026-11-01T08:21:54Z",
                "last_reported": "2026-11-01T08:21:54Z",
                "context": {"id": "01K5B2Q7M0N1P2Q3R4S5T6V7W8",
                            "origin": {"type": "device", "protocol": "echonet"}}
            }))
            .expect("a state"),
        )
    }

    /// A water heater in a mode of its own (format 29) is never pushed to an engine that reads an
    /// older format: its parser would fail on the mode and stop the engine.
    #[test]
    fn a_heater_in_its_own_mode_is_not_pushed_to_an_older_engine() {
        let core = Core::new(std::sync::Arc::new(crate::SystemClock));
        let change = |old: Option<&str>, new: &str| Event::StateChanged {
            entity_id: EntityId::try_from("water_heater.tank").expect("id"),
            old_state: old.map(heater_state),
            new_state: heater_state(new),
        };
        let mut older = engine_reading(28);
        older.states = true;
        assert!(
            older
                .forward(&core, change(None, "manual_heating"))
                .is_none()
        );
        assert!(
            older
                .forward(&core, change(Some("manual_heating"), "eco"))
                .is_none(),
            "nor one leaving it"
        );
        assert!(
            older
                .forward(&core, change(Some("eco"), "electric"))
                .is_some()
        );

        let mut current = engine_reading(format::ENTITY_FORMAT);
        current.states = true;
        assert!(matches!(
            current.forward(&core, change(None, "manual_heating")),
            Some(ToExt::StateChanged { .. })
        ));
    }

    /// An engine that fell behind the home's events is told to read the home again, and how
    /// many events it wasn't sent, so it can say what it may have missed (issue #97).
    #[tokio::test]
    async fn an_engine_that_falls_behind_is_told_how_much_it_missed() {
        let core = Core::new(std::sync::Arc::new(crate::SystemClock));
        let (tx, rx) = broadcast::channel(2);
        let mut link = engine();
        link.events = Some(rx);
        link.states = true;
        for _ in 0..5 {
            tx.send(Event::SettingsChanged).expect("someone listens");
        }
        assert!(matches!(
            link.next_outgoing(&core).await,
            Some(ToExt::RegistryChanged { missed: Some(3) })
        ));
        // And the home page is told, so a person knows a flow may not have run.
        let told = core.fell_behind_since(irori_types::Timestamp::from_second(0).expect("epoch"));
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].lost, crate::behind::Lost::Automations);
        assert_eq!(told[0].spell.count, 3);
    }
}
