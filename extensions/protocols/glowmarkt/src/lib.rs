//! UK smart meters through Hildebrand Glow (Glowmarkt).
//!
//! Discovers virtual entities and their active whole-house electricity (and gas, where present)
//! `kWh` resources from `api.glowmarkt.com`, polls hourly (`PT1H`) readings over a 48-hour
//! lookback window, and stores every reading at the hour it belongs to via
//! [`ProtocolContext::record_hours`] so late-arriving UK DCC readings land in the right hour.

pub mod cloud;
pub mod map;
pub mod network;
pub mod settings;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use irori_cloud::{Backoff, Budget, Period};
use irori_protocol::{
    AvailabilityTarget, Health, Incoming, IncomingHistory, Past, Protocol, ProtocolContext,
    ProtocolError, ServiceError,
};
use irori_types::{Availability, UniqueId};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::cloud::{Cloud, CloudError, Session, VirtualEntity};
use crate::map::Fuel;
use crate::settings::Settings;

/// The Hildebrand Glow (Glowmarkt) protocol.
#[derive(Debug)]
pub struct Glowmarkt;

impl Protocol for Glowmarkt {
    type Config = Settings;
    const MANIFEST: &'static str = include_str!("../irori-extension.toml");
    const ICON: Option<&'static str> = Some(include_str!("../icon.svg"));

    async fn run(settings: Settings, ctx: ProtocolContext) -> Result<(), ProtocolError> {
        let cloud = match settings.account() {
            Some(account) => {
                let http =
                    cloud::http_client(concat!("irori-glowmarkt/", env!("CARGO_PKG_VERSION")))
                        .map_err(|error| ProtocolError::new(format!("no HTTPS client: {error}")))?;
                let base_url = std::env::var("IRORI_GLOWMARKT_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| cloud::API_BASE.to_owned());
                Some(Cloud::new(http, base_url, account))
            }
            None => None,
        };
        let timing = Timing::real(&settings);
        drive(settings, ctx, cloud, timing).await
    }
}

/// Timing parameters. Tests override these to run without waiting minutes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// Minimum interval between polling rounds.
    pub poll_floor: Duration,
    /// How often to re-discover virtual entities and resources.
    pub relist: Duration,
    /// Lookback window (seconds) fetched on every poll so late-arriving DCC readings are
    /// backfilled into the hours they belong to.
    pub lookback_secs: u64,
    /// Optional upper bound on inter-poll wait (used only by tests so they don't sleep for
    /// minutes waiting for daily budget pacing).
    pub pace_cap: Option<Duration>,
    /// Current time in Unix seconds UTC.
    pub now: fn() -> u64,
}

impl Timing {
    fn real(settings: &Settings) -> Self {
        Self {
            poll_floor: Duration::from_secs(u64::from(settings.poll_interval_minutes) * 60),
            relist: Duration::from_secs(6 * 3600),
            lookback_secs: 48 * 3600,
            pace_cap: None,
            now: unix_now,
        }
    }
}

const LEDGER_KEY: &str = "ledger";
const SIGN_INS_A_DAY: u64 = 12;
const HISTORY_RESERVE: u64 = 10;
const REFUSALS_BEFORE_UNAVAILABLE: u32 = 3;

/// Private state persisted across restarts via [`ProtocolContext::store`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ledger {
    budget: Budget,
    sign_ins: Budget,
    #[serde(default)]
    session: Option<Session>,
    /// Username the cached session belongs to, so switching accounts discards the old token.
    #[serde(default)]
    session_for: Option<String>,
}

/// One discovered energy resource mapped to an Irori sensor entity.
#[derive(Debug, Clone)]
struct TrackedResource {
    resource_id: String,
    entity_unique_id: UniqueId,
}

struct State {
    ctx: ProtocolContext,
    cloud: Cloud,
    timing: Timing,
    ledger: Ledger,
    virtual_entities: Vec<VirtualEntity>,
    resources: Vec<TrackedResource>,
    /// Lookup from entity `unique_id` string to Glowmarkt `resource_id`, for `Incoming::History`.
    by_entity: BTreeMap<String, String>,
    last_list: Option<Instant>,
    backoff: Backoff,
    consecutive_failures: u32,
    devices_available: bool,
    auth_failed: bool,
    last_health: Option<Health>,
}

pub(crate) async fn drive(
    settings: Settings,
    mut ctx: ProtocolContext,
    cloud: Option<Cloud>,
    timing: Timing,
) -> Result<(), ProtocolError> {
    let Some(cloud) = cloud else {
        ctx.set_health(Health::Degraded(
            "Enter your Hildebrand Glow username and password in Settings".into(),
        ))
        .await;
        while let Some(incoming) = ctx.next().await {
            reply_unconfigured(incoming);
        }
        return Ok(());
    };

    let now = (timing.now)();
    let ledger = load_ledger(&ctx, &settings, cloud.account().username.as_str(), now).await;

    let mut state = State {
        ctx,
        cloud,
        timing,
        ledger,
        virtual_entities: Vec::new(),
        resources: Vec::new(),
        by_entity: BTreeMap::new(),
        last_list: None,
        backoff: Backoff::new(),
        consecutive_failures: 0,
        devices_available: true,
        auth_failed: false,
        last_health: None,
    };

    // Poll immediately on startup.
    let mut next_poll = Instant::now();

    loop {
        if state.auth_failed {
            match state.ctx.next().await {
                None => return Ok(()),
                Some(incoming) => state.handle_incoming(incoming).await,
            }
            continue;
        }

        tokio::select! {
            biased;
            incoming = state.ctx.next() => {
                match incoming {
                    None => return Ok(()),
                    Some(incoming) => state.handle_incoming(incoming).await,
                }
            }
            () = tokio::time::sleep_until(next_poll) => {
                let wait = state.poll_once().await;
                next_poll = Instant::now() + wait;
            }
        }
    }
}

impl State {
    async fn set_health(&mut self, health: Health) {
        if self.last_health.as_ref() != Some(&health) {
            self.ctx.set_health(health.clone()).await;
            self.last_health = Some(health);
        }
    }

    async fn save_ledger(&self) {
        if let Ok(value) = serde_json::to_value(&self.ledger) {
            let _ = self.ctx.store(LEDGER_KEY, value).await;
        }
    }

    /// Ensures we have a non-expired session, authenticating if needed.
    async fn ensure_session(&mut self, force_refresh: bool) -> Result<Session, CloudError> {
        let now = (self.timing.now)();
        if !force_refresh
            && let Some(session) = &self.ledger.session
            && !session.is_expired(now)
        {
            return Ok(session.clone());
        }
        if !self.ledger.sign_ins.try_spend(1, now) {
            return Err(CloudError::TooMany(Some(Duration::from_secs(
                self.ledger.sign_ins.resets_at().saturating_sub(now).max(60),
            ))));
        }
        self.save_ledger().await;

        match self.cloud.authenticate(now).await {
            Ok(session) => {
                self.ledger.session = Some(session.clone());
                self.ledger.session_for = Some(self.cloud.account().username.clone());
                self.save_ledger().await;
                Ok(session)
            }
            Err(error) => {
                if error.never_reached() {
                    self.ledger.sign_ins.refund(1, now);
                    self.save_ledger().await;
                }
                if matches!(error, CloudError::BadLogin) {
                    self.ledger.session = None;
                    self.save_ledger().await;
                }
                Err(error)
            }
        }
    }

    /// Runs one polling round: authenticate (if needed), discover meters (when due), and fetch
    /// hourly readings for every tracked electricity/gas resource. Returns how long to wait
    /// before the next round.
    async fn poll_once(&mut self) -> Duration {
        let session = match self.ensure_session(false).await {
            Ok(session) => session,
            Err(error) => return self.handle_error(error).await,
        };

        let need_list = self
            .last_list
            .is_none_or(|t| t.elapsed() >= self.timing.relist);
        let mut session = session;
        if need_list {
            match self.discover(&mut session).await {
                Ok(()) => {
                    self.last_list = Some(Instant::now());
                }
                Err(error) => return self.handle_error(error).await,
            }
        }

        let now = (self.timing.now)();
        let from_secs = now.saturating_sub(self.timing.lookback_secs);

        let resources = self.resources.clone();
        for res in &resources {
            if !self.ledger.budget.try_spend(1, now) {
                self.set_health(Health::Degraded(
                    "Daily Hildebrand Glow call limit reached".into(),
                ))
                .await;
                let resets_in = self.ledger.budget.resets_at().saturating_sub(now).max(1);
                return Duration::from_secs(resets_in).max(self.timing.poll_floor);
            }

            let result = self
                .fetch_readings_with_reauth(&mut session, &res.resource_id, from_secs, now)
                .await;
            match result {
                Ok((readings, extra_calls)) => {
                    if extra_calls > 1 {
                        self.ledger.budget.spend(extra_calls - 1, now);
                    }
                    let past_hours = map::to_past_hours(&readings);
                    if !past_hours.is_empty()
                        && let Err(rejected) = self
                            .ctx
                            .record_hours(res.entity_unique_id.clone(), past_hours)
                            .await
                    {
                        tracing::warn!(
                            entity = %res.entity_unique_id,
                            %rejected,
                            "core rejected hourly readings"
                        );
                    }
                    let today = map::today_total_kwh(&readings, now);
                    self.ctx
                        .report_state(map::state_report(res.entity_unique_id.clone(), today));
                }
                Err(error) => {
                    if error.never_reached() {
                        self.ledger.budget.refund(1, now);
                    }
                    return self.handle_error(error).await;
                }
            }
        }

        // Round succeeded.
        self.backoff.succeeded();
        self.consecutive_failures = 0;
        if !self.devices_available {
            self.set_all_availability(Availability::Available).await;
            self.devices_available = true;
        }
        self.set_health(Health::Running).await;
        self.save_ledger().await;

        let per_round = u64::try_from(self.resources.len().max(1)).unwrap_or(1);
        let wait = self
            .ledger
            .budget
            .pace(now, per_round, HISTORY_RESERVE, self.timing.poll_floor);
        self.timing.pace_cap.map_or(wait, |cap| wait.min(cap))
    }

    async fn discover(&mut self, session: &mut Session) -> Result<(), CloudError> {
        let now = (self.timing.now)();
        if !self.ledger.budget.try_spend(1, now) {
            return Err(CloudError::TooMany(Some(Duration::from_secs(
                self.ledger.budget.resets_at().saturating_sub(now).max(1),
            ))));
        }

        let fetched = match self.cloud.virtual_entities(session).await {
            Ok(ok) => Ok(ok),
            Err(CloudError::Unauthorized) => {
                self.ledger.session = None;
                let fresh = self.ensure_session(true).await?;
                *session = fresh;
                self.cloud.virtual_entities(session).await
            }
            Err(error) => Err(error),
        };

        let (entities, calls) = match fetched {
            Ok(ok) => ok,
            Err(error) => {
                if error.never_reached() {
                    self.ledger.budget.refund(1, now);
                }
                return Err(error);
            }
        };
        if calls > 1 {
            self.ledger.budget.spend(calls - 1, now);
        }

        let mut tracked_ves = Vec::new();
        let mut tracked_resources = Vec::new();
        let mut by_entity = BTreeMap::new();

        for ve in entities {
            let mut fuels = BTreeMap::new();
            for res in &ve.resources {
                if let Some(fuel) = Fuel::from_resource(res) {
                    fuels.entry(fuel).or_insert_with(|| res.id.clone());
                }
            }
            if fuels.is_empty() {
                continue;
            }
            let Ok(device_desc) = map::device_description(&ve) else {
                continue;
            };
            if let Err(rejected) = self.ctx.describe_device(device_desc).await {
                tracing::warn!(ve_id = %ve.id, %rejected, "core rejected device");
                continue;
            }
            for (fuel, resource_id) in fuels {
                let Ok(entity_desc) = map::entity_description(&ve.id, fuel) else {
                    continue;
                };
                let entity_uid = entity_desc.unique_id.clone();
                if let Err(rejected) = self.ctx.describe_entity(entity_desc).await {
                    tracing::warn!(entity = %entity_uid, %rejected, "core rejected entity");
                    continue;
                }
                by_entity.insert(entity_uid.as_str().to_owned(), resource_id.clone());
                tracked_resources.push(TrackedResource {
                    resource_id,
                    entity_unique_id: entity_uid,
                });
            }
            tracked_ves.push(ve);
        }

        if !tracked_ves.is_empty() {
            let map = network::draw(tracked_ves.iter());
            self.ctx.set_network(map).await;
        }
        self.virtual_entities = tracked_ves;
        self.resources = tracked_resources;
        self.by_entity = by_entity;
        Ok(())
    }

    async fn fetch_readings_with_reauth(
        &mut self,
        session: &mut Session,
        resource_id: &str,
        from_secs: u64,
        to_secs: u64,
    ) -> Result<(Vec<cloud::HourlyReading>, u64), CloudError> {
        match self
            .cloud
            .hourly_readings(session, resource_id, from_secs, to_secs)
            .await
        {
            Ok(ok) => Ok(ok),
            Err(CloudError::Unauthorized) => {
                self.ledger.session = None;
                let fresh = self.ensure_session(true).await?;
                *session = fresh;
                self.cloud
                    .hourly_readings(session, resource_id, from_secs, to_secs)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    async fn handle_error(&mut self, error: CloudError) -> Duration {
        self.set_health(Health::Degraded(error.describe())).await;
        self.save_ledger().await;
        match error {
            CloudError::BadLogin => {
                self.auth_failed = true;
                self.set_all_availability(Availability::Unavailable).await;
                self.devices_available = false;
                Duration::from_secs(3600)
            }
            CloudError::TooMany(wait) => wait.unwrap_or_else(|| self.backoff.failed()),
            CloudError::Unauthorized
            | CloudError::Busy
            | CloudError::Refused { .. }
            | CloudError::Unreachable(_) => {
                self.consecutive_failures += 1;
                if self.consecutive_failures >= REFUSALS_BEFORE_UNAVAILABLE
                    && self.devices_available
                {
                    self.set_all_availability(Availability::Unavailable).await;
                    self.devices_available = false;
                }
                self.backoff.failed()
            }
        }
    }

    async fn set_all_availability(&self, availability: Availability) {
        for ve in &self.virtual_entities {
            if let Ok(uid) = UniqueId::try_from(ve.id.as_str()) {
                let _ = self
                    .ctx
                    .set_availability(AvailabilityTarget::Device(uid), availability)
                    .await;
            }
        }
    }

    async fn handle_incoming(&mut self, incoming: Incoming) {
        match incoming {
            Incoming::History(ask) => self.handle_history(ask).await,
            Incoming::Call(call) => {
                call.reply(Err(ServiceError::failed(
                    "Hildebrand Glow smart meters are read-only",
                )));
            }
            Incoming::Action(action) => {
                action.reply(Err("Hildebrand Glow has no actions".into()));
            }
            Incoming::Unpair(unpair) => {
                unpair.reply(Err("this protocol cannot unpair a device".into()));
            }
            Incoming::Picture(picture) => {
                picture.reply(Err("this protocol has no pictures".into()));
            }
            Incoming::Live(live) => {
                live.feed
                    .end(Some("this protocol has no live video".into()));
            }
            Incoming::Talk(talk) => {
                talk.line
                    .end(Some("this protocol cannot talk through a camera".into()));
            }
            Incoming::Ask(ask) => {
                ask.reply(Err("this protocol answers no questions".into()));
            }
            Incoming::Removing(removing) => removing.reply(Ok(())),
        }
    }

    async fn handle_history(&mut self, ask: IncomingHistory) {
        if !ask.hourly {
            ask.reply(Ok(Past::default()));
            return;
        }
        let Some(resource_id) = self.by_entity.get(ask.unique_id.as_str()).cloned() else {
            ask.reply(Ok(Past::default()));
            return;
        };
        let from_secs = u64::try_from(ask.since.as_jiff().as_second().max(0)).unwrap_or(0);
        let to_secs = u64::try_from(ask.until.as_jiff().as_second().max(0)).unwrap_or(0);
        if to_secs <= from_secs {
            ask.reply(Ok(Past::default()));
            return;
        }
        let mut session = match self.ensure_session(false).await {
            Ok(session) => session,
            Err(error) => {
                ask.reply(Err(error.describe()));
                return;
            }
        };
        let now = (self.timing.now)();
        if !self.ledger.budget.try_spend(1, now) {
            ask.reply(Err("Daily Hildebrand Glow call limit reached".into()));
            return;
        }
        match self
            .fetch_readings_with_reauth(&mut session, &resource_id, from_secs, to_secs)
            .await
        {
            Ok((readings, calls)) => {
                if calls > 1 {
                    self.ledger.budget.spend(calls - 1, now);
                }
                self.save_ledger().await;
                let hours = map::to_past_hours(&readings);
                ask.reply(Ok(Past {
                    changes: Vec::new(),
                    hours,
                }));
            }
            Err(error) => {
                if error.never_reached() {
                    self.ledger.budget.refund(1, now);
                }
                ask.reply(Err(error.describe()));
            }
        }
    }
}

fn reply_unconfigured(incoming: Incoming) {
    match incoming {
        Incoming::History(ask) => {
            ask.reply(Err("Hildebrand Glow account is not configured".into()));
        }
        Incoming::Call(call) => {
            call.reply(Err(ServiceError::unavailable(
                "Hildebrand Glow account is not configured",
            )));
        }
        Incoming::Action(action) => {
            action.reply(Err("Hildebrand Glow has no actions".into()));
        }
        Incoming::Unpair(unpair) => {
            unpair.reply(Err("this protocol cannot unpair a device".into()));
        }
        Incoming::Picture(picture) => {
            picture.reply(Err("this protocol has no pictures".into()));
        }
        Incoming::Live(live) => {
            live.feed
                .end(Some("this protocol has no live video".into()));
        }
        Incoming::Talk(talk) => {
            talk.line
                .end(Some("this protocol cannot talk through a camera".into()));
        }
        Incoming::Ask(ask) => {
            ask.reply(Err("this protocol answers no questions".into()));
        }
        Incoming::Removing(removing) => removing.reply(Ok(())),
    }
}

async fn load_ledger(
    ctx: &ProtocolContext,
    settings: &Settings,
    username: &str,
    now: u64,
) -> Ledger {
    let stored: Option<Ledger> = ctx
        .load(LEDGER_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_value(value).ok());
    let daily_limit = u64::from(settings.daily_calls);
    match stored {
        Some(stored) => {
            let same_account = stored.session_for.as_deref() == Some(username);
            Ledger {
                budget: Budget::restored(Some(stored.budget), Period::Day, daily_limit, now),
                sign_ins: Budget::restored(Some(stored.sign_ins), Period::Day, SIGN_INS_A_DAY, now),
                session: if same_account { stored.session } else { None },
                session_for: if same_account {
                    stored.session_for
                } else {
                    None
                },
            }
        }
        None => Ledger {
            budget: Budget::new(Period::Day, daily_limit, now),
            sign_ins: Budget::new(Period::Day, SIGN_INS_A_DAY, now),
            session: None,
            session_for: None,
        },
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
