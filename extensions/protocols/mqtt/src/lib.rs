//! MQTT protocol with Home Assistant MQTT Discovery.
//!
//! Speaks to one external broker (`settings`), subscribing to `<discovery_prefix>/+/+/config`
//! and `<discovery_prefix>/+/+/+/config` and turning what it hears into devices and entities —
//! the same discovery convention Zigbee2MQTT, Tasmota, and ESPHome-over-MQTT already publish.
//! The parsing and translation logic itself lives in `irori-ha-discovery`, shared with the
//! `zigbee` protocol, which uses it against its own embedded broker.

mod broker;
pub mod settings;

use std::collections::{BTreeMap, BTreeSet};

use irori_ha_discovery::discovery::{AvailabilityTopic, EntityTopics};
use irori_ha_discovery::{discovery, map, state, topic};
use irori_protocol::{
    AvailabilityTarget, Health, IncomingCall, Protocol, ProtocolContext, ProtocolError,
    ServiceError,
};
use irori_types::{Availability, State, StateReport, UniqueId};
use tokio::time::Instant;

use crate::broker::{BrokerEvent, Connectivity, Message, Publisher};
use crate::settings::Settings;

/// The MQTT protocol.
#[derive(Debug)]
pub struct Mqtt;

impl Protocol for Mqtt {
    type Config = Settings;
    const MANIFEST: &'static str = include_str!("../irori-extension.toml");
    const ICON: Option<&'static str> = Some(include_str!("../icon.svg"));

    async fn run(settings: Settings, ctx: ProtocolContext) -> Result<(), ProtocolError> {
        run(settings, ctx).await
    }
}

/// What's tracked about one entity Irori knows about: enough to decode its state and encode a
/// service call to it.
#[derive(Debug, Clone)]
struct Entity {
    topics: EntityTopics,
    /// The last state successfully decoded for this entity, if any — the default light schema
    /// splits on/off and brightness across two topics, so decoding one needs what the other last
    /// reported (`irori_ha_discovery::state::decode`'s own `previous` parameter).
    last_state: Option<State>,
    /// The last state it reported while on, for a `turn_on` that goes back to it (a
    /// thermostat's mode).
    last_on: Option<State>,
}

#[derive(Debug, Default)]
struct Registry {
    /// What the broker's discovery configs offer that Irori has no entity kind for yet, listed
    /// on their devices (`docs/specs/protocols.md` §6.7).
    unmodeled: irori_ha_discovery::unmodeled::Tracker,
    entities: BTreeMap<UniqueId, Entity>,
    /// Which entity a discovery config topic described, so a later empty (retained-removed)
    /// payload on the same topic knows what to remove.
    config_topics: BTreeMap<String, UniqueId>,
    /// A state or brightness-state topic -> the entities it might be reporting for. Almost
    /// always one, but nothing stops two entities from sharing a topic.
    state_topics: BTreeMap<String, Vec<UniqueId>>,
    /// An availability topic -> its payload strings and the entities it speaks for.
    /// By topic: every entity listening on it, each with its own pair of payload words
    /// (`irori_ha_discovery::discovery::Listener` says why the pair isn't the topic's).
    availability_topics: BTreeMap<String, Vec<discovery::Listener>>,
}

async fn run(settings: Settings, mut ctx: ProtocolContext) -> Result<(), ProtocolError> {
    let (broker, mut events, broker_task) = broker::connect(&settings);
    broker
        .subscribe(&format!("{}/+/+/config", settings.discovery_prefix))
        .await
        .map_err(ProtocolError::new)?;
    broker
        .subscribe(&format!("{}/+/+/+/config", settings.discovery_prefix))
        .await
        .map_err(ProtocolError::new)?;

    let mut registry = Registry::default();
    let mut health = ConnectionHealth::new();
    ctx.set_health(health.shown.clone()).await;

    let outcome = loop {
        let steady_at = health.clears_at;
        tokio::select! {
            call = ctx.next_call() => {
                let Some(incoming) = call else { break Ok(()) };
                route(incoming, &registry, &broker).await;
            }
            // Not while events are waiting: one of them may be the connection dropping again,
            // and showing Running first would only flash it on the card.
            () = until(steady_at), if events.is_empty() => {
                if let Some(shown) = health.due(Instant::now()) {
                    ctx.set_health(shown).await;
                }
            }
            event = events.recv() => {
                let change = match event {
                    Some(BrokerEvent::Message(message)) => {
                        apply(message, &settings, &mut registry, &broker, &ctx).await;
                        None
                    }
                    Some(BrokerEvent::Connectivity(Connectivity::Connected)) => {
                        health.connected(Instant::now())
                    }
                    Some(BrokerEvent::Connectivity(Connectivity::Disconnected(reason))) => {
                        health.lost(reason)
                    }
                    None => break Err(ProtocolError::new("stopped listening to the broker")),
                };
                if let Some(shown) = change {
                    ctx.set_health(shown).await;
                }
            }
        }
    };

    drop(events);
    broker_task.abort();
    outcome
}

/// What the extension's card says about the broker connection. After a problem it stays
/// degraded, with the problem's reason, until the connection has held for
/// [`broker::STEADY_AFTER`]: a message too big to receive drops the connection again right after
/// each reconnect, and showing Running in between would only make the card flicker.
#[derive(Debug)]
struct ConnectionHealth {
    /// What was last shown.
    shown: Health,
    /// The problem being shown, kept until the connection has held long enough.
    problem: Option<String>,
    /// Whether it has ever connected. Failing to reach a broker that isn't up yet is shown, but
    /// isn't a problem to wait out once it is: the first connection shows Running at once.
    connected_before: bool,
    /// When the problem can be cleared, once reconnected.
    clears_at: Option<Instant>,
}

impl ConnectionHealth {
    fn new() -> Self {
        Self {
            shown: Health::Degraded("connecting to the broker".to_owned()),
            problem: None,
            connected_before: false,
            clears_at: None,
        }
    }

    /// Connected: Running straight away if nothing went wrong before, otherwise once it holds.
    fn connected(&mut self, now: Instant) -> Option<Health> {
        self.connected_before = true;
        if self.problem.is_some() {
            self.clears_at = Some(now + broker::STEADY_AFTER);
            None
        } else {
            self.show(Health::Running)
        }
    }

    fn lost(&mut self, reason: String) -> Option<Health> {
        self.clears_at = None;
        if self.connected_before {
            self.problem = Some(reason.clone());
        }
        self.show(Health::Degraded(reason))
    }

    /// Running again, when the connection has held since [`Self::clears_at`] was set.
    fn due(&mut self, now: Instant) -> Option<Health> {
        if self.clears_at.is_some_and(|at| at <= now) {
            self.clears_at = None;
            self.problem = None;
            self.show(Health::Running)
        } else {
            None
        }
    }

    /// `health`, if it differs from what's shown.
    fn show(&mut self, health: Health) -> Option<Health> {
        if self.shown == health {
            None
        } else {
            self.shown = health.clone();
            Some(health)
        }
    }
}

/// Waits until `deadline`, or forever when there's none.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Applies one incoming broker message: a discovery config, a state report, an availability
/// change, or (harmlessly ignored here) Z2M's own bridge status — whichever it matches, if any.
async fn apply(
    message: Message,
    settings: &Settings,
    registry: &mut Registry,
    broker: &impl Publisher,
    ctx: &ProtocolContext,
) {
    if let Some(component) =
        topic::unsupported_component(&message.topic, &settings.discovery_prefix)
    {
        if registry
            .unmodeled
            .apply(&message.topic, component, &message.payload)
        {
            ctx.set_unmodeled(registry.unmodeled.list()).await;
        }
        return;
    }
    if let Some(discovered) = topic::parse(&message.topic, &settings.discovery_prefix) {
        describe(discovered, &message, registry, broker, ctx).await;
        return;
    }
    if let Some(listeners) = registry.availability_topics.get(&message.topic) {
        let text = String::from_utf8_lossy(&message.payload);
        // Two entities can share this topic and read its payloads differently, so each is
        // judged by its own words and the two answers are sent separately.
        let (available, unavailable) = discovery::resolve(listeners, text.trim());
        if !available.is_empty() {
            let _ = ctx
                .set_availability(
                    AvailabilityTarget::Entities(available),
                    Availability::Available,
                )
                .await;
        }
        if !unavailable.is_empty() {
            let _ = ctx
                .set_availability(
                    AvailabilityTarget::Entities(unavailable),
                    Availability::Unavailable,
                )
                .await;
        }
        return;
    }
    if let Some(unique_ids) = registry.state_topics.get(&message.topic).cloned() {
        for unique_id in unique_ids {
            let Some(entity) = registry.entities.get_mut(&unique_id) else {
                continue;
            };
            match state::decode(
                &entity.topics,
                &message.topic,
                &message.payload,
                entity.last_state.as_ref(),
            ) {
                Some(Ok(new_state)) => {
                    entity.last_state = Some(new_state.clone());
                    if state::is_on(&new_state) {
                        entity.last_on = Some(new_state.clone());
                    }
                    ctx.report_state(StateReport {
                        unique_id,
                        state: Some(new_state),
                        attributes: state::attributes(&entity.topics),
                        caused_by: None,
                        replayed: message.retained,
                    });
                }
                Some(Err(why)) => {
                    tracing::debug!(%unique_id, %why, "couldn't read a state report");
                }
                None => {}
            }
        }
    }
}

/// A discovery config topic fired: parse it, describe the device/entity, and (re)index its
/// topics so future messages on them are recognised.
///
/// An empty (retained-removed) payload is not taken as a removal (issue #95). Any client on
/// the broker can publish one — another tool re-pairing or renaming, a Zigbee2MQTT restart
/// with other settings, or someone spoofing it — so Irori stops listening for the entity and
/// marks it unavailable, and nothing else: it stays in the home with its name, room and
/// history until a person removes its device, and a config published again brings it back.
async fn describe(
    discovered: topic::DiscoveryTopic,
    message: &Message,
    registry: &mut Registry,
    broker: &impl Publisher,
    ctx: &ProtocolContext,
) {
    if message.payload.is_empty() {
        if registry.unmodeled.forget(&message.topic) {
            ctx.set_unmodeled(registry.unmodeled.list()).await;
        }
        if let Some(unique_id) = registry.config_topics.remove(&message.topic) {
            if let Some(old) = registry.entities.remove(&unique_id) {
                let listened = listened_to(&unique_id, &old.topics, registry);
                deindex(&unique_id, &old.topics, registry);
                unsubscribe_unused(listened, registry, broker).await;
            }
            if let Err(e) = ctx
                .set_availability(
                    AvailabilityTarget::Entities(vec![unique_id.clone()]),
                    Availability::Unavailable,
                )
                .await
            {
                tracing::warn!(%unique_id, error = %e, "couldn't mark a cleared entity unavailable");
            }
        }
        return;
    }
    let component = discovered.component.to_string();
    let parsed = match discovery::parse(discovered.component, &message.payload) {
        Ok(parsed) => parsed,
        Err(why) => {
            tracing::warn!(topic = %message.topic, %why, "skipping a discovery config Irori can't use");
            // Listed on its device with why, rather than gone without a word.
            if registry
                .unmodeled
                .refuse(&message.topic, &component, &message.payload, &why)
            {
                ctx.set_unmodeled(registry.unmodeled.list()).await;
            }
            return;
        }
    };

    if let Some(device) = map::device(&parsed)
        && let Err(e) = ctx.describe_device(device).await
    {
        tracing::warn!(error = %e, "the core refused a device");
        return;
    }
    let unique_id = parsed.unique_id.clone();
    let entity_description = map::entity(&parsed, &discovered.object_id);
    if let Err(e) = ctx.describe_entity(entity_description).await {
        tracing::warn!(%unique_id, error = %e, "the core refused an entity");
        if registry
            .unmodeled
            .refuse(&message.topic, &component, &message.payload, &e.to_string())
        {
            ctx.set_unmodeled(registry.unmodeled.list()).await;
        }
        return;
    }
    // Used now: if it was listed as refused, it isn't any more.
    if registry.unmodeled.forget(&message.topic) {
        ctx.set_unmodeled(registry.unmodeled.list()).await;
    }

    // A redescribe (the same entity's discovery config firing again, e.g. Z2M republishing on
    // its own restart) must drop this entity's old topic-index entries first — otherwise a topic
    // it no longer uses keeps reporting for it, and one it still uses ends up listed twice.
    let (last_state, last_on, listened) = if let Some(old) = registry.entities.remove(&unique_id) {
        let listened = listened_to(&unique_id, &old.topics, registry);
        deindex(&unique_id, &old.topics, registry);
        (old.last_state, old.last_on, listened)
    } else {
        (None, None, BTreeSet::new())
    };

    for (topic, _) in state::topics_of(&unique_id, &parsed.topics) {
        registry
            .state_topics
            .entry(topic.clone())
            .or_default()
            .push(unique_id.clone());
        let _ = broker.subscribe(&topic).await;
    }
    for AvailabilityTopic {
        topic,
        payload_available,
        payload_not_available,
    } in parsed.availability
    {
        registry
            .availability_topics
            .entry(topic.clone())
            .or_default()
            .push(discovery::Listener {
                unique_id: unique_id.clone(),
                payload_available,
                payload_not_available,
            });
        let _ = broker.subscribe(&topic).await;
    }
    // Only what the new config dropped: a topic it still uses stays subscribed.
    unsubscribe_unused(listened, registry, broker).await;
    registry
        .config_topics
        .insert(message.topic.clone(), unique_id.clone());
    registry.entities.insert(
        unique_id,
        Entity {
            topics: parsed.topics,
            last_state,
            last_on,
        },
    );
}

/// Drops `unique_id`'s entries from the topic indexes — shared by the redescribe and removal
/// paths in `describe`, so an entity that's redescribed or cleared always loses its old ones.
/// Left in place, a topic it no longer uses would keep reporting for it, and one it still uses
/// would end up listed (and so double-processed) twice.
///
/// `config_topics` is included. A discovery config can move to a new topic while keeping the
/// same `unique_id`. The old topic would still point here, and a later empty payload on it —
/// the broker dropping the retained message it replaced — would delete the entity now described
/// by the new topic.
fn deindex(unique_id: &UniqueId, old_topics: &EntityTopics, registry: &mut Registry) {
    for (topic, _) in state::topics_of(unique_id, old_topics) {
        if let Some(ids) = registry.state_topics.get_mut(&topic) {
            ids.retain(|id| id != unique_id);
            if ids.is_empty() {
                registry.state_topics.remove(&topic);
            }
        }
    }
    for listeners in registry.availability_topics.values_mut() {
        listeners.retain(|listener| &listener.unique_id != unique_id);
    }
    registry
        .availability_topics
        .retain(|_, listeners| !listeners.is_empty());
    registry.config_topics.retain(|_, id| id != unique_id);
}

/// The state and availability topics `unique_id` listens on, by the indexes.
fn listened_to(
    unique_id: &UniqueId,
    topics: &EntityTopics,
    registry: &Registry,
) -> BTreeSet<String> {
    let mut listened: BTreeSet<String> = state::topics_of(unique_id, topics)
        .into_iter()
        .map(|(topic, _)| topic)
        .collect();
    for (topic, listeners) in &registry.availability_topics {
        if listeners
            .iter()
            .any(|listener| &listener.unique_id == unique_id)
        {
            listened.insert(topic.clone());
        }
    }
    listened
}

/// Unsubscribes each of `topics` that no entity listens on any more, so the broker stops sending
/// it and it isn't subscribed to again after the next reconnect.
async fn unsubscribe_unused(
    topics: BTreeSet<String>,
    registry: &Registry,
    broker: &impl Publisher,
) {
    for topic in topics {
        if !registry.state_topics.contains_key(&topic)
            && !registry.availability_topics.contains_key(&topic)
        {
            let _ = broker.unsubscribe(&topic).await;
        }
    }
}

/// Sends a service call to the broker for the entity it belongs to.
async fn route(incoming: IncomingCall, registry: &Registry, broker: &impl Publisher) {
    let Some(entity) = registry.entities.get(&incoming.call.unique_id) else {
        let why = format!(
            "`{}` belongs to a device that Irori is not tracking",
            incoming.call.unique_id
        );
        incoming.reply(Err(ServiceError::unavailable(why)));
        return;
    };
    let messages = match state::encode_with(
        &entity.topics,
        &incoming.call.service,
        entity.last_on.as_ref(),
    ) {
        Ok(messages) => messages,
        Err(why) => {
            incoming.reply(Err(ServiceError::failed(why)));
            return;
        }
    };
    for message in messages {
        if let Err(why) = broker.publish(&message.topic, message.payload, false).await {
            incoming.reply(Err(ServiceError::unavailable(why)));
            return;
        }
    }
    incoming.reply(Ok(()));
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use irori_ha_discovery::topic::Component;
    use irori_protocol::host;
    use irori_types::{LightTurnOn, Service, ServiceCall};
    use tokio::sync::mpsc;

    use super::*;
    use irori_ha_discovery::discovery::LightTopics;

    /// One call to [`FakePublisher::publish`]: the topic, payload, and retain flag it was given.
    type Published = (String, Vec<u8>, bool);

    /// Records what it was asked to publish/subscribe, instead of touching a real broker.
    #[derive(Debug, Default, Clone)]
    struct FakePublisher {
        published: Arc<Mutex<Vec<Published>>>,
        subscribed: Arc<Mutex<Vec<String>>>,
        unsubscribed: Arc<Mutex<Vec<String>>>,
    }

    impl Publisher for FakePublisher {
        async fn publish(&self, topic: &str, payload: Vec<u8>, retain: bool) -> Result<(), String> {
            self.published
                .lock()
                .expect("not poisoned")
                .push((topic.to_owned(), payload, retain));
            Ok(())
        }

        async fn subscribe(&self, topic: &str) -> Result<(), String> {
            self.subscribed
                .lock()
                .expect("not poisoned")
                .push(topic.to_owned());
            Ok(())
        }

        async fn unsubscribe(&self, topic: &str) -> Result<(), String> {
            self.unsubscribed
                .lock()
                .expect("not poisoned")
                .push(topic.to_owned());
            Ok(())
        }
    }

    fn settings() -> Settings {
        serde_json::from_value(serde_json::json!({ "host": "test-broker.local" })).expect("valid")
    }

    fn message(topic: &str, payload: &[u8]) -> Message {
        Message {
            topic: topic.to_owned(),
            payload: payload.to_vec(),
            retained: false,
        }
    }

    /// Answers every op the tests below produce, so `describe`/`apply`/`route` never block
    /// waiting for a core that isn't there.
    fn drain_ops(mut ops: mpsc::Receiver<host::Op>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(op) = ops.recv().await {
                match op {
                    host::Op::DescribeDevice(_, reply)
                    | host::Op::DescribeEntity(_, reply)
                    | host::Op::RemoveDevice(_, reply)
                    | host::Op::RemoveEntity(_, reply)
                    | host::Op::SetAvailability(_, _, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    host::Op::SetHealth(_)
                    | host::Op::SetWaiting(_)
                    | host::Op::SetUnmodeled(_)
                    | host::Op::SuggestLayout(_)
                    | host::Op::SetNetworks(_)
                    | host::Op::SetActionOpen(_, _)
                    | host::Op::SetAvailableActions(_)
                    | host::Op::RecordHours(_, _, _) => {}
                    host::Op::Load(_, reply) => {
                        let _ = reply.send(Ok(None));
                    }
                    host::Op::Store(_, _, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        })
    }

    const Z2M_LIGHT: &[u8] = br#"{
        "unique_id": "0x0017880104e45520_light",
        "device": { "identifiers": ["0x0017880104e45520"], "name": "Living room lamp" },
        "schema": "json",
        "state_topic": "zigbee2mqtt/Living room lamp",
        "command_topic": "zigbee2mqtt/Living room lamp/set",
        "availability_topic": "zigbee2mqtt/bridge/state"
    }"#;

    #[tokio::test]
    async fn a_discovery_config_describes_a_device_and_entity_and_subscribes_its_topics() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();

        let topic = "homeassistant/light/0x0017880104e45520_light/config";
        let discovered = topic::parse(topic, "homeassistant").expect("a discovery topic");
        assert_eq!(discovered.component, Component::Light);
        describe(
            discovered,
            &message(topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        let unique_id = UniqueId::try_from("0x0017880104e45520_light").expect("valid");
        assert!(registry.entities.contains_key(&unique_id));
        assert!(
            registry
                .state_topics
                .get("zigbee2mqtt/Living room lamp")
                .is_some_and(|ids| ids.contains(&unique_id))
        );
        assert!(
            publisher
                .subscribed
                .lock()
                .expect("not poisoned")
                .iter()
                .any(|t| t == "zigbee2mqtt/Living room lamp")
        );
    }

    /// What the extension asked of the core, in short, for the tests that care.
    fn record_ops(
        mut ops: mpsc::Receiver<host::Op>,
    ) -> (
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (forward, rest) = mpsc::channel(64);
        let drain = drain_ops(rest);
        let log = seen.clone();
        let task = tokio::spawn(async move {
            while let Some(op) = ops.recv().await {
                let said = match &op {
                    host::Op::RemoveEntity(id, _) => format!("remove_entity {id}"),
                    host::Op::RemoveDevice(id, _) => format!("remove_device {id}"),
                    host::Op::SetAvailability(
                        AvailabilityTarget::Entities(ids),
                        availability,
                        _,
                    ) => {
                        format!("{availability:?} {ids:?}")
                    }
                    _ => String::new(),
                };
                if !said.is_empty() {
                    log.lock().expect("not poisoned").push(said);
                }
                if forward.send(op).await.is_err() {
                    break;
                }
            }
            drop(drain);
        });
        (task, seen)
    }

    /// Issue #95: an empty config is anybody's to publish, so it never removes anything. The
    /// entity stops being listened for and is marked unavailable; the core keeps it.
    #[tokio::test]
    async fn an_empty_payload_on_a_known_config_topic_marks_the_entity_unavailable() {
        let (ctx, host) = host::connect();
        let (_drain, seen) = record_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let topic = "homeassistant/light/0x0017880104e45520_light/config";
        let discovered = topic::parse(topic, "homeassistant").expect("a discovery topic");
        describe(
            discovered.clone(),
            &message(topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert_eq!(registry.entities.len(), 1);

        describe(
            discovered,
            &message(topic, b""),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert!(
            registry.entities.is_empty(),
            "no longer listened for once its config goes empty"
        );
        let seen = seen.lock().expect("not poisoned").clone();
        assert!(
            !seen.iter().any(|op| op.starts_with("remove_")),
            "nothing is removed: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|op| op.starts_with("Unavailable") && op.contains("0x0017880104e45520_light")),
            "it is marked unavailable: {seen:?}"
        );
        assert!(
            registry.state_topics.is_empty(),
            "a removed entity's state topics shouldn't linger and double-report if reused: {:?}",
            registry.state_topics
        );
        assert!(
            registry.availability_topics.is_empty(),
            "a removed entity's availability topics shouldn't linger either: {:?}",
            registry.availability_topics
        );
    }

    /// The same device can be republished under a new discovery topic (a retained move). The old
    /// topic's later empty payload is the broker forgetting the message it replaced, not a
    /// request to delete the device that now lives on the new topic.
    #[tokio::test]
    async fn a_config_that_moves_topics_survives_the_old_topic_being_cleared() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let old_topic = "homeassistant/light/0x0017880104e45520_light/config";
        let new_topic = "homeassistant/light/living_room_lamp/config";
        let unique_id = UniqueId::try_from("0x0017880104e45520_light").expect("valid");

        describe(
            topic::parse(old_topic, "homeassistant").expect("valid"),
            &message(old_topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        describe(
            topic::parse(new_topic, "homeassistant").expect("valid"),
            &message(new_topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert_eq!(
            registry.config_topics.get(new_topic),
            Some(&unique_id),
            "the new topic is the one that describes it now"
        );
        assert!(
            !registry.config_topics.contains_key(old_topic),
            "the old topic must not still point at it: {:?}",
            registry.config_topics
        );

        describe(
            topic::parse(old_topic, "homeassistant").expect("valid"),
            &message(old_topic, b""),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert!(
            registry.entities.contains_key(&unique_id),
            "clearing the topic it moved away from must not delete it"
        );

        describe(
            topic::parse(new_topic, "homeassistant").expect("valid"),
            &message(new_topic, b""),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        assert!(
            registry.entities.is_empty(),
            "the topic it lives on still removes it"
        );
    }

    #[tokio::test]
    async fn a_component_irori_has_no_kind_for_is_listed_on_its_device() {
        let (ctx, mut host) = host::connect();
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let topic = "homeassistant/camera/0x1234/porch/config";
        let robot = br#"{"unique_id": "0x1234_porch", "name": "Porch",
            "device": {"identifiers": ["0x1234"], "name": "Porch camera"}}"#;
        apply(
            message(topic, robot),
            &settings(),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        let Some(host::Op::SetUnmodeled(listed)) = host.ops.recv().await else {
            panic!("the camera should be listed");
        };
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].platform.as_str(), "camera");
        assert!(
            registry.entities.is_empty(),
            "and not described as an entity"
        );

        // Removed from the broker, it's off the list.
        apply(
            message(topic, b""),
            &settings(),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        let Some(host::Op::SetUnmodeled(listed)) = host.ops.recv().await else {
            panic!("the list should be sent again");
        };
        assert!(listed.is_empty());
    }

    /// A config of a kind Irori has that it can't use is listed with why, not dropped.
    #[tokio::test]
    async fn a_config_irori_cannot_use_is_listed_with_why() {
        let (ctx, mut host) = host::connect();
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let topic = "homeassistant/number/panel/level/config";
        let jinja = br#"{"unique_id": "level", "name": "Level", "command_topic": "panel/set",
            "command_template": "{\"level\": {{ value * 10 }}}"}"#;
        apply(
            message(topic, jinja),
            &settings(),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        let Some(host::Op::SetUnmodeled(listed)) = host.ops.recv().await else {
            panic!("the number should be listed");
        };
        assert_eq!(listed[0].platform.as_str(), "number");
        assert!(
            listed[0]
                .reason
                .as_deref()
                .is_some_and(|why| why.contains("command_template"))
        );
        apply(
            message(topic, b""),
            &settings(),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        let Some(host::Op::SetUnmodeled(listed)) = host.ops.recv().await else {
            panic!("the list should be sent again");
        };
        assert!(listed.is_empty());
    }

    /// A retained message delivered on subscribing is what was last said, not news: an event's
    /// report says so, so a remote's last press isn't pressed again on every reconnect.
    #[tokio::test]
    async fn a_retained_message_is_reported_as_a_replay() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let config_topic = "homeassistant/event/remote/config";
        describe(
            topic::parse(config_topic, "homeassistant").expect("valid"),
            &message(
                config_topic,
                br#"{"unique_id": "remote_action", "name": "Remote", "state_topic": "remote/state",
                    "event_types": ["single", "double"]}"#,
            ),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        for retained in [true, false] {
            apply(
                Message {
                    retained,
                    ..message("remote/state", br#"{"event_type": "double"}"#)
                },
                &settings(),
                &mut registry,
                &publisher,
                &ctx,
            )
            .await;
        }
        host.reports.ready().await;
        let reports = host.reports.drain();
        assert_eq!(
            reports.iter().map(|r| r.replayed).collect::<Vec<_>>(),
            [true, false]
        );
    }

    #[tokio::test]
    async fn a_state_message_reports_to_the_core() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let config_topic = "homeassistant/light/0x0017880104e45520_light/config";
        describe(
            topic::parse(config_topic, "homeassistant").expect("valid"),
            &message(config_topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        apply(
            message(
                "zigbee2mqtt/Living room lamp",
                br#"{"state":"ON","brightness":200}"#,
            ),
            &settings(),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        host.reports.ready().await;
        let reports = host.reports.drain();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].unique_id.as_str(), "0x0017880104e45520_light");
    }

    #[tokio::test]
    async fn a_brightness_only_report_keeps_the_previous_on_state() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let unique_id = UniqueId::try_from("tasmota_light").expect("valid");
        registry.entities.insert(
            unique_id.clone(),
            Entity {
                topics: EntityTopics::Light(LightTopics::Default {
                    state_topic: Some("t/POWER".to_owned()),
                    command_topic: "t/cmnd/POWER".to_owned(),
                    payload_on: "ON".to_owned(),
                    payload_off: "OFF".to_owned(),
                    brightness_state_topic: Some("t/RESULT".to_owned()),
                    brightness_command_topic: Some("t/cmnd/Dimmer".to_owned()),
                    brightness_scale: 100,
                }),
                last_state: None,
                last_on: None,
            },
        );
        registry
            .state_topics
            .insert("t/POWER".to_owned(), vec![unique_id.clone()]);
        registry
            .state_topics
            .insert("t/RESULT".to_owned(), vec![unique_id.clone()]);

        apply(
            message("t/POWER", b"ON"),
            &settings(),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        host.reports.ready().await;
        let _ = host.reports.drain();

        // A brightness-only report shouldn't force the light on/off — it keeps the entity's own
        // last-known `on` from the earlier report on the separate on/off topic.
        apply(
            message("t/RESULT", b"50"),
            &settings(),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        host.reports.ready().await;
        let reports = host.reports.drain();
        assert_eq!(reports.len(), 1);
        let State::Light(second) = reports[0].state.clone().expect("a light state") else {
            panic!("expected a light state");
        };
        assert!(second.on);
        assert_eq!(second.brightness, Some(128)); // 50/100 * 255, rounded
    }

    #[tokio::test]
    async fn redescribing_an_entity_doesnt_leave_duplicate_topic_index_entries() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let config_topic = "homeassistant/light/0x0017880104e45520_light/config";
        for _ in 0..2 {
            describe(
                topic::parse(config_topic, "homeassistant").expect("valid"),
                &message(config_topic, Z2M_LIGHT),
                &mut registry,
                &publisher,
                &ctx,
            )
            .await;
        }

        assert_eq!(
            registry
                .state_topics
                .get("zigbee2mqtt/Living room lamp")
                .map(Vec::len),
            Some(1),
            "the same entity shouldn't be indexed twice under the same topic"
        );
        assert_eq!(
            registry
                .availability_topics
                .get("zigbee2mqtt/bridge/state")
                .map(Vec::len),
            Some(1)
        );
    }

    #[tokio::test]
    async fn an_availability_message_marks_the_entity_unavailable() {
        let (ctx, host) = host::connect();
        let described = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&described);
        let mut ops = host.ops;
        let _drain = tokio::spawn(async move {
            while let Some(op) = ops.recv().await {
                match op {
                    host::Op::SetAvailability(_, availability, reply) => {
                        if availability == Availability::Unavailable {
                            counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        let _ = reply.send(Ok(()));
                    }
                    host::Op::DescribeDevice(_, reply)
                    | host::Op::DescribeEntity(_, reply)
                    | host::Op::RemoveDevice(_, reply)
                    | host::Op::RemoveEntity(_, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    host::Op::SetHealth(_)
                    | host::Op::SetWaiting(_)
                    | host::Op::SetUnmodeled(_)
                    | host::Op::SuggestLayout(_)
                    | host::Op::SetNetworks(_)
                    | host::Op::SetActionOpen(_, _)
                    | host::Op::SetAvailableActions(_)
                    | host::Op::RecordHours(_, _, _) => {}
                    host::Op::Load(_, reply) => {
                        let _ = reply.send(Ok(None));
                    }
                    host::Op::Store(_, _, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        });
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let config_topic = "homeassistant/light/0x0017880104e45520_light/config";
        describe(
            topic::parse(config_topic, "homeassistant").expect("valid"),
            &message(config_topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        apply(
            message("zigbee2mqtt/bridge/state", b"offline"),
            &settings(),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        // Give the drain task a turn; it's driven by the same channel `apply` just sent on.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(described.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_service_call_publishes_the_right_json_schema_command() {
        let registry = {
            let mut registry = Registry::default();
            registry.entities.insert(
                UniqueId::try_from("0x0017880104e45520_light").expect("valid"),
                Entity {
                    topics: EntityTopics::Light(LightTopics::Json {
                        state_topic: "zigbee2mqtt/Living room lamp".to_owned(),
                        command_topic: "zigbee2mqtt/Living room lamp/set".to_owned(),
                    }),
                    last_state: None,
                    last_on: None,
                },
            );
            registry
        };
        let publisher = FakePublisher::default();
        let (incoming, answer) = host::incoming_call(ServiceCall {
            unique_id: UniqueId::try_from("0x0017880104e45520_light").expect("valid"),
            service: Service::LightTurnOn(LightTurnOn {
                brightness: Some(128),
                color_temp_kelvin: None,
                rgb: None,
            }),
            context: irori_types::Context {
                id: irori_types::ContextId::try_from("01K5B2Q9A1B2C3D4E5F6G7H8J9").expect("valid"),
                parent_id: None,
                origin: irori_types::Origin::System,
            },
        });

        route(incoming, &registry, &publisher).await;

        let answered = answer.await.expect("answered rather than dropped");
        assert_eq!(answered, Ok(()));
        let published = publisher.published.lock().expect("not poisoned");
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].0, "zigbee2mqtt/Living room lamp/set");
        assert_eq!(published[0].1, br#"{"brightness":128,"state":"ON"}"#);
    }

    #[tokio::test]
    async fn a_service_call_for_an_unknown_entity_is_unavailable() {
        let registry = Registry::default();
        let publisher = FakePublisher::default();
        let (incoming, answer) = host::incoming_call(ServiceCall {
            unique_id: UniqueId::try_from("nobody_home").expect("valid"),
            service: Service::SwitchTurnOn,
            context: irori_types::Context {
                id: irori_types::ContextId::try_from("01K5B2Q9A1B2C3D4E5F6G7H8J9").expect("valid"),
                parent_id: None,
                origin: irori_types::Origin::System,
            },
        });

        route(incoming, &registry, &publisher).await;

        let answered = answer.await.expect("answered rather than dropped");
        assert!(
            matches!(answered, Err(ref e) if e.code == irori_protocol::ServiceErrorCode::Unavailable),
            "got {answered:?}"
        );
    }

    #[test]
    fn the_first_connection_shows_running_straight_away() {
        let mut health = ConnectionHealth::new();
        assert_eq!(health.connected(Instant::now()), Some(Health::Running));
        assert_eq!(health.clears_at, None);
    }

    #[test]
    fn after_a_problem_the_card_stays_degraded_until_the_connection_holds() {
        let start = Instant::now();
        let mut health = ConnectionHealth::new();
        health.connected(start);
        let reason = "a message of 51 KB is over the 10 KB limit".to_owned();
        assert_eq!(
            health.lost(reason.clone()),
            Some(Health::Degraded(reason.clone()))
        );

        // Reconnected, then the same message drops it again before 30 s: still degraded with the
        // same reason, and nothing new to show.
        assert_eq!(health.connected(start), None);
        assert_eq!(health.due(start + Duration::from_secs(10)), None);
        assert_eq!(health.lost(reason.clone()), None);
        assert_eq!(health.clears_at, None);
        assert_eq!(health.due(start + Duration::from_secs(60)), None);

        // Reconnected and held for 30 s: Running.
        let later = start + Duration::from_secs(100);
        assert_eq!(health.connected(later), None);
        assert_eq!(health.due(later + Duration::from_secs(29)), None);
        assert_eq!(
            health.due(later + broker::STEADY_AFTER),
            Some(Health::Running)
        );
        assert_eq!(health.problem, None);
    }

    #[test]
    fn a_broker_that_isnt_up_yet_shows_running_as_soon_as_it_connects() {
        let mut health = ConnectionHealth::new();
        let reason = "the broker connection dropped or failed (refused)".to_owned();
        assert_eq!(health.lost(reason.clone()), Some(Health::Degraded(reason)));
        assert_eq!(health.connected(Instant::now()), Some(Health::Running));
        assert_eq!(health.clears_at, None);
    }

    #[tokio::test]
    async fn topics_no_entity_uses_any_more_are_unsubscribed() {
        let (ctx, host) = host::connect();
        let _drain = drain_ops(host.ops);
        let publisher = FakePublisher::default();
        let mut registry = Registry::default();
        let topic = "homeassistant/light/0x0017880104e45520_light/config";
        let discovered = topic::parse(topic, "homeassistant").expect("a discovery topic");
        describe(
            discovered.clone(),
            &message(topic, Z2M_LIGHT),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;

        // Renamed in Z2M: the state topic moves, the availability topic stays.
        let renamed = std::str::from_utf8(Z2M_LIGHT)
            .expect("utf-8")
            .replace("zigbee2mqtt/Living room lamp", "zigbee2mqtt/Lounge lamp");
        describe(
            discovered.clone(),
            &message(topic, renamed.as_bytes()),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        let unsubscribed = |publisher: &FakePublisher| {
            publisher.unsubscribed.lock().expect("not poisoned").clone()
        };
        assert_eq!(
            unsubscribed(&publisher),
            ["zigbee2mqtt/Living room lamp"],
            "only the topic the new config dropped"
        );

        describe(
            discovered,
            &message(topic, b""),
            &mut registry,
            &publisher,
            &ctx,
        )
        .await;
        let mut gone = unsubscribed(&publisher);
        gone.sort();
        assert_eq!(
            gone,
            [
                "zigbee2mqtt/Living room lamp",
                "zigbee2mqtt/Lounge lamp",
                "zigbee2mqtt/bridge/state",
            ]
        );
    }
}
