//! Talking to the core over HTTP (`docs/specs/api.md`).
//!
//! The home itself arrives on `/api/ws`. These calls read or change one thing, and the page's
//! own sign-in cookie goes with them.

use std::collections::BTreeMap;

use gloo_net::http::Request;
use irori_types::{
    Area, AreaId, Device, DeviceId, Entity, EntityId, EntityState, ExtensionId, FloorId, Floorplan,
    LightTurnOn, Name, Waiting,
};
use serde::{Deserialize, Serialize};

const HOME_URL: &str = "/api/home";
const HEALTH_URL: &str = "/api/health";
const COMMAND_URL: &str = "/api/command";
const AREAS_URL: &str = "/api/areas";
const HISTORY_URL: &str = "/api/history";
const SYSTEM_URL: &str = "/api/system";
const RESTART_URL: &str = "/api/restart";

/// Everything the page shows. Mirrors `HomeView` on the server; the two meet again in
/// `irori-types` when the real API lands.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Home {
    pub devices: Vec<Device>,
    pub entities: Vec<Entity>,
    pub states: Vec<EntityState>,
    pub extensions: BTreeMap<ExtensionId, Extension>,
    /// The areas of the home, from the config directory. Empty until somebody makes one.
    #[serde(default)]
    pub areas: Vec<Area>,
    /// Devices kept out of the home: ignored, or new and waiting to be added.
    #[serde(default)]
    pub held: Vec<HeldDevice>,
    /// The levels of the home, lowest first.
    #[serde(default)]
    pub floors: Vec<irori_types::Floor>,
    /// The home as it's drawn. Absent until somebody draws it, which is the same as blank.
    #[serde(default)]
    pub floorplan: Floorplan,
    /// Updates waiting their turn to install, behind another on the same protocol.
    #[serde(default)]
    pub installs: Vec<QueuedInstall>,
    /// Devices their own extension said were gone, kept until they come back.
    #[serde(default)]
    pub gone: Vec<GoneDevice>,
}

/// A device its extension said was gone, kept with its names, room and history.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GoneDevice {
    pub id: DeviceId,
    pub name: Name,
    pub protocol: String,
    /// When, in RFC 3339.
    pub removed: String,
    /// When it's forgotten unless it comes back, in RFC 3339.
    pub expires: String,
    pub entities: usize,
}

/// An update that was asked to install and is waiting for another to finish.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct QueuedInstall {
    pub entity_id: irori_types::EntityId,
    /// How many go first, the one installing now included.
    pub ahead: usize,
}

/// A device an extension has found that isn't in the home: enough to recognise it and decide
/// whether it belongs. What it is, never what it's reporting, so the list of these holds still.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HeldDevice {
    pub id: DeviceId,
    pub protocol: String,
    pub name: Name,
    #[serde(default)]
    pub manufacturer: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// How many entities of each kind it would bring — `{"light": 1, "sensor": 2}`.
    #[serde(default)]
    pub provides: std::collections::BTreeMap<String, usize>,
}

impl Home {
    pub fn area(&self, id: &AreaId) -> Option<&Area> {
        self.areas.iter().find(|area| &area.id == id)
    }

    /// What to call the area a device is in, for showing next to it.
    pub fn area_of(&self, device: &Device) -> Option<String> {
        let area = self.area(device.area_id.as_ref()?)?;
        Some(area.name.to_string())
    }

    /// Takes an entity's state unless what's already here is at least as new, and says whether
    /// anything changed.
    ///
    /// The page learns about a change twice: from the command that caused it, and from the next
    /// poll. Those arrive in either order — a poll that started before the change lands after it
    /// — so the older of the two must never win, or the page would go backwards for a couple of
    /// seconds. `last_updated` only moves forward for an entity, which makes it the tiebreaker.
    pub fn accept(&mut self, state: EntityState) -> bool {
        let Some(shown) = self
            .states
            .iter_mut()
            .find(|shown| shown.entity_id == state.entity_id)
        else {
            // An entity this snapshot doesn't have: whether it's new or gone is the registry's
            // business, and the next poll settles it.
            return false;
        };
        if state.last_updated <= shown.last_updated {
            return false;
        }
        *shown = state;
        true
    }
}

/// How an extension is faring. Deliberately loose: the server's `ExtensionStatus` gains variants
/// as Irori grows, and a status this page doesn't know yet should still show up as a word rather
/// than blank the whole page.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Extension {
    /// Its own name, from its manifest.
    #[serde(default)]
    pub name: String,
    /// What it says it's for.
    #[serde(default)]
    pub description: Option<String>,
    /// Which kinds of entity its protocol can provide.
    #[serde(default)]
    pub entity_kinds: Vec<String>,
    /// Where its devices live and what they need: `local_push`, `cloud_polling`, and so on.
    #[serde(default)]
    pub iot_class: Option<String>,
    /// `running`, `starting`, `degraded`, `failed`, `disabled`.
    pub state: String,
    /// Why, when something is wrong.
    #[serde(default)]
    pub reason: Option<String>,
    /// State reports the core refused, e.g. a value that doesn't fit the entity.
    #[serde(default)]
    pub rejected_reports: u64,
    /// State reports dropped because the core couldn't keep up.
    #[serde(default)]
    pub dropped_reports: u64,
    /// What it found but can't use until someone helps, e.g. a device that needs its key.
    #[serde(default)]
    pub waiting: Vec<Waiting>,
    /// What it found that Irori has no entity kind for yet, listed on its devices.
    #[serde(default)]
    pub unmodeled: Vec<irori_types::Unmodeled>,
    /// The floors and rooms it proposes that the home doesn't have yet. Absent when there are
    /// none, which is every extension that doesn't bridge another home system.
    #[serde(default)]
    pub suggested_layout: Option<irori_types::SuggestedLayout>,
    /// Whether it has an icon, at `/api/extensions/<id>/icon.svg`.
    #[serde(default)]
    pub has_icon: bool,
    /// Actions it declares (static, from its manifest) — the "+ Add device" button for a
    /// protocol that has a dedicated flow, e.g. Zigbee's permit-join.
    #[serde(default)]
    pub actions: Vec<ProtocolActionInfo>,
    /// Which of `actions` are usable right now, as the protocol itself says.
    #[serde(default)]
    pub available_actions: Vec<String>,
    /// Its timed actions that are open right now, each with how long was left when this was
    /// read (Zigbee's network accepting new devices).
    #[serde(default)]
    pub open_actions: BTreeMap<String, OpenAction>,
    /// Whether removing one of its devices also unpairs it from the protocol's own network,
    /// so it has to join again to come back (Zigbee).
    #[serde(default)]
    pub unpairs: bool,
    /// What to check when a device isn't found, with a button to its settings.
    #[serde(default)]
    pub missing_hint: Option<String>,
    /// Its own page, with an entry in the sidebar (`docs/specs/automations.md` §B3).
    #[serde(default)]
    pub app: Option<AppInfo>,
    /// Whether it's an automation engine.
    #[serde(default)]
    pub engine: bool,
    /// How many times it has started since Irori did: it goes up when new settings restart it.
    #[serde(default)]
    pub starts: u64,
}

/// An extension's page, as its manifest describes it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AppInfo {
    pub label: String,
    /// The API scopes it declared: what the bridge may hand its page.
    #[serde(default)]
    pub api: Vec<String>,
    /// The entity format its page reads; what it's handed is in that format
    /// (`irori_types::format`). 1 for a page built before formats existed.
    #[serde(default = "first_format")]
    pub entity_format: u32,
}

fn first_format() -> u32 {
    1
}

/// One entry of `/api/apps`: a running extension's page and whether its files are there. A
/// regular user's sidebar and frame are made from these, since the home they are shown says
/// nothing of extensions.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AppEntry {
    pub extension: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub has_icon: bool,
    #[serde(default)]
    pub api: Vec<String>,
    #[serde(default)]
    pub has_engine: bool,
    pub built: bool,
    #[serde(default = "first_format")]
    pub entity_format: u32,
}

pub async fn fetch_apps() -> Result<Vec<AppEntry>, String> {
    let response = Request::get("/api/apps")
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return Err(format!("/api/apps returned {}", response.status()));
    }
    response
        .json::<Vec<AppEntry>>()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

/// Asks an extension's engine something for its page. Answers the engine's value, or its
/// refusal in words.
pub async fn app_rpc(
    extension: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let url = format!("/api/apps/{extension}/rpc");
    let response = post(&url)
        .json(&serde_json::json!({ "method": method, "params": params }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        let status = response.status();
        return Err(match response.json::<Refused>().await {
            Ok(refused) => refused.error,
            Err(_) => format!("the extension did not respond ({status})"),
        });
    }
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        value: serde_json::Value,
    }
    response
        .json::<Answer>()
        .await
        .map(|answer| answer.value)
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

/// A timed action that's open, as of when the extension was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct OpenAction {
    /// Milliseconds until it closes on its own.
    pub closes_in_ms: u64,
}

/// One action an extension declares (`docs/specs/protocols.md` §5).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProtocolActionInfo {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub seconds: Option<u32>,
    /// The ways it can be done, each a small form (Matter's "It is set up in another app" and
    /// "It is new, or reset"). Empty for a plain button.
    #[serde(default)]
    pub ways: Vec<irori_types::ActionWay>,
    /// Where its button is: "+ Add device", or the network map (Zigbee's scan).
    #[serde(default)]
    pub place: irori_types::ActionPlace,
    /// Run once when this protocol's "+ Add device" page opens (a search), with no button.
    #[serde(default)]
    pub on_open: bool,
}

/// The header only Irori's own page sends. Once somebody has a password, every change has to
/// carry it: a cookie goes along with a request whoever wrote the page that made it, and a
/// cross-site page can't set a header of its own (a `<form>` has none, and a fetch with one is
/// stopped by the browser's preflight).
const UI_HEADER: &str = "x-irori-ui";

fn post(url: &str) -> gloo_net::http::RequestBuilder {
    Request::post(url).header(UI_HEADER, "1")
}

fn put(url: &str) -> gloo_net::http::RequestBuilder {
    Request::put(url).header(UI_HEADER, "1")
}

fn patch(url: &str) -> gloo_net::http::RequestBuilder {
    Request::patch(url).header(UI_HEADER, "1")
}

fn delete(url: &str) -> gloo_net::http::RequestBuilder {
    Request::delete(url).header(UI_HEADER, "1")
}

/// The browser's own words for a failed request ("TypeError: Failed to fetch") say nothing a
/// person can act on, so they go to the console and the page says what it means instead.
fn unreachable(error: gloo_net::Error) -> String {
    leptos::logging::error!("{error}");
    "Cannot connect to Irori. Check that it is running.".to_owned()
}

/// What Irori says about itself. Changes rarely, so the page asks once.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Health {
    pub version: String,
    /// The commit this Irori was built from, and when. Development builds are all `0.0.0`, so
    /// this is how you tell a running Irori from the one you just built.
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub built_at: String,
    /// Which boot this is. It changes every time the process starts, which is how the page tells
    /// the restart it asked for from a build that just happens to have started recently.
    #[serde(default)]
    pub boot_id: String,
    pub uptime_ms: u128,
    pub features: Vec<String>,
    pub sqlite: Sqlite,
    /// What was lost in the last day because Irori fell behind, oldest first. Absent when
    /// nothing was, and from an older Irori.
    #[serde(default)]
    pub fell_behind: Vec<FellBehind>,
}

/// A spell in which Irori fell behind and lost something (issue #97).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FellBehind {
    /// `history`, `automations` or `reports`. A word this page doesn't know is still said.
    pub lost: String,
    pub from: irori_types::Timestamp,
    pub to: irori_types::Timestamp,
    pub count: u64,
}

/// A stretch of an entity's day when Irori fell behind and changes may be missing.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Gap {
    pub from: irori_types::Timestamp,
    pub to: irori_types::Timestamp,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Sqlite {
    pub version: String,
    pub journal_mode: String,
}

/// What the System section of Settings shows about the machine running Irori, from
/// `/api/system`. The server reads it from the OS each time it's asked, so an "Ask again"
/// sees the machine as it is — a disk that filled since the last ask is a disk that filled.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct System {
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub os_version: String,
    #[serde(default)]
    pub kernel: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub cpu: String,
    #[serde(default)]
    pub cpu_cores: usize,
    #[serde(default)]
    pub memory_total: u64,
    #[serde(default)]
    pub memory_used: u64,
    /// Every core the OS schedules on, and how many processes wanted one over the last one,
    /// five and fifteen minutes.
    #[serde(default)]
    pub cpu_logical: usize,
    #[serde(default)]
    pub load_average: [f64; 3],
    /// What Irori's own process holds of the memory.
    #[serde(default)]
    pub process_memory: u64,
    #[serde(default)]
    pub swap_total: u64,
    #[serde(default)]
    pub swap_used: u64,
    /// Every volume mounted on the machine.
    #[serde(default)]
    pub disks: Vec<Disk>,
    #[serde(default)]
    pub data_dir: String,
    /// The database on disk, write-ahead log included.
    #[serde(default)]
    pub database_bytes: u64,
    /// How long the machine has been up, in the OS's seconds.
    #[serde(default)]
    pub uptime_secs: u64,
    /// The volume the instance's data is on.
    #[serde(default)]
    pub disk: Disk,
}

/// Enough about a volume to see whether it's getting full.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct Disk {
    #[serde(default)]
    pub mount: String,
    pub total: u64,
    pub available: u64,
    pub used: u64,
}

/// What is using the machine, from `/api/system/usage`: the heaviest processes, and what
/// Irori's data directory is made of. Slower to gather than [`System`], so it's asked for only
/// while a meter is open.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub processes: Vec<Process>,
    #[serde(default)]
    pub storage: Vec<Stored>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Process {
    pub name: String,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub memory: u64,
    /// Its share of the whole machine's processor, 0–100.
    #[serde(default)]
    pub cpu: f32,
    /// Whether it is Irori itself.
    #[serde(default)]
    pub own: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Stored {
    pub name: String,
    pub bytes: u64,
}

pub async fn fetch_usage() -> Result<Usage, String> {
    let url = "/api/system/usage";
    let response = Request::get(url).send().await.map_err(unreachable)?;
    if !response.ok() {
        return Err(format!("{url} returned {}", response.status()));
    }
    response
        .json::<Usage>()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

pub async fn fetch_system() -> Result<System, String> {
    let response = Request::get(SYSTEM_URL).send().await.map_err(unreachable)?;
    if !response.ok() {
        return Err(format!("{SYSTEM_URL} returned {}", response.status()));
    }
    response
        .json::<System>()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

/// Asks Irori to restart itself. It answers before it goes; the page finds out it's back from
/// its own polling, which shows a fresh boot once the new instance is up. The outcome matters:
/// a refusal from the living server is a "nothing happened", while going quiet is not — a
/// restart may well have been accepted and the old server drained as the answer was on its way.
#[derive(Debug)]
pub enum RestartSent {
    /// The server answered 202: the restart is on its way, and the page verifies it by boot.
    Accepted,
    /// The server answered that it wouldn't — 403, 429, ... — so nothing is restarting.
    Refused(String),
    /// No answer came back at all. The server may already have been shutting down (a restart
    /// that was accepted) or be down for another reason; it is not a refusal, and the page must
    /// not treat it as one.
    Lost,
}

/// Asks Irori to restart itself.
pub async fn restart() -> RestartSent {
    // The server only restarts for the page's own fetch: this header is what says it is one,
    // and a cross-site website can't set it (a <form> POST has no header, and a fetch with a
    // custom header is stopped by CORS preflight).
    let response = match post(RESTART_URL).send().await {
        Ok(response) => response,
        Err(error) => {
            // The browser's own words for a failed request ("TypeError: Failed to fetch") say
            // nothing a person can act on, so they go to the console.
            leptos::logging::error!("{error}");
            return RestartSent::Lost;
        }
    };
    match checked(response).await {
        Ok(()) => RestartSent::Accepted,
        Err(why) => RestartSent::Refused(why),
    }
}

pub async fn fetch_health() -> Result<Health, String> {
    let response = Request::get(HEALTH_URL).send().await.map_err(unreachable)?;
    if !response.ok() {
        return Err(format!("{HEALTH_URL} returned {}", response.status()));
    }
    response
        .json::<Health>()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

pub async fn fetch_home() -> Result<Home, String> {
    let response = Request::get(HOME_URL).send().await.map_err(unreachable)?;
    if !response.ok() {
        return Err(format!("{HOME_URL} returned {}", response.status()));
    }
    response
        .json::<Home>()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

#[derive(Debug, Serialize)]
struct CommandRequest<'a> {
    entity_id: &'a EntityId,
    command: &'a str,
    /// The action's data: a light's brightness or color for `turn_on`, a number's value.
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Refused {
    error: String,
}

/// Sends a command, and answers with the entity's state once the protocol confirms (or `None`
/// if it vanished meanwhile).
async fn command(
    entity_id: &EntityId,
    command: &str,
    data: Option<serde_json::Value>,
) -> Result<Option<EntityState>, String> {
    let body = CommandRequest {
        entity_id,
        command,
        data,
    };
    let response = post(COMMAND_URL)
        .json(&body)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        // The core explains refusals in a sentence; fall back to the status code if it didn't.
        let status = response.status();
        return Err(match response.json::<Refused>().await {
            Ok(refused) => refused.error,
            Err(_) => format!("the command was refused ({status})"),
        });
    }
    response
        .json::<Option<EntityState>>()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

/// Turns an entity on or off.
pub async fn set_on(entity_id: &EntityId, on: bool) -> Result<Option<EntityState>, String> {
    command(entity_id, if on { "turn_on" } else { "turn_off" }, None).await
}

/// Turns a light on with its brightness, color temperature or color. Sending `turn_on` with the
/// level is what dimming *is*: the light comes on (or stays on) at the level it asked for.
pub async fn set_light(
    entity_id: &EntityId,
    data: &LightTurnOn,
) -> Result<Option<EntityState>, String> {
    command(entity_id, "turn_on", serde_json::to_value(data).ok()).await
}

/// Asks an entity for one of its kind's actions, with that action's data: a button's `press`, a
/// number's `set_value {value}`, a cover's `set_position {position}`.
pub async fn act(
    entity_id: &EntityId,
    action: &str,
    data: Option<serde_json::Value>,
) -> Result<Option<EntityState>, String> {
    command(entity_id, action, data).await
}

// --- Areas, names, and where things live ------------------------------------------------
//
// These write files in the config directory (`docs/specs/config.md`). Each answers with what the
// thing became, but the page refetches anyway: a rename can change more than the thing renamed,
// because entities without a name of their own follow their device.

/// Where to put a device: in an area, in none at all, or back to having said nothing — which
/// lets whatever the device suggests for itself stand in again.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum WhereTo {
    In(AreaId),
    /// Serialized as `false`: deliberately no area, suggestion and all.
    Nowhere(bool),
}

impl WhereTo {
    pub fn nowhere() -> Self {
        WhereTo::Nowhere(false)
    }
}

/// What a change to a device should do to one of its fields: leave it alone, set it, or clear it
/// so whatever the protocol reports comes back.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DeviceEdit {
    /// `None` leaves the name alone; `Some(None)` clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<Option<Name>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<Option<irori_types::Description>>,
    /// `None` leaves the area alone; `Some(None)` un-says it, letting the device suggest again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<Option<WhereTo>>,
    /// `Some(true)` adds a device an extension has found ("+ Add device").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<bool>,
}

/// The body of a refusal, which the core writes as a sentence.
async fn checked(response: gloo_net::http::Response) -> Result<(), String> {
    if response.ok() {
        return Ok(());
    }
    let status = response.status();
    Err(match response.json::<Refused>().await {
        Ok(refused) => refused.error,
        Err(_) => format!("Irori refused that ({status})"),
    })
}

pub async fn edit_device(device_id: &DeviceId, edit: &DeviceEdit) -> Result<(), String> {
    let response = patch(&format!("/api/devices/{device_id}"))
        .json(edit)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// Adds every device `extension` has found and is holding ("Add all"), or only `chosen` of them
/// ("Add selected"), in one request. Answers how many joined the home.
pub async fn add_found_devices(
    extension: &ExtensionId,
    chosen: Option<&[DeviceId]>,
) -> Result<usize, String> {
    #[derive(Serialize)]
    struct AddFound<'a> {
        protocol: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        devices: Option<&'a [DeviceId]>,
    }
    #[derive(Deserialize)]
    struct Added {
        added: usize,
    }
    let response = post("/api/devices/add")
        .json(&AddFound {
            protocol: extension.as_str(),
            devices: chosen,
        })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if response.ok() {
        return response
            .json::<Added>()
            .await
            .map(|added| added.added)
            .map_err(|e| e.to_string());
    }
    let status = response.status();
    Err(match response.json::<Refused>().await {
        Ok(refused) => refused.error,
        Err(_) => format!("Irori refused that ({status})"),
    })
}

/// A found device, named for the owner to say yes to.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FoundName {
    pub id: DeviceId,
    pub name: String,
}

/// The devices `extension` has found and is holding that would bring any of `entities` (by its
/// `unique_id`s), added only once the owner says yes ([`add_found_devices`]).
pub async fn found_bringing(
    extension: &ExtensionId,
    entities: &[String],
) -> Result<Vec<FoundName>, String> {
    #[derive(Serialize)]
    struct Preview<'a> {
        protocol: &'a str,
        entities: &'a [String],
        preview: bool,
    }
    #[derive(Deserialize)]
    struct Previewed {
        #[serde(default)]
        would_add: Vec<FoundName>,
    }
    let response = post("/api/devices/add")
        .json(&Preview {
            protocol: extension.as_str(),
            entities,
            preview: true,
        })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if response.ok() {
        return response
            .json::<Previewed>()
            .await
            .map(|previewed| previewed.would_add)
            .map_err(|e| e.to_string());
    }
    let status = response.status();
    Err(match response.json::<Refused>().await {
        Ok(refused) => refused.error,
        Err(_) => format!("Irori refused that ({status})"),
    })
}

/// Why a device wasn't removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveFailed {
    /// Its network couldn't let it go, usually because the device is asleep and didn't
    /// answer. Nothing was changed; removing it again with `force` drops it anyway.
    Unpair(String),
    Other(String),
}

/// Removes a device from the home: everything Irori keeps of it goes, and it's listed as found
/// again, to be added back from "+ Add device" if wanted. One whose protocol keeps a network
/// of its own (Zigbee) is unpaired from it too, and is gone until it joins again; `force` is
/// for one that didn't answer the first time.
pub async fn remove_device(device_id: &DeviceId, force: bool) -> Result<(), RemoveFailed> {
    #[derive(Deserialize)]
    struct Failed {
        error: String,
        #[serde(default)]
        code: Option<String>,
    }
    let query = if force { "?force=true" } else { "" };
    let response = delete(&format!("/api/devices/{device_id}{query}"))
        .send()
        .await
        .map_err(|e| RemoveFailed::Other(unreachable(e)))?;
    if response.ok() {
        return Ok(());
    }
    let status = response.status();
    Err(match response.json::<Failed>().await {
        Ok(failed) if failed.code.as_deref() == Some("unpair_failed") => {
            RemoveFailed::Unpair(failed.error)
        }
        Ok(failed) => RemoveFailed::Other(failed.error),
        Err(_) => RemoveFailed::Other(format!("Irori refused that ({status})")),
    })
}

/// One of the two devices in a handover, as Irori names it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HandoverSide {
    pub id: DeviceId,
    pub name: Name,
    /// The extension that reaches it.
    pub through: String,
}

/// An entity and the one that stands for it once the device is handed over.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HandoverPair {
    pub from: EntityId,
    pub to: EntityId,
    pub name: Name,
    /// What the one standing for it is called.
    pub to_name: Name,
}

/// An entity with nothing to stand for it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HandoverLeft {
    pub id: EntityId,
    pub name: Name,
}

/// An automation or helper that names the device's entities.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HandoverUses {
    pub id: String,
    pub name: String,
    pub entities: Vec<EntityId>,
}

/// What handing a device over would do (`GET /api/devices/{id}/handover`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HandoverPlan {
    pub from: HandoverSide,
    pub to: HandoverSide,
    pub back: bool,
    pub name: Name,
    #[serde(default)]
    pub area: Option<AreaId>,
    pub entities: Vec<HandoverPair>,
    pub left_behind: Vec<HandoverLeft>,
    pub automations: Vec<HandoverUses>,
    pub helpers: Vec<HandoverUses>,
    /// Why it can't be done now.
    #[serde(default)]
    pub blocked: Option<String>,
}

/// What handing `device_id` over would do. `None` when there's nothing to hand it over to.
pub async fn fetch_handover(device_id: &DeviceId) -> Result<Option<HandoverPlan>, String> {
    let response = Request::get(&format!("/api/devices/{device_id}/handover"))
        .send()
        .await
        .map_err(unreachable)?;
    if response.status() == 404 {
        return Ok(None);
    }
    read(response).await.map(Some)
}

/// Hands `device_id` over to `to`, as the plan the person saw said.
pub async fn hand_over(device_id: &DeviceId, to: &DeviceId) -> Result<(), String> {
    #[derive(Serialize)]
    struct HandOver<'a> {
        to: &'a DeviceId,
    }
    let response = post(&format!("/api/devices/{device_id}/handover"))
        .json(&HandOver { to })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

#[derive(Debug, Serialize)]
struct EntityEdit {
    name: Option<Name>,
}

pub async fn rename_entity(entity_id: &EntityId, name: Option<Name>) -> Result<(), String> {
    let response = patch(&format!("/api/entities/{entity_id}"))
        .json(&EntityEdit { name })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

#[derive(Debug, Serialize)]
struct AreaRequest {
    name: Name,
    /// The floor the area sits on. The page makes areas straight onto a floor, so an area
    /// without one only exists when a floor it was on has gone.
    #[serde(skip_serializing_if = "Option::is_none")]
    floor: Option<FloorId>,
}

pub async fn add_area(name: Name, floor: Option<&FloorId>) -> Result<(), String> {
    let response = post(AREAS_URL)
        .json(&AreaRequest {
            name,
            floor: floor.cloned(),
        })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

pub async fn rename_area(id: &AreaId, name: Name) -> Result<(), String> {
    let response = patch(&format!("{AREAS_URL}/{id}"))
        .json(&AreaRequest { name, floor: None })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// Where an area is going: a floor, or `null` for none.
#[derive(Debug, Serialize)]
struct AreaMove {
    floor: Option<FloorId>,
}

/// Moves an area to another floor, or off every floor. Its devices come with it.
pub async fn move_area(id: &AreaId, floor: Option<&FloorId>) -> Result<(), String> {
    let response = patch(&format!("{AREAS_URL}/{id}"))
        .json(&AreaMove {
            floor: floor.cloned(),
        })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

#[derive(Debug, Serialize)]
struct FloorRequest {
    name: Name,
    level: i8,
}

pub async fn add_floor(name: Name, level: i8) -> Result<(), String> {
    let response = post("/api/floors")
        .json(&FloorRequest { name, level })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// A change to a floor: a new name, a new level, or both.
#[derive(Debug, Serialize)]
struct FloorEdit {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Name>,
    #[serde(skip_serializing_if = "Option::is_none")]
    level: Option<i8>,
}

/// Renames a floor or moves it to another level. Areas on it stay on it.
pub async fn edit_floor(
    id: &irori_types::FloorId,
    name: Option<Name>,
    level: Option<i8>,
) -> Result<(), String> {
    let response = patch(&format!("/api/floors/{id}"))
        .json(&FloorEdit { name, level })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

pub async fn remove_floor(id: &irori_types::FloorId) -> Result<(), String> {
    let response = delete(&format!("/api/floors/{id}"))
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// What saving a plan did beyond writing it down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct PlanSaved {
    /// Devices the plan moved into the room they were drawn standing in.
    #[serde(default)]
    pub placed: usize,
}

/// Saves the plan of the home, whole. The editor keeps a working copy while somebody draws, so
/// this is only ever sent by Save — and Cancel is simply never sending it.
pub async fn save_floorplan(plan: &Floorplan) -> Result<PlanSaved, String> {
    let response = put("/api/floorplan")
        .json(plan)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(why) => Err(why),
            Ok(()) => Err("Irori refused that without a reason".into()),
        };
    }
    response
        .json()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

pub async fn remove_area(id: &AreaId) -> Result<(), String> {
    let response = delete(&format!("{AREAS_URL}/{id}"))
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// Makes a helper of the kind kept in `table` (`toggles`, `numbers`…) from its fields, `name`
/// among them. Its entity appears a moment later, once the helpers have restarted with it.
pub async fn add_helper(
    table: &str,
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let response = post(&format!("/api/helpers/{table}"))
        .json(fields)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// What a helper would be if it were made now: the entities it gives, and those of them that
/// something else already is (it then gets the next free id).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HelperCheck {
    pub entities: Vec<String>,
    #[serde(default)]
    pub taken: Vec<String>,
}

/// Checks a helper without making it: what it would be, or why it couldn't be.
pub async fn check_helper(
    table: &str,
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<HelperCheck, String> {
    let response = post(&format!("/api/helpers/{table}/check"))
        .json(fields)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        checked(response).await?;
        return Err("Irori refused that".to_owned());
    }
    response.json().await.map_err(|e| e.to_string())
}

/// A helper as it would be: its entity, and the states it would have had over the last day
/// (`computed`) or would start in.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HelperPreview {
    pub entity: Entity,
    pub states: Vec<EntityState>,
    pub computed: bool,
}

/// What a helper would be like before it's made. It needn't be named yet.
pub async fn preview_helper(
    table: &str,
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<HelperPreview, String> {
    let response = post(&format!("/api/helpers/{table}/preview"))
        .json(fields)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        checked(response).await?;
        return Err("Irori refused that".to_owned());
    }
    response.json().await.map_err(|e| e.to_string())
}

/// Removes a helper by its kind's table and the id it was made with.
pub async fn remove_helper(table: &str, id: &str) -> Result<(), String> {
    let response = delete(&format!("/api/helpers/{table}/{id}"))
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

#[derive(Serialize)]
struct SecretGiven<'a> {
    path: &'a [String],
    value: &'a str,
    /// Only for a login (`SecretRequest::username`).
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<&'a str>,
}

/// Hands an extension a secret it asked for. Irori writes it to `secrets.toml`, restarts the
/// extension with it, and never sends it back.
/// An official extension, as the Extensions page lists it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub name: String,
    pub category: String,
    pub description: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    pub version: String,
    pub official: bool,
    /// The extension can do anything on the machine. The card says so, and Install asks
    /// before it proceeds.
    #[serde(default)]
    pub full_access: bool,
    /// The internet hosts it connects to; empty when it stays on the local network.
    #[serde(default)]
    pub network: Vec<String>,
    pub installed: bool,
    /// `installing`, `updating` or `uninstalling` while the server is doing that, whoever asked:
    /// another tab, this page before a reload, or Irori's own update entity.
    #[serde(default)]
    pub busy: Option<String>,
    /// The version that's running, when it's installed. `version` is the one Install fetches.
    #[serde(default)]
    pub installed_version: Option<String>,
    /// Whether it has an icon at `/api/extensions/<id>/icon.svg`. Every official extension has,
    /// installed or not.
    pub icon: bool,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub config_schema: Option<serde_json::Value>,
    /// What it's configured with now, secrets excluded — the settings form opens showing this,
    /// so changing one field doesn't mean retyping the others.
    #[serde(default)]
    pub settings: serde_json::Map<String, serde_json::Value>,
    /// The secret settings that have a value saved, by name only (never what they hold).
    #[serde(default)]
    pub secrets_set: Vec<String>,
}

/// One network as `/api/network` gives it: what an extension drew, and which extension.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DrawnNetwork {
    pub extension: ExtensionId,
    #[serde(flatten)]
    pub network: irori_types::Network,
}

/// Every running protocol's networks, for the network map.
pub async fn fetch_networks() -> Result<Vec<DrawnNetwork>, String> {
    #[derive(Deserialize)]
    struct Answer {
        networks: Vec<DrawnNetwork>,
    }
    let response = Request::get("/api/network")
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response
        .json::<Answer>()
        .await
        .map(|answer| answer.networks)
        .map_err(unreachable)
}

pub async fn fetch_catalog() -> Result<Vec<CatalogEntry>, String> {
    let response = Request::get("/api/catalog")
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response.json().await.map_err(unreachable)
}

/// The tail of an extension's own output, oldest line first — what the log window shows, and
/// where a failure's real reason is written out in full rather than summarised onto the card.
pub async fn fetch_extension_log(id: &str) -> Result<Vec<String>, String> {
    fetch_log(&format!("/api/extensions/{id}/log")).await
}

/// Irori's own log, oldest line first: what this process has said since it started, which
/// includes the lines an extension's output arrived as. The Settings page's log window shows it.
/// A hundred rows of the activity log, newest first: of one person (by id) if asked, only what
/// was `outcome` if asked, and the ones older than `before` when reading on.
pub async fn fetch_audit(
    user: Option<&str>,
    outcome: Option<irori_types::Outcome>,
    before: Option<u64>,
) -> Result<irori_types::AuditPage, String> {
    let mut query = vec!["limit=100".to_owned()];
    if let Some(user) = user {
        query.push(format!("user={user}"));
    }
    if let Some(outcome) = outcome {
        query.push(format!("outcome={outcome}"));
    }
    if let Some(before) = before {
        query.push(format!("before={before}"));
    }
    read(
        Request::get(&format!("/api/audit?{}", query.join("&")))
            .send()
            .await
            .map_err(unreachable)?,
    )
    .await
}

pub async fn fetch_system_log() -> Result<Vec<String>, String> {
    fetch_log("/api/system/log").await
}

/// What the Ollama Irori installed has said lately.
pub async fn fetch_model_log() -> Result<Vec<String>, String> {
    fetch_log("/api/assistant/log").await
}

/// Either log. The same `{"lines": [...]}` shape by design, so one window reads both, and always
/// a 200, so a log with nothing in it is an empty list rather than an error.
async fn fetch_log(path: &str) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Log {
        #[serde(default)]
        lines: Vec<String>,
    }
    let response = Request::get(path).send().await.map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    let log: Log = response.json().await.map_err(unreachable)?;
    Ok(log.lines)
}

/// Serial devices plugged into the machine running Irori right now — suggestions for a
/// `"format": "serial-port"` settings field, alongside the plain text box it always was.
pub async fn fetch_serial_ports() -> Result<Vec<String>, String> {
    let response = Request::get("/api/serial-ports")
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response.json().await.map_err(unreachable)
}

/// Installs an extension, or with `update` replaces the version that's installed, keeping its
/// devices, settings and data.
/// Why an Install, Update or Uninstall was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRefused {
    pub error: String,
    /// Set when it was refused only because the server is already doing something to that
    /// extension (`installing`, `updating`, `uninstalling`), whoever asked for it.
    pub underway: Option<String>,
    /// An Uninstall refused because the extension couldn't undo what it changed outside Irori:
    /// it can be uninstalled anyway, leaving that as it is.
    pub undo_failed: bool,
}

impl From<String> for PackageRefused {
    fn from(error: String) -> Self {
        Self {
            error,
            underway: None,
            undo_failed: false,
        }
    }
}

async fn package_checked(response: gloo_net::http::Response) -> Result<(), PackageRefused> {
    #[derive(Deserialize)]
    struct Refused {
        error: String,
        #[serde(default)]
        underway: Option<String>,
        #[serde(default)]
        code: Option<String>,
    }
    if response.ok() {
        return Ok(());
    }
    let status = response.status();
    Err(match response.json::<Refused>().await {
        Ok(refused) => PackageRefused {
            undo_failed: refused.code.as_deref() == Some("undo_failed"),
            error: refused.error,
            underway: refused.underway,
        },
        Err(_) => format!("Irori refused that ({status})").into(),
    })
}

pub async fn install_extension(
    id: &str,
    approve_full_access: bool,
    update: bool,
) -> Result<(), PackageRefused> {
    let response = post(&format!("/api/extensions/{id}/install"))
        .json(&serde_json::json!({
            "approve_full_access": approve_full_access,
            "update": update,
        }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    package_checked(response).await
}

/// What a third-party tarball's manifest says about an extension before it is installed.
/// `author`, `license`, and `source` are as given by the author, not verified remotely.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ExtensionPreview {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub full_access: bool,
    #[serde(default)]
    pub network: Vec<String>,
}

/// Fetches a tarball at `url` and reads its manifest without installing it.
pub async fn preview_extension_url(url: &str) -> Result<ExtensionPreview, String> {
    let response = post("/api/extensions/preview")
        .json(&serde_json::json!({ "url": url }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

/// Installs an extension from a tarball `url` after the owner has confirmed its metadata and
/// permissions.
pub async fn install_extension_url(
    url: &str,
    approve_full_access: bool,
) -> Result<(), PackageRefused> {
    let response = post("/api/extensions/install")
        .json(&serde_json::json!({
            "url": url,
            "approve_full_access": approve_full_access,
        }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    package_checked(response).await
}

/// `force` uninstalls it even though it couldn't undo what it changed outside Irori.
pub async fn uninstall_extension(id: &str, force: bool) -> Result<(), PackageRefused> {
    let query = if force { "?force=true" } else { "" };
    let response = delete(&format!("/api/extensions/{id}{query}"))
        .send()
        .await
        .map_err(unreachable)?;
    package_checked(response).await
}

/// One extension's settings, as a JSON object matching its own `config_schema` — the generic
/// form behind the gear icon. A `writeOnly` field lands in `secrets.toml`; everything else in
/// `extensions/<id>.toml`.
pub async fn set_extension_settings(
    id: &str,
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let response = post(&format!("/api/extensions/{id}/settings"))
        .json(settings)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// Makes the floors and rooms `extension` proposes that the home doesn't have yet, of those in
/// `shown`: what the owner was looking at when they said yes.
pub async fn accept_layout(
    extension: &ExtensionId,
    shown: &irori_types::SuggestedLayout,
) -> Result<(), String> {
    let response = post(&format!("/api/extensions/{extension}/layout"))
        .json(shown)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

pub async fn give_secret(
    extension: &ExtensionId,
    path: &[String],
    value: &str,
    username: Option<&str>,
) -> Result<(), String> {
    let response = put(&format!("/api/extensions/{extension}/secrets"))
        .json(&SecretGiven {
            path,
            value,
            username,
        })
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// Triggers one of an extension's declared, currently-available actions — Zigbee's
/// `permit_join`, say — from the "+ Add device" flow.
pub async fn trigger_action(extension: &ExtensionId, action_id: &str) -> Result<(), String> {
    let response = post(&format!("/api/extensions/{extension}/actions/{action_id}"))
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// What an action's form sends: the way picked, what was typed into its fields, and the
/// settings it changed (`docs/specs/protocols.md` §5.1).
#[derive(Debug, Clone, Serialize)]
pub struct ActionRequest {
    pub way: String,
    pub fields: BTreeMap<String, String>,
    pub settings: serde_json::Map<String, serde_json::Value>,
}

/// The same for an action with ways (Matter's "Add with a pairing code"). Waits as long as the
/// extension takes, which for adding a device can be a minute or two, plus a restart when the
/// form changed its settings.
pub async fn trigger_action_with(
    extension: &ExtensionId,
    action_id: &str,
    request: &ActionRequest,
) -> Result<(), String> {
    let response = post(&format!("/api/extensions/{extension}/actions/{action_id}"))
        .json(request)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// Ends an action that's open before its time is up: closes Zigbee's network to new devices.
pub async fn stop_action(extension: &ExtensionId, action_id: &str) -> Result<(), String> {
    let response = delete(&format!("/api/extensions/{extension}/actions/{action_id}"))
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// One entity's last day, as the server's history endpoint answers it: the changes in order,
/// oldest first.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct EntityHistory {
    pub entity: EntityId,
    pub states: Vec<EntityState>,
    /// The day had more changes than one answer holds, and the oldest were left out.
    #[serde(default)]
    pub truncated: bool,
    /// Where the day has holes because Irori fell behind. Absent when there are none.
    #[serde(default)]
    pub gaps: Vec<Gap>,
    /// The changes before `until` came from the system the entity's protocol bridges.
    #[serde(default)]
    pub borrowed: Option<Borrowed>,
}

/// Where the start of an entity's history came from: a bridged system's own history, read for
/// the page and not stored by Irori, up to when Irori's own record takes over.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Borrowed {
    /// The extension that read it, by name: "Home Assistant".
    pub from: String,
    pub until: irori_types::Timestamp,
}

/// The last day of an entity's changes, for the page's expandable table. The server keeps that
/// day in the database, so a restart does not blank it.
pub async fn entity_history(entity_id: &EntityId) -> Result<EntityHistory, String> {
    let response = Request::get(&format!("{HISTORY_URL}/{entity_id}"))
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        // The core explains refusals in a sentence; fall back to the status code if it didn't.
        let status = response.status();
        return Err(match response.json::<Refused>().await {
            Ok(refused) => refused.error,
            Err(_) => format!("Irori refused that ({status})"),
        });
    }
    response
        .json::<EntityHistory>()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

/// How long history is kept. `summary_days` is absent when hourly summaries are kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecorderSettings {
    pub retain_days: u32,
    #[serde(default)]
    pub summary_days: Option<u32>,
}

pub async fn fetch_recorder() -> Result<RecorderSettings, String> {
    read(
        Request::get("/api/recorder")
            .send()
            .await
            .map_err(unreachable)?,
    )
    .await
}

pub async fn save_recorder(settings: &RecorderSettings) -> Result<RecorderSettings, String> {
    let response = put("/api/recorder")
        .json(settings)
        .map_err(|error| error.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

// ----- Backups (`docs/specs/backup.md`) -----

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BackupManifest {
    pub irori_version: String,
    pub created_at: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub history: bool,
    /// Whether the activity log is in it (backups from before it existed have none).
    #[serde(default)]
    pub activity: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BackupEntry {
    pub name: String,
    pub bytes: u64,
    pub modified: String,
    pub encrypted: bool,
    #[serde(default)]
    pub manifest: Option<BackupManifest>,
    /// The places that also hold it.
    #[serde(default)]
    pub copies: Vec<String>,
}

/// A place a backup is copied to. Written back whole, so a destination the page doesn't draw yet
/// still survives a save.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum BackupDestination {
    Path {
        name: String,
        path: String,
    },
    Webdav {
        name: String,
        url: String,
        username: String,
    },
    S3 {
        name: String,
        endpoint: String,
        bucket: String,
        region: String,
        #[serde(default)]
        prefix: String,
        access_key: String,
    },
}

impl BackupDestination {
    pub fn name(&self) -> &str {
        match self {
            Self::Path { name, .. } | Self::Webdav { name, .. } | Self::S3 { name, .. } => name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupSettings {
    pub enabled: bool,
    pub encrypt: bool,
    pub at: String,
    #[serde(default)]
    pub days: Vec<String>,
    pub keep: u32,
    #[serde(default)]
    pub keep_days: Option<u32>,
    pub include_history: bool,
    #[serde(default = "yes")]
    pub before_update: bool,
    #[serde(default)]
    pub destination: Vec<BackupDestination>,
    /// Whether each destination's secret is on file. Never sent back.
    #[serde(default, skip_serializing)]
    pub secrets_set: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct BackupDestinationState {
    #[serde(default)]
    pub last_ok: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct BackupStatus {
    #[serde(default)]
    pub last_attempt: Option<String>,
    #[serde(default)]
    pub last_success: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub destinations: BTreeMap<String, BackupDestinationState>,
}

/// What of a backup to put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupParts {
    pub settings: bool,
    pub extensions: bool,
    pub state: bool,
    pub history: bool,
    /// The activity log. Off unless asked for: a restore is not a way to take what was done
    /// since the backup out of the record.
    #[serde(default)]
    pub activity: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BackupRestored {
    pub ok: bool,
    pub at: String,
    pub archive: String,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub safety_copy: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub reinstalled: Vec<String>,
    #[serde(default)]
    pub awaiting_approval: Vec<String>,
    #[serde(default)]
    pub reinstall_failed: Vec<String>,
    #[serde(default)]
    pub extensions_handled: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BackupOverview {
    pub backups: Vec<BackupEntry>,
    pub settings: BackupSettings,
    #[serde(default)]
    pub status: BackupStatus,
    #[serde(default)]
    pub key_set: bool,
    #[serde(default)]
    pub restore_pending: bool,
    #[serde(default)]
    pub last_restore: Option<BackupRestored>,
    #[serde(default)]
    pub free_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BackupVerified {
    pub manifest: BackupManifest,
    #[serde(default)]
    pub warnings: Vec<String>,
    pub files: usize,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct Named {
    name: String,
}

#[derive(Debug, Deserialize)]
struct KeyBody {
    key: String,
}

pub async fn fetch_backups() -> Result<BackupOverview, String> {
    read(
        Request::get("/api/backups")
            .send()
            .await
            .map_err(unreachable)?,
    )
    .await
}

pub async fn make_backup() -> Result<String, String> {
    let response = post("/api/backups").send().await.map_err(unreachable)?;
    read::<Named>(response).await.map(|made| made.name)
}

pub async fn delete_backup(name: &str) -> Result<(), String> {
    checked(
        delete(&format!("/api/backups/{name}"))
            .send()
            .await
            .map_err(unreachable)?,
    )
    .await
}

pub async fn verify_backup(name: &str, key: &str) -> Result<BackupVerified, String> {
    let response = post(&format!("/api/backups/{name}/verify"))
        .json(&serde_json::json!({ "key": key }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

/// Starts a restore: the server checks the backup, stages it, and restarts to put it in place.
pub async fn restore_backup(
    name: &str,
    key: &str,
    parts: BackupParts,
) -> Result<BackupVerified, String> {
    let response = post(&format!("/api/backups/{name}/restore"))
        .json(&serde_json::json!({ "key": key, "parts": parts }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

pub async fn save_backup_settings(
    settings: &BackupSettings,
    secrets: &BTreeMap<String, String>,
) -> Result<BackupOverview, String> {
    let mut body = serde_json::to_value(settings).map_err(|e| e.to_string())?;
    if let Some(map) = body.as_object_mut() {
        map.insert("secrets".to_owned(), serde_json::json!(secrets));
    }
    let response = put("/api/backups/settings")
        .json(&body)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

pub async fn fetch_backup_key() -> Result<String, String> {
    let response = Request::get("/api/backups/key")
        .send()
        .await
        .map_err(unreachable)?;
    read::<KeyBody>(response).await.map(|k| k.key)
}

/// A new recovery key, or one of the person's own.
pub async fn new_backup_key(own: Option<&str>) -> Result<String, String> {
    let response = post("/api/backups/key")
        .json(&serde_json::json!({ "key": own }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read::<KeyBody>(response).await.map(|k| k.key)
}

/// One backup at a place, and whether it is already on this machine's list.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BackupThere {
    pub name: String,
    #[serde(default)]
    pub here: bool,
}

pub async fn test_backup_destination(place: &str) -> Result<(), String> {
    let response = post(&format!("/api/backups/destinations/{place}/test"))
        .send()
        .await
        .map_err(unreachable)?;
    read::<serde_json::Value>(response).await.map(|_| ())
}

pub async fn browse_backup_destination(place: &str) -> Result<Vec<BackupThere>, String> {
    read(
        Request::get(&format!("/api/backups/destinations/{place}"))
            .send()
            .await
            .map_err(unreachable)?,
    )
    .await
}

/// Brings a backup from a place to this machine's list.
pub async fn fetch_backup_from(place: &str, name: &str) -> Result<(), String> {
    let response = post(&format!("/api/backups/destinations/{place}/fetch"))
        .json(&serde_json::json!({ "name": name }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read::<serde_json::Value>(response).await.map(|_| ())
}

pub async fn backup_restore_seen() {
    let _ = post("/api/backups/restore/seen").send().await;
}

/// Sends a backup file from this computer to Irori. `setup` is the route that works before the
/// home has an owner.
pub async fn upload_backup(file: web_sys::File, setup: bool) -> Result<String, String> {
    let url = if setup {
        "/api/setup/backup/upload"
    } else {
        "/api/backups/upload"
    };
    let name = file.name();
    let response = post(&format!("{url}?name={name}"))
        .body(file)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read::<Named>(response).await.map(|made| made.name)
}

/// First run: check an uploaded backup, then restore it instead of setting up.
pub async fn setup_verify_backup(name: &str, key: &str) -> Result<BackupVerified, String> {
    let response = post("/api/setup/backup/verify")
        .json(&serde_json::json!({ "name": name, "key": key }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

pub async fn setup_restore_backup(name: &str, key: &str) -> Result<BackupVerified, String> {
    let response = post("/api/setup/backup/restore")
        .json(&serde_json::json!({ "name": name, "key": key }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

/// One hour of a sensor that measures or counts. `value` is the average, or how much a counter
/// changed during that hour.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SummaryPoint {
    pub start: irori_types::Timestamp,
    pub value: f64,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct SummaryResponse {
    points: Vec<SummaryPoint>,
    #[serde(default)]
    borrowed: Option<Borrowed>,
}

/// Hourly summaries from `since`, an RFC 3339 timestamp. Oldest first.
pub async fn entity_summary(
    entity_id: &EntityId,
    since: &str,
) -> Result<(Vec<SummaryPoint>, Option<Borrowed>), String> {
    let since = web_sys::js_sys::encode_uri_component(since)
        .as_string()
        .unwrap_or_else(|| since.to_owned());
    let response = Request::get(&format!("{HISTORY_URL}/{entity_id}/summary?since={since}"))
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        let status = response.status();
        return Err(match response.json::<Refused>().await {
            Ok(refused) => refused.error,
            Err(_) => format!("Irori refused that ({status})"),
        });
    }
    response
        .json::<SummaryResponse>()
        .await
        .map(|summary| (summary.points, summary.borrowed))
        .map_err(|error| format!("The response from Irori could not be read: {error}"))
}

/// Whether a model can answer, and the fields the Settings card edits. The key itself is absent.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AssistantStatus {
    pub ready: bool,
    pub mode: String,
    pub model: Option<String>,
    pub detail: String,
    pub credential: String,
    pub local_tag: String,
    pub library: String,
    pub library_index: String,
    pub ollama: String,
    /// Whether the Ollama here is the one Irori installed, and so can remove.
    #[serde(default)]
    pub managed: bool,
    #[serde(default)]
    pub pulled: Vec<PulledModel>,
    pub preset: String,
    pub base_url: String,
    pub cloud_model: String,
    pub cloud: bool,
    /// Memory a model could be loaded into right now, and how much the machine has.
    #[serde(default)]
    pub memory_free: u64,
    #[serde(default)]
    pub memory_total: u64,
    /// The context a local model is asked to be loaded with, in tokens, and the bounds on it.
    #[serde(default)]
    pub local_context: u64,
    #[serde(default)]
    pub context_min: u64,
    #[serde(default)]
    pub context_max: u64,
    /// What the person wants the assistant to keep to in every conversation.
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub instructions_max: usize,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PulledModel {
    pub name: String,
    pub size: u64,
    pub active: bool,
    /// Whether it is in memory now.
    #[serde(default)]
    pub loaded: bool,
    /// About how much memory it takes once loaded.
    #[serde(default)]
    pub needs: u64,
    /// The most context it was made for, when it says.
    #[serde(default)]
    pub context_most: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AssistantMessage {
    pub role: String,
    pub body: String,
}

pub async fn fetch_assistant() -> Result<AssistantStatus, String> {
    let response = Request::get("/api/assistant")
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response.json().await.map_err(unreachable)
}

pub async fn save_assistant(body: &serde_json::Value) -> Result<AssistantStatus, String> {
    let response = put("/api/assistant")
        .json(body)
        .map_err(|error| error.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response.json().await.map_err(unreachable)
}

/// A question Irori is still answering, or one whose answer failed, as a page that wasn't
/// there for it finds it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AssistantPending {
    pub question: String,
    /// The answer so far.
    #[serde(default)]
    pub text: String,
    /// The tool being run, or `queued`.
    #[serde(default)]
    pub step: Option<String>,
    /// Seconds since it was asked.
    #[serde(default)]
    pub seconds: u32,
    /// Why it failed. Absent while it is still being answered.
    #[serde(default)]
    pub failed: Option<String>,
}

/// One conversation: what was said, and the question being answered now if there is one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AssistantThread {
    pub turns: Vec<AssistantMessage>,
    #[serde(default)]
    pub pending: Option<AssistantPending>,
    /// How much of the model's context the last answer took. Absent before the first one.
    #[serde(default)]
    pub context: Option<AssistantContext>,
}

/// How much of a model's context a conversation took, as of its last answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct AssistantContext {
    /// Tokens: what the model was sent, and what it answered.
    pub used: u64,
    /// The context it had, for a model on this machine. A cloud model's isn't Irori's to know.
    #[serde(default)]
    pub size: Option<u64>,
}

pub async fn assistant_transcript(scope: &str) -> Result<AssistantThread, String> {
    let response = Request::get(&format!(
        "/api/assistant/transcript/{}",
        encode_scope(scope)
    ))
    .send()
    .await
    .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response.json().await.map_err(unreachable)
}

pub async fn assistant_clear(scope: &str) -> Result<(), String> {
    let response = delete(&format!(
        "/api/assistant/transcript/{}",
        encode_scope(scope)
    ))
    .send()
    .await
    .map_err(unreachable)?;
    checked(response).await
}

/// One thing a streamed answer said on its way.
#[derive(Debug, Clone, PartialEq)]
pub enum Streamed {
    /// More of the answer.
    Delta(String),
    /// The model has gone to look something up. The tool's name.
    Step(String),
    /// The model drew on the floorplan being edited. The whole plan as it now stands, for the
    /// Floorplan page to take as its working copy; nothing has been saved.
    Plan(Box<Floorplan>),
    /// The model asked for floors or rooms to be removed. It can't remove them: the person is
    /// asked here, and the page removes what they say yes to.
    Confirm(Vec<Removal>),
    /// The model filled in the helper builder: `{kind, name, settings, entities}`, checked
    /// and not made. The builder takes it for the person to change and Create.
    Helper(serde_json::Value),
    /// The model suggested a new version of the automation open in the editor. Nothing
    /// has been saved; the canvas takes it for the person to change, backtest and Save.
    Flow(serde_json::Value),
    Failed(String),
    Done,
}

/// Where a download has got to. `total` is 0 while it isn't known.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Progress {
    pub status: String,
    pub completed: u64,
    pub total: u64,
}

/// A floor or a room the assistant asked to have removed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Removal {
    /// `floor` or `area`.
    pub kind: String,
    pub id: String,
    pub name: String,
}

/// A picture or a PDF given with a question: a floorplan somebody already has, for the model
/// to draw the home from. `data` is the file in base64.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Attachment {
    pub name: String,
    pub media_type: String,
    pub data: String,
}

/// A file's bytes as base64, which is how it travels inside a question.
pub fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let three = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let sixes = [
            three[0] >> 2,
            (three[0] & 0b11) << 4 | three[1] >> 4,
            (three[1] & 0b1111) << 2 | three[2] >> 6,
            three[2] & 0b11_1111,
        ];
        for (place, six) in sixes.into_iter().enumerate() {
            // Past the end of the file there is nothing to say, and `=` says so.
            if place <= chunk.len() {
                text.push(char::from(LETTERS[usize::from(six)]));
            } else {
                text.push('=');
            }
        }
    }
    text
}

/// Asks, and hands each piece of the answer to `on` as it arrives. `plan` is the floorplan on
/// the page the question comes from — what the model may draw on — and `attachment` a picture
/// or PDF to draw it from.
pub async fn assistant_ask(
    scope: &str,
    message: &str,
    plan: Option<&Floorplan>,
    attachment: Option<&Attachment>,
    on: impl FnMut(Streamed),
) -> Result<(), String> {
    let mut body = serde_json::json!({ "scope": scope, "message": message });
    if let Some(plan) = plan {
        body["plan"] = serde_json::to_value(plan).map_err(|error| error.to_string())?;
    }
    if let Some(attachment) = attachment {
        body["attachment"] = serde_json::to_value(attachment).map_err(|error| error.to_string())?;
    }
    stream("/api/assistant/turns", &body, on).await
}

/// Joins the answer `scope` is in the middle of, from its first word. Irori carries on
/// answering whether or not a page is reading, so this is how one that came back catches up.
pub async fn assistant_follow(scope: &str, on: impl FnMut(Streamed)) -> Result<(), String> {
    let url = format!("/api/assistant/turns/{}", encode_scope(scope));
    read_stream(Request::get(&url).send().await.map_err(unreachable)?, on).await
}

/// Stops the answer `scope` is in the middle of. Nothing of it is kept.
pub async fn assistant_stop(scope: &str) -> Result<(), String> {
    let response = post(&format!(
        "/api/assistant/turns/{}/stop",
        encode_scope(scope)
    ))
    .send()
    .await
    .map_err(unreachable)?;
    checked(response).await
}

/// Installs Ollama if it is missing, then pulls a tag. `on` hears how far along it is.
pub async fn assistant_pull(tag: &str, mut on: impl FnMut(Progress)) -> Result<(), String> {
    let body = serde_json::json!({ "tag": tag });
    stream("/api/assistant/pull", &body, |event| {
        if let Streamed::Delta(line) = event
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
        {
            on(Progress {
                status: value["status"].as_str().unwrap_or_default().to_owned(),
                completed: value["completed"].as_u64().unwrap_or(0),
                total: value["total"].as_u64().unwrap_or(0),
            });
        }
    })
    .await
}

/// Installs and starts Irori's own Ollama, with no model. `on` hears how far along it is.
pub async fn assistant_install(mut on: impl FnMut(Progress)) -> Result<(), String> {
    stream("/api/assistant/install", &serde_json::json!({}), |event| {
        if let Streamed::Delta(line) = event
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
        {
            on(Progress {
                status: value["status"].as_str().unwrap_or_default().to_owned(),
                completed: value["completed"].as_u64().unwrap_or(0),
                total: value["total"].as_u64().unwrap_or(0),
            });
        }
    })
    .await
}

pub async fn assistant_forget(tag: &str) -> Result<AssistantStatus, String> {
    let response = post("/api/assistant/forget")
        .json(&serde_json::json!({ "tag": tag }))
        .map_err(|error| error.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response.json().await.map_err(unreachable)
}

/// Loads a downloaded model into memory, or lets it go.
pub async fn assistant_hold(tag: &str, load: bool) -> Result<AssistantStatus, String> {
    let url = if load {
        "/api/assistant/load"
    } else {
        "/api/assistant/unload"
    };
    let response = post(url)
        .json(&serde_json::json!({ "tag": tag }))
        .map_err(|error| error.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response.json().await.map_err(unreachable)
}

pub async fn assistant_uninstall() -> Result<AssistantStatus, String> {
    let response = post("/api/assistant/uninstall")
        .send()
        .await
        .map_err(unreachable)?;
    if !response.ok() {
        return match checked(response).await {
            Err(reason) => Err(reason),
            Ok(()) => Err("the server refused without a reason".into()),
        };
    }
    response.json().await.map_err(unreachable)
}

/// Asks the cloud model that is set up whether it answers, and says why when it doesn't.
pub async fn assistant_check() -> Result<(), String> {
    let response = post("/api/assistant/check")
        .send()
        .await
        .map_err(unreachable)?;
    checked(response).await
}

/// The models the cloud provider in the card's `fields` offers, to suggest as the model is
/// typed. Irori asks the provider, so a saved key never comes to the page. Anything that goes
/// wrong is no suggestions.
pub async fn assistant_models(fields: &serde_json::Value) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Listed {
        models: Vec<String>,
    }
    let Ok(request) = post("/api/assistant/models").json(fields) else {
        return Vec::new();
    };
    match request.send().await {
        Ok(response) if response.ok() => response
            .json::<Listed>()
            .await
            .map(|listed| listed.models)
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn encode_scope(scope: &str) -> String {
    scope.replace(':', "%3A")
}

/// Posts `body` and reads the reply as it arrives, not once it has all arrived: that is what
/// lets the page show an answer being written.
async fn stream(
    url: &str,
    body: &serde_json::Value,
    on: impl FnMut(Streamed),
) -> Result<(), String> {
    let response = post(url)
        .json(body)
        .map_err(|error| error.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read_stream(response, on).await
}

/// Reads a reply made of events, handing each to `on`, until it says it is done or failed.
async fn read_stream(
    response: gloo_net::http::Response,
    mut on: impl FnMut(Streamed),
) -> Result<(), String> {
    use web_sys::js_sys::{Reflect, Uint8Array};
    use web_sys::wasm_bindgen::{JsCast as _, JsValue};

    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("Irori refused that ({status})"));
    }
    let Some(body) = response.body() else {
        return Err("Irori returned an empty response.".to_owned());
    };
    let reader: web_sys::ReadableStreamDefaultReader = body.get_reader().unchecked_into();
    let lost = |_| "The response ended before it was complete.".to_owned();
    let mut events = Events::default();
    loop {
        let chunk = wasm_bindgen_futures::JsFuture::from(reader.read())
            .await
            .map_err(lost)?;
        let done = Reflect::get(&chunk, &JsValue::from_str("done"))
            .ok()
            .and_then(|done| done.as_bool())
            .unwrap_or(true);
        if done {
            return Err("The response ended before it was complete.".to_owned());
        }
        let Ok(value) = Reflect::get(&chunk, &JsValue::from_str("value")) else {
            continue;
        };
        for event in events.push(&Uint8Array::new(&value).to_vec()) {
            match event {
                Streamed::Failed(why) => return Err(why),
                Streamed::Done => return Ok(()),
                event => on(event),
            }
        }
    }
}

/// The server's events, out of bytes in whatever size they came. The tail of an unfinished
/// line is kept as bytes, so a character cut by a chunk boundary is whole when it is read.
#[derive(Debug, Default)]
struct Events {
    pending: Vec<u8>,
}

impl Events {
    fn push(&mut self, chunk: &[u8]) -> Vec<Streamed> {
        self.pending.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(at) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=at).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim_end().strip_prefix("data:") else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
                continue;
            };
            if let Some(error) = value["error"].as_str() {
                events.push(Streamed::Failed(error.to_owned()));
            } else if let Some(delta) = value["delta"].as_str() {
                events.push(Streamed::Delta(delta.to_owned()));
            } else if let Some(step) = value["step"].as_str() {
                events.push(Streamed::Step(step.to_owned()));
            } else if let Some(asked) = value.get("confirm") {
                if let Ok(asked) = serde_json::from_value::<Vec<Removal>>(asked.clone()) {
                    events.push(Streamed::Confirm(asked));
                }
            } else if let Some(plan) = value.get("plan") {
                // A plan this page can't read is one it can't draw, so it is left alone
                // rather than taken half-understood.
                if let Ok(plan) = serde_json::from_value::<Floorplan>(plan.clone()) {
                    events.push(Streamed::Plan(Box::new(plan)));
                }
            } else if let Some(helper) = value.get("helper") {
                events.push(Streamed::Helper(helper.clone()));
            } else if let Some(flow) = value.get("flow") {
                events.push(Streamed::Flow(flow.clone()));
            } else if value["done"] == true {
                events.push(Streamed::Done);
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use irori_types::{Availability, Context, Origin, State, SwitchState, Timestamp};

    use super::*;

    fn state(at: &str, on: bool) -> EntityState {
        let at: Timestamp = at.parse().expect("a valid timestamp");
        EntityState {
            entity_id: "switch.plug".parse().expect("a valid entity id"),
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

    #[test]
    fn a_state_never_goes_backwards_on_the_page() {
        let mut home = Home {
            states: vec![state("2026-09-16T10:00:00Z", false)],
            ..Home::default()
        };

        assert!(home.accept(state("2026-09-16T10:00:01Z", true)), "newer");
        assert!(!home.accept(state("2026-09-16T10:00:00Z", false)), "older");
        assert!(
            !home.accept(state("2026-09-16T10:00:01Z", false)),
            "the same instant is the same change, however it reached the page"
        );
        assert_eq!(
            home.states[0].state,
            Some(State::Switch(SwitchState { on: true }))
        );
    }

    #[test]
    fn events_are_read_whole_however_the_bytes_were_cut() {
        let text = "data: {\"delta\":\"café\"}\n\ndata: {\"step\":\"list_devices\"}\n\n\
                    data: {\"delta\":\" 🙂\"}\n\ndata: {\"done\":true}\n\n"
            .as_bytes();
        for cut in 1..text.len() {
            let mut events = Events::default();
            let mut got = events.push(&text[..cut]);
            got.extend(events.push(&text[cut..]));
            assert_eq!(
                got,
                vec![
                    Streamed::Delta("café".into()),
                    Streamed::Step("list_devices".into()),
                    Streamed::Delta(" 🙂".into()),
                    Streamed::Done,
                ],
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn a_file_is_written_in_base64_whatever_its_length() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"A"), "QQ==");
        assert_eq!(base64(b"AB"), "QUI=");
        assert_eq!(base64(b"ABC"), "QUJD");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd, 0xfc]), "//79/A==");
    }

    /// A plan the model drew arrives whole, and one this page can't read is not taken.
    #[test]
    fn a_plan_the_model_drew_is_read_off_the_stream() {
        let mut events = Events::default();
        let got = events.push(
            b"data: {\"plan\":{\"floors\":{\"ground\":{\"walls\":[{\"from\":[0,0],\"to\":[400,0]}]}}}}\n\n\
              data: {\"plan\":{\"storeys\":{}}}\n\ndata: {\"done\":true}\n\n",
        );
        let [Streamed::Plan(plan), Streamed::Done] = got.as_slice() else {
            panic!("{got:?}");
        };
        let ground = plan.floors.values().next().expect("one floor");
        assert_eq!(ground.walls.len(), 1);
    }

    /// A helper the model filled in comes through whole, for the builder to take.
    #[test]
    fn a_helper_the_model_filled_in_is_read_off_the_stream() {
        let mut events = Events::default();
        let got = events.push(
            b"data: {\"helper\":{\"kind\":\"toggles\",\"name\":\"Guests\",\"settings\":{}}}\n\n",
        );
        let [Streamed::Helper(helper)] = got.as_slice() else {
            panic!("{got:?}");
        };
        assert_eq!(helper["kind"], "toggles");
    }

    /// A flow the model suggested comes through whole, for the canvas to take.
    #[test]
    fn a_flow_the_model_suggested_is_read_off_the_stream() {
        let mut events = Events::default();
        let got =
            events.push(b"data: {\"flow\":{\"id\":\"hall\",\"name\":\"Hall\",\"nodes\":{}}}\n\n");
        let [Streamed::Flow(flow)] = got.as_slice() else {
            panic!("{got:?}");
        };
        assert_eq!(flow["id"], "hall");
    }

    #[test]
    fn a_failure_is_an_event_of_its_own() {
        let mut events = Events::default();
        assert_eq!(
            events.push(b"data: {\"error\":\"no model\"}\n"),
            vec![Streamed::Failed("no model".into())]
        );
    }
}

// ---- who is there, and where the home is (`server/auth.rs`, `server/people.rs`) -----------

const SESSION_URL: &str = "/api/session";
const USERS_URL: &str = "/api/users";
const PLACE_URL: &str = "/api/place";

/// What the page boots from: whether Irori asks who is there, who this browser is, and how
/// far the home has been set up.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Session {
    pub locked: bool,
    #[serde(default)]
    pub user: Option<irori_types::User>,
    /// Whether this browser may change how the home is set up.
    pub owner: bool,
    pub setup: Setup,
    /// Whether the home has no owner and this browser has yet to give its setup code: until it
    /// does, nothing but the welcome's first step is answered.
    #[serde(default)]
    pub code: bool,
}

impl Session {
    /// Signed in as somebody who has only some rooms of the home (`docs/specs/access.md` §1):
    /// what the home answers them is already only theirs, and the pages for the home as a whole
    /// are not offered.
    pub fn limited(&self) -> bool {
        !self.owner && self.user.as_ref().is_some_and(|user| user.areas.is_some())
    }

    /// Locked, and this browser is nobody yet, or the setup code is still to be given:
    /// nothing it asks for will be answered.
    pub fn shut_out(&self) -> bool {
        self.code || (self.locked && self.user.is_none())
    }

    /// Whether to show the sign-in page. Not while the home has no owner who could sign in
    /// (theirs forgotten and taken out of the files, somebody else's still there): then it is
    /// the welcome that is shown, to set the owner up again.
    pub fn must_sign_in(&self) -> bool {
        self.shut_out() && self.setup.owner
    }

    /// Whether the welcome should open by itself: the home has no owner who can sign in yet.
    pub fn wants_welcome(&self) -> bool {
        !self.setup.owner
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Setup {
    pub owner: bool,
    pub place: bool,
}

async fn read<T: for<'de> Deserialize<'de>>(
    response: gloo_net::http::Response,
) -> Result<T, String> {
    if !response.ok() {
        let status = response.status();
        return Err(match response.json::<Refused>().await {
            Ok(refused) => refused.error,
            Err(_) => format!("Irori refused that ({status})"),
        });
    }
    response
        .json::<T>()
        .await
        .map_err(|e| format!("The response from Irori could not be read: {e}"))
}

pub async fn fetch_session() -> Result<Session, String> {
    read(
        Request::get(SESSION_URL)
            .send()
            .await
            .map_err(unreachable)?,
    )
    .await
}

pub async fn sign_in(user: &str, password: &str) -> Result<Session, String> {
    let response = post(SESSION_URL)
        .json(&serde_json::json!({ "user": user, "password": password }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

pub async fn sign_out() -> Result<(), String> {
    checked(delete(SESSION_URL).send().await.map_err(unreachable)?).await
}

/// Sets up the home's owner, with the password that locks it.
/// Gives the setup code a home with no owner asks for. The answer is a cookie that carries it.
pub async fn give_setup_code(code: &str) -> Result<(), String> {
    let response = post("/api/setup/code")
        .json(&serde_json::json!({ "code": code }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    if response.ok() {
        return Ok(());
    }
    let status = response.status();
    Err(match response.json::<Refused>().await {
        Ok(refused) => refused.error,
        Err(_) => format!("Irori refused that ({status})"),
    })
}

pub async fn set_up(name: &Name, password: &str) -> Result<Session, String> {
    let response = post("/api/setup")
        .json(&serde_json::json!({ "name": name, "password": password }))
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

/// One person, as Settings shows them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UserRow {
    pub id: irori_types::UserId,
    pub name: Name,
    pub role: irori_types::Role,
    /// The rooms they have. Absent: the whole home (`docs/specs/access.md` §1).
    #[serde(default)]
    pub areas: Option<Vec<irori_types::AreaId>>,
    pub has_password: bool,
}

pub async fn fetch_users() -> Result<Vec<UserRow>, String> {
    read(Request::get(USERS_URL).send().await.map_err(unreachable)?).await
}

pub async fn add_user(
    name: &Name,
    role: irori_types::Role,
    password: &str,
    areas: Option<&[irori_types::AreaId]>,
) -> Result<Vec<UserRow>, String> {
    let mut body = serde_json::json!({ "name": name, "role": role, "password": password });
    if let Some(areas) = areas {
        body["areas"] = serde_json::json!(areas);
    }
    let response = post(USERS_URL)
        .json(&body)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

/// Changes a person: any of their name, what they may do, and their password (an empty one
/// takes it away).
pub async fn edit_user(
    id: &irori_types::UserId,
    edit: &serde_json::Value,
) -> Result<Vec<UserRow>, String> {
    let response = patch(&format!("{USERS_URL}/{id}"))
        .json(edit)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

/// A program's access token, as Settings lists it. The secret is never in this.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TokenRow {
    pub id: irori_types::TokenId,
    pub name: String,
    pub scopes: Vec<irori_types::ApiScope>,
    #[serde(default)]
    pub extension: Option<irori_types::ExtensionId>,
    pub created: u64,
}

/// The secret, the only time the server sends it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CreatedToken {
    pub secret: String,
}

pub async fn fetch_tokens() -> Result<Vec<TokenRow>, String> {
    read(
        Request::get("/api/tokens")
            .send()
            .await
            .map_err(unreachable)?,
    )
    .await
}

pub async fn create_token(body: &serde_json::Value) -> Result<CreatedToken, String> {
    let response = post("/api/tokens")
        .json(body)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

pub async fn revoke_token(id: &irori_types::TokenId) -> Result<(), String> {
    checked(
        delete(&format!("/api/tokens/{id}"))
            .send()
            .await
            .map_err(unreachable)?,
    )
    .await
}

pub async fn remove_user(id: &irori_types::UserId) -> Result<Vec<UserRow>, String> {
    let response = delete(&format!("{USERS_URL}/{id}"))
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

pub async fn fetch_place() -> Result<irori_types::HomeSettings, String> {
    read(Request::get(PLACE_URL).send().await.map_err(unreachable)?).await
}

pub async fn save_place(
    home: &irori_types::HomeSettings,
) -> Result<irori_types::HomeSettings, String> {
    let response = put(PLACE_URL)
        .json(home)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(unreachable)?;
    read(response).await
}

// ---- the map's two questions, asked of the internet, never of Irori -----------------------
//
// Where an address is, and what time zone a point is in. Both are extras: with no internet
// the map area says so, and typed coordinates and the time zone list carry on.

/// A place an address search found.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub label: String,
    pub latitude: f64,
    pub longitude: f64,
}

/// Looks an address up with OpenStreetMap's Nominatim. Once per search, never per keystroke:
/// that is its usage policy, and the polite thing besides.
pub async fn find_address(query: &str) -> Result<Vec<Found>, String> {
    #[derive(Deserialize)]
    struct Hit {
        display_name: String,
        lat: String,
        lon: String,
    }
    let asked: String = web_sys::js_sys::encode_uri_component(query).into();
    let url = format!("https://nominatim.openstreetmap.org/search?format=jsonv2&limit=6&q={asked}");
    let offline = |error: gloo_net::Error| {
        leptos::logging::error!("{error}");
        "Cannot reach the address search. Is this browser online?".to_owned()
    };
    let response = Request::get(&url).send().await.map_err(offline)?;
    if !response.ok() {
        return Err(format!("The address search returned {}", response.status()));
    }
    let hits: Vec<Hit> = response.json().await.map_err(offline)?;
    Ok(hits
        .into_iter()
        .filter_map(|hit| {
            Some(Found {
                label: hit.display_name,
                latitude: hit.lat.parse().ok()?,
                longitude: hit.lon.parse().ok()?,
            })
        })
        .collect())
}

/// The time zone a point is in, asked of Open-Meteo. `None` when it can't be reached or
/// doesn't say: the zone is then the person's to pick.
pub async fn zone_at(latitude: f64, longitude: f64) -> Option<String> {
    #[derive(Deserialize)]
    struct Answer {
        timezone: String,
    }
    let url = format!(
        "https://api.open-meteo.com/v1/forecast?latitude={latitude}&longitude={longitude}\
         &current=temperature_2m&timezone=auto"
    );
    let response = Request::get(&url).send().await.ok()?;
    if !response.ok() {
        return None;
    }
    let answer: Answer = response.json().await.ok()?;
    // Out at sea it answers "GMT", which is nobody's home.
    answer.timezone.contains('/').then_some(answer.timezone)
}
