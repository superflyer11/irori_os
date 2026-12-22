//! Extension manifests: what an extension is, what it contributes, and what it's allowed to do.
//! See `docs/specs/extensions.md`.
//!
//! Manifests are written as TOML (`irori-extension.toml`) and read through the JSON data model,
//! so the same types and JSON Schema check them whatever the file format.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::id::{LINE_SEPARATORS, check_text, err, string_newtype, text_pattern};
use crate::release_version::is_release_version;
use crate::{Description, EntityKind, ExtensionId, IdError, InvariantError, Name, ProtocolId};

/// The contents of an extension's `irori-extension.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtensionManifest {
    pub extension: ExtensionInfo,
    /// What the extension adds to Irori, by contribution kind.
    #[serde(default, skip_serializing_if = "Contributions::is_empty")]
    pub contributes: Contributions,
    /// What the extension may access. Shown to the owner for approval at install.
    #[serde(default, skip_serializing_if = "Permissions::is_empty")]
    pub permissions: Permissions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtensionManifest {
    extension: ExtensionInfo,
    #[serde(default)]
    contributes: Contributions,
    #[serde(default)]
    permissions: Permissions,
}

impl<'de> Deserialize<'de> for ExtensionManifest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawExtensionManifest::deserialize(deserializer)?;
        let manifest = ExtensionManifest {
            extension: raw.extension,
            contributes: raw.contributes,
            permissions: raw.permissions,
        };
        manifest.validate().map_err(serde::de::Error::custom)?;
        Ok(manifest)
    }
}

impl ExtensionManifest {
    /// Checks the rules that span fields. Deserialization runs this; call it yourself when
    /// building a manifest in code.
    pub fn validate(&self) -> Result<(), InvariantError> {
        if self.extension.entity_format == 0 {
            return Err(InvariantError(
                "entity_format starts at 1; leave it out for the first format".into(),
            ));
        }
        self.contributes.validate()?;
        self.permissions.validate()?;
        if self.extension.inbound {
            if self.run_command().is_some() {
                return Err(InvariantError(
                    "an extension that connects to Irori has no `run` command; it dials in itself"
                        .into(),
                ));
            }
            if self.contributes.protocol.is_empty() && !self.is_engine() {
                return Err(InvariantError(
                    "`inbound` is for a protocol or an automation engine".into(),
                ));
            }
        }
        Ok(())
    }

    /// The id of the protocol this extension contributes, if any. It's always the extension
    /// id (ROADMAP D25).
    pub fn protocol_id(&self) -> Option<ProtocolId> {
        (!self.contributes.protocol.is_empty()).then(|| {
            ProtocolId::try_from(self.extension.id.as_str())
                .expect("extension ids and protocol ids share the slug format")
        })
    }

    /// The command that starts this extension's process: its protocol's or its engine's. An
    /// extension runs at most one process (`docs/specs/automations.md` §B1).
    pub fn run_command(&self) -> Option<&RunCommand> {
        self.contributes
            .protocol
            .first()
            .and_then(|p| p.run.as_ref())
            .or_else(|| {
                self.contributes
                    .automation
                    .first()
                    .and_then(|a| a.run.as_ref())
            })
    }

    /// Whether it contributes an automation engine.
    pub fn is_engine(&self) -> bool {
        !self.contributes.automation.is_empty()
    }

    /// Its page in the sidebar, if it has one.
    pub fn app(&self) -> Option<&AppContribution> {
        self.contributes.app.first()
    }

    /// Parts of the manifest this version of Irori ignores. Not errors: an extension can offer
    /// newer contribution kinds and still work on an older core. Show these to the user.
    pub fn warnings(&self) -> Vec<String> {
        let id = &self.extension.id;
        let mut warnings = Vec::new();
        for (kind, entries) in [
            ("dashboard", &self.contributes.dashboard),
            ("card", &self.contributes.card),
        ] {
            if !entries.is_empty() {
                warnings.push(format!(
                    "extension `{id}`: `contributes.{kind}` is not supported by this version of Irori yet; ignoring it"
                ));
            }
        }
        for kind in self.contributes.other.keys() {
            warnings.push(format!(
                "extension `{id}`: `contributes.{kind}` is not a contribution kind this version of Irori knows; ignoring it"
            ));
        }
        warnings
    }
}

/// The `[extension]` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtensionInfo {
    /// Also the id of the protocol it contributes, if any (ROADMAP D25).
    pub id: ExtensionId,
    pub name: Name,
    pub version: Version,
    /// Which versions of Irori it works with, e.g. `>=0.1.0, <0.2.0`.
    pub irori: CoreRequirement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Description>,
    /// Who wrote or maintains the extension, as given by the author (not verified remotely).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Author>,
    /// License as an SPDX expression, e.g. `Apache-2.0` or `MIT OR Apache-2.0`, as given by the
    /// author (not verified remotely).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<SpdxExpression>,
    /// Address of the extension's repository (`http://` or `https://`), as given by the author
    /// (not verified remotely).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceUrl>,
    /// JSON Schema for the extension's settings, relative to the package root. External
    /// extensions only: a built-in extension's schema comes from its Rust config type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<PackagePath>,
    /// A square SVG, relative to the package root, shown beside the extension and its devices so
    /// they can be told apart at a glance. Always displayed as an image, never inlined into a
    /// page, so it can't run script. A built-in extension embeds the file as well
    /// (`Protocol::ICON`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<PackagePath>,
    /// Which version of the entity format it reads, when it reads entities and states through
    /// the API (an automation engine, its page). Left out, it's 1: what every extension built
    /// before formats existed reads. Irori sends it entities and states in that format, leaving
    /// out what the format doesn't have (`docs/specs/extensions.md` §5).
    #[serde(
        default = "crate::format::first",
        skip_serializing_if = "crate::format::is_first"
    )]
    #[schemars(range(min = 1))]
    pub entity_format: u32,
    /// The program connects to Irori, instead of Irori starting it (`docs/specs/api.md` §6).
    /// No `run` command: there is no binary in the package to launch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inbound: bool,
}

/// The `[contributes]` table: one list per contribution kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(transform = crate::schema::contributions_other_kinds)]
pub struct Contributions {
    /// At most one per extension in this version (ROADMAP D25).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 1))]
    pub protocol: Vec<ProtocolContribution>,
    /// Reserved for Phase 2c; read but ignored, with a warning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dashboard: Vec<ReservedContribution>,
    /// Reserved for Phase 2c; read but ignored, with a warning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub card: Vec<ReservedContribution>,
    /// A page of its own in the sidebar (`docs/specs/automations.md` §B3). At most one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 1))]
    pub app: Vec<AppContribution>,
    /// An automation engine (`docs/specs/automations.md` §B2). At most one, and not alongside a
    /// protocol: an extension runs one process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 1))]
    pub automation: Vec<AutomationContribution>,
    /// Kinds this version of Irori doesn't know; read but ignored, with a warning.
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: BTreeMap<String, Vec<ReservedContribution>>,
}

/// A contribution of a kind this version of Irori doesn't implement. Kept as written.
pub type ReservedContribution = serde_json::Map<String, serde_json::Value>;

impl Contributions {
    pub fn is_empty(&self) -> bool {
        self.protocol.is_empty()
            && self.dashboard.is_empty()
            && self.card.is_empty()
            && self.app.is_empty()
            && self.automation.is_empty()
            && self.other.is_empty()
    }

    fn validate(&self) -> Result<(), InvariantError> {
        if self.protocol.len() > 1 {
            return Err(InvariantError(format!(
                "an extension contributes at most one protocol (found {})",
                self.protocol.len()
            )));
        }
        for (i, protocol) in self.protocol.iter().enumerate() {
            protocol
                .validate()
                .map_err(|e| InvariantError(format!("contributes.protocol[{i}]: {e}")))?;
        }
        if self.automation.len() > 1 {
            return Err(InvariantError(format!(
                "an extension contributes at most one automation engine (found {})",
                self.automation.len()
            )));
        }
        if self.app.len() > 1 {
            return Err(InvariantError(format!(
                "an extension contributes at most one app (found {})",
                self.app.len()
            )));
        }
        if !self.protocol.is_empty() && !self.automation.is_empty() {
            return Err(InvariantError(
                "an extension runs one process: contribute a protocol or an automation engine, not both"
                    .into(),
            ));
        }
        for app in &self.app {
            if !app.entry.as_str().ends_with(".html") {
                return Err(InvariantError(format!(
                    "contributes.app: entry `{}` must be an .html page",
                    app.entry
                )));
            }
        }
        Ok(())
    }
}

/// A `[[contributes.automation]]` entry: the extension is an automation engine. It watches the
/// home and calls services through the engine operations (`docs/specs/automations.md` §B2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutomationContribution {
    /// How to start it, for external extensions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunCommand>,
}

/// A `[[contributes.app]]` entry: a page of the extension's own, with an entry in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppContribution {
    /// The sidebar entry's text, e.g. "Automations".
    pub label: Name,
    /// The page, relative to the package root, e.g. `app/index.html`.
    pub entry: PackagePath,
    /// Where it appears. Only the sidebar in this version.
    #[serde(default, skip_serializing_if = "AppPlacement::is_sidebar")]
    pub placement: AppPlacement,
    /// Lets regular users open this page. That is trust handed to the extension, which says
    /// "I limit what a person can do with this": the shell tells it who is asking, and what a
    /// person's own rooms hold is the extension's to enforce (`docs/specs/access.md` §4.1).
    /// Until permissions are approved one by one (ROADMAP C26), only official extensions are
    /// given it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub users: bool,
}

/// Where an app's entry appears.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppPlacement {
    #[default]
    Sidebar,
}

impl AppPlacement {
    fn is_sidebar(&self) -> bool {
        matches!(self, Self::Sidebar)
    }
}

/// A `[[contributes.protocol]]` entry: the extension brings in devices and entities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProtocolContribution {
    /// Where its devices live and how it hears about changes. Shown as a badge.
    pub iot_class: IotClass,
    /// The kinds of entity it creates. It must handle the standard services of each kind.
    #[schemars(length(min = 1), extend("uniqueItems" = true))]
    pub entity_kinds: Vec<EntityKind>,
    /// How to start it, for external extensions. Built-in extensions leave this out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunCommand>,
    /// Actions the UI can trigger beyond passively finding devices (`docs/specs/protocols.md`
    /// §5) — Zigbee's "permit joining," say. Empty for a protocol with nothing to trigger; this
    /// only declares that an action exists, not that it's usable right now (the protocol says
    /// that at runtime, `set_available_actions`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<ProtocolAction>,
    /// Whether removing one of its devices also has to take the device off a network the
    /// protocol keeps (`docs/specs/protocols.md` §5) — a Zigbee device stays paired until the
    /// network lets it go. With this set, removing a device asks the protocol to unpair it
    /// first, and the device is gone rather than back among what was found.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unpairs: bool,
    /// What to check when a device isn't found, shown on its "+ Add device" screen with a
    /// button to its settings: "A device on Wi-Fi may not answer the search. Add its IP address
    /// to Known hosts.", say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 300))]
    pub missing_hint: Option<String>,
    /// Whether it can read the history the system it bridges kept before Irori did
    /// (`docs/specs/protocols.md` §5.7). With this set, a page or an engine asking for an
    /// entity's history from before Irori began recording it is sent `past_history`. Nothing
    /// asks a protocol that leaves it out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history: bool,
    /// The extensions that may ask it questions (`docs/specs/protocols.md` §5.5): Automations
    /// asking a bridge for the other system's own automations, say. The one asked decides who
    /// may ask; nobody may unless named here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("uniqueItems" = true))]
    pub answers: Vec<ExtensionId>,
    /// Whether it changed something outside Irori that it has to undo before it's removed
    /// (`docs/specs/protocols.md` §5.6): a Home Assistant automation it switched off, say. With
    /// this set, removing the extension first asks it to tidy up (`removing`), and an error it
    /// answers keeps it installed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tidies_up: bool,
}

impl ProtocolContribution {
    fn validate(&self) -> Result<(), InvariantError> {
        if self.entity_kinds.is_empty() {
            return Err(InvariantError(
                "entity_kinds must list at least one entity kind".into(),
            ));
        }
        no_duplicates("entity_kinds", &self.entity_kinds)?;
        no_duplicates("contributes.protocol.answers", &self.answers)?;
        let action_ids: Vec<&str> = self.actions.iter().map(|a| a.id.as_str()).collect();
        no_duplicates("contributes.protocol.actions ids", &action_ids)?;
        for action in &self.actions {
            // A slug, so the id is one URL path segment. The UI posts to
            // `/api/extensions/{id}/actions/{action_id}` without encoding; a `/`, `?`,
            // or `#` would not round-trip.
            if let Err(error) = crate::id::check_slug("action id", &action.id) {
                return Err(InvariantError(format!(
                    "contributes.protocol.actions: {error}"
                )));
            }
            if action.label.trim().is_empty() {
                return Err(InvariantError(format!(
                    "contributes.protocol.actions: action `{}` needs a non-empty label",
                    action.id
                )));
            }
            check_ways(action)?;
            if action.on_open && !action.ways.is_empty() {
                return Err(InvariantError(format!(
                    "contributes.protocol.actions: action `{}` can't be on_open and have ways",
                    action.id
                )));
            }
            if action
                .answer_within_seconds
                .is_some_and(|seconds| seconds == 0 || seconds > MAX_ACTION_ANSWER_SECONDS)
            {
                return Err(InvariantError(format!(
                    "contributes.protocol.actions: action `{}`'s answer_within_seconds must be \
                     between 1 and {MAX_ACTION_ANSWER_SECONDS}",
                    action.id
                )));
            }
        }
        Ok(())
    }
}

/// A UI-triggerable action a protocol declares — the other half of "dedicated add-device path
/// per protocol," alongside the passive `Waiting` list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProtocolAction {
    /// Its own id, unique within this protocol, e.g. `permit_join`.
    ///
    /// A slug — the same shape as an extension id — because the UI and the API place it in a
    /// URL as one path segment (`/api/extensions/{id}/actions/{action_id}`) without
    /// encoding. Anything with a `/`, `?`, or `#` would not round-trip through that route.
    ///
    /// `validate` is the authority: a manifest is always parsed through it, whatever a JSON
    /// Schema consumer independently accepts. The pattern here is the same slug, so the schema
    /// rejects the same ids. Uniqueness across `actions` can't be expressed in JSON Schema —
    /// there is no keyword for "unique by one field of an array item" — so `validate` remains
    /// the only place that catches a repeated id.
    #[schemars(length(min = 1, max = 64), pattern(r"^[a-z0-9]+(_[a-z0-9]+)*$"))]
    pub id: String,
    /// The button's label, e.g. "Permit joining".
    #[schemars(length(min = 1), pattern(r"\S"))]
    pub label: String,
    /// A default duration in seconds, for a timed action — a hint the UI can show (e.g.
    /// "for 60s"), not enforced by the core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u32>,
    /// The ways to do it, for an action that asks a few things first: adding a device that is
    /// already set up elsewhere, or one that's new, say. The page shows a choice between them
    /// (none when there's one), then the chosen way's settings and fields, and sends what was
    /// filled in with the call. Without any, the action is a plain button and the call carries
    /// nothing. At most [`MAX_ACTION_WAYS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 4))]
    pub ways: Vec<ActionWay>,
    /// How long, in seconds, the action may take to answer — for one that does its work before
    /// replying, like adding a device. The core waits this long instead of the usual ten
    /// seconds. At most [`MAX_ACTION_ANSWER_SECONDS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 300))]
    pub answer_within_seconds: Option<u32>,
    /// Where its button is: on "+ Add device" (the default), or on the network map, for one
    /// that's about the network rather than adding to it (Zigbee's scan).
    #[serde(default, skip_serializing_if = "ActionPlace::is_add_device")]
    pub place: ActionPlace,
    /// Run once each time this protocol's "+ Add device" page opens, with no button: a search
    /// for devices, say. Only for a plain action (no `ways`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_open: bool,
}

/// Where an action's button is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionPlace {
    /// On "+ Add device", under the protocol's card.
    #[default]
    AddDevice,
    /// On the network map (the Devices page's Network map tab), beside the networks it draws.
    Network,
}

impl ActionPlace {
    fn is_add_device(&self) -> bool {
        *self == Self::AddDevice
    }
}

/// The longest an action may say it takes to answer (`answer_within_seconds`): five minutes.
/// Past that, a person staring at "Working…" has long since given up.
pub const MAX_ACTION_ANSWER_SECONDS: u32 = 300;

/// The most text one of an action's fields takes, in bytes. A Matter QR payload is under 100;
/// this is generous for any code a person would type or paste.
pub const MAX_ACTION_INPUT: usize = 512;

/// The most ways one action offers, and the most fields and settings one way shows: a form, not
/// a settings page.
pub const MAX_ACTION_WAYS: usize = 4;
pub const MAX_WAY_FIELDS: usize = 4;
pub const MAX_WAY_SETTINGS: usize = 8;

/// One way to do an action (`ProtocolAction::ways`): what the person picks at the top of its
/// form, and what it asks for once picked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionWay {
    /// Its id, sent with the call so the extension knows which way was picked, e.g. `new`. A
    /// slug, unique within the action.
    #[schemars(length(min = 1, max = 64), pattern(r"^[a-z0-9]+(_[a-z0-9]+)*$"))]
    pub id: String,
    /// What the choice says, e.g. "It is new, or reset".
    #[schemars(length(min = 1), pattern(r"\S"))]
    pub label: String,
    /// A sentence under the choice saying when it's the one to pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The extension's own settings this way needs, by their name in its `config_schema`:
    /// Bluetooth and the Wi-Fi network a new device joins, say. The form shows each as the
    /// settings form does, with what's saved already, and saves what changed before the action
    /// runs; a change restarts the extension, and the action waits for it to be back. At most
    /// [`MAX_WAY_SETTINGS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 8))]
    pub settings: Vec<String>,
    /// What the person types for this way, sent with the call: a pairing code, say. Every
    /// field must be filled in. At most [`MAX_WAY_FIELDS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 4))]
    pub fields: Vec<ActionField>,
}

/// A line of text an action's way asks for (`ActionWay::fields`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionField {
    /// Its id, the key the text is sent under, e.g. `code`. A slug, unique within the way.
    #[schemars(length(min = 1, max = 64), pattern(r"^[a-z0-9]+(_[a-z0-9]+)*$"))]
    pub id: String,
    /// The field's label, e.g. "Pairing code".
    #[schemars(length(min = 1), pattern(r"\S"))]
    pub label: String,
    /// A sentence under the field saying where to find what goes in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Example text shown in the empty field, e.g. "3497-011-2332".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

/// An action's ways, each way's fields and settings: ids slugs and unique, labels said, within
/// the limits.
fn check_ways(action: &ProtocolAction) -> Result<(), InvariantError> {
    let refuse = |what: String| {
        Err(InvariantError(format!(
            "contributes.protocol.actions: action `{}`: {what}",
            action.id
        )))
    };
    if action.ways.len() > MAX_ACTION_WAYS {
        return refuse(format!("at most {MAX_ACTION_WAYS} ways"));
    }
    let way_ids: Vec<&str> = action.ways.iter().map(|way| way.id.as_str()).collect();
    if let Err(error) = no_duplicates("way ids", &way_ids) {
        return refuse(error.0);
    }
    for way in &action.ways {
        if let Err(error) = crate::id::check_slug("way id", &way.id) {
            return refuse(error.to_string());
        }
        if way.label.trim().is_empty() {
            return refuse(format!("way `{}` needs a non-empty label", way.id));
        }
        if way.fields.len() > MAX_WAY_FIELDS {
            return refuse(format!("way `{}`: at most {MAX_WAY_FIELDS} fields", way.id));
        }
        if way.settings.len() > MAX_WAY_SETTINGS {
            return refuse(format!(
                "way `{}`: at most {MAX_WAY_SETTINGS} settings",
                way.id
            ));
        }
        let field_ids: Vec<&str> = way.fields.iter().map(|field| field.id.as_str()).collect();
        let settings: Vec<&str> = way.settings.iter().map(String::as_str).collect();
        for (what, ids) in [("field ids", &field_ids), ("settings", &settings)] {
            if let Err(error) = no_duplicates(what, ids) {
                return refuse(format!("way `{}`: {}", way.id, error.0));
            }
        }
        for field in &way.fields {
            if let Err(error) = crate::id::check_slug("field id", &field.id) {
                return refuse(format!("way `{}`: {error}", way.id));
            }
            if field.label.trim().is_empty() {
                return refuse(format!(
                    "way `{}`: field `{}` needs a non-empty label",
                    way.id, field.id
                ));
            }
        }
        if way.settings.iter().any(|name| name.trim().is_empty()) {
            return refuse(format!("way `{}`: a setting's name is empty", way.id));
        }
    }
    Ok(())
}

/// Where a protocol's devices live and how it learns about changes (ROADMAP D24).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IotClass {
    /// On the local network; devices report changes as they happen.
    LocalPush,
    /// On the local network; Irori asks for changes periodically.
    LocalPolling,
    /// Through a cloud service that reports changes as they happen.
    CloudPush,
    /// Through a cloud service that Irori asks periodically.
    CloudPolling,
}

impl IotClass {
    /// Whether it needs the internet to work.
    pub fn is_cloud(self) -> bool {
        matches!(self, Self::CloudPush | Self::CloudPolling)
    }
}

/// How the core starts an external extension's process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunCommand {
    /// The executable, relative to the package root, e.g. `bin/esphome`.
    pub command: PackagePath,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

/// The `[permissions]` table (ROADMAP D23). Everything defaults to "no access".
///
/// A protocol never needs a permission to manage its own devices and entities or to
/// receive service calls for them; these cover reaching anything beyond that.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    /// Irori API access beyond its own devices and entities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("uniqueItems" = true))]
    pub api: Vec<ApiScope>,
    /// Devices on the local network: private and link-local addresses, and mDNS (`.local`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lan: bool,
    /// Bluetooth devices near the machine, through its Bluetooth adapter: scanning for them,
    /// and connecting to them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bluetooth: bool,
    /// Internet hosts it connects to, e.g. `api.switch-bot.com` or `*.example.com`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("uniqueItems" = true))]
    pub network: Vec<NetworkHost>,
    /// Serial or USB devices, e.g. `/dev/ttyUSB0`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("uniqueItems" = true))]
    pub serial: Vec<SerialPath>,
    /// Files and folders on the machine. `$CONFIG` and `$DATA` are Irori's own folders; any
    /// other path means full access to this machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("uniqueItems" = true))]
    pub host_fs: Vec<HostPath>,
    /// Run commands on the machine. Means full access to this machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_shell: bool,
}

impl Permissions {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Whether these permissions amount to full control of the machine Irori runs on. The UI and
    /// CLI must say so plainly, and only the owner may approve them.
    pub fn full_access(&self) -> bool {
        self.host_shell || self.host_fs.iter().any(|p| !p.is_irori_folder())
    }

    fn validate(&self) -> Result<(), InvariantError> {
        no_duplicates("permissions.api", &self.api)?;
        no_duplicates("permissions.network", &self.network)?;
        no_duplicates("permissions.serial", &self.serial)?;
        no_duplicates("permissions.host_fs", &self.host_fs)
    }
}

fn no_duplicates<T: PartialEq + fmt::Display>(
    field: &str,
    items: &[T],
) -> Result<(), InvariantError> {
    for (i, item) in items.iter().enumerate() {
        if items[..i].contains(item) {
            return Err(InvariantError(format!(
                "{field} lists `{item}` more than once"
            )));
        }
    }
    Ok(())
}

/// Access to the Irori API beyond the extension's own devices and entities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum ApiScope {
    /// Read every device, entity, area, and floor.
    #[serde(rename = "registry:read")]
    RegistryRead,
    /// Read every entity's current state.
    #[serde(rename = "states:read")]
    StatesRead,
    /// Subscribe to events, including state changes of every entity.
    #[serde(rename = "events:read")]
    EventsRead,
    /// Call services on any entity, e.g. turn on a light another protocol provides.
    #[serde(rename = "services:call")]
    ServicesCall,
    /// Read the recent history of any entity's state.
    #[serde(rename = "history:read")]
    HistoryRead,
}

impl fmt::Display for ApiScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RegistryRead => "registry:read",
            Self::StatesRead => "states:read",
            Self::EventsRead => "events:read",
            Self::ServicesCall => "services:call",
            Self::HistoryRead => "history:read",
        })
    }
}

// --- Versions -------------------------------------------------------------------------------

/// Largest number allowed in a version component: 9 digits keeps every component in a `u32`.
const VERSION_PART_MAX_DIGITS: usize = 9;

const NUMBER: &str = "(0|[1-9][0-9]{0,8})";
const PRERELEASE_IDENT: &str = "(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)";

/// An extension's version: [Semantic Versioning](https://semver.org) `MAJOR.MINOR.PATCH`, with an
/// optional pre-release (`0.3.0-beta.1`). Build metadata (`+…`) isn't allowed, so equal versions
/// are spelled the same. At most 64 characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Version(String);

string_newtype!(Version, |v| parse_version(v).map(|_| ()));

impl Version {
    /// `(major, minor, patch)`, ignoring any pre-release.
    pub fn release(&self) -> (u32, u32, u32) {
        parse_version(&self.0)
            .expect("Version is validated on construction")
            .0
    }

    /// The part after `-`, if any.
    pub fn pre_release(&self) -> Option<&str> {
        self.0.split_once('-').map(|(_, pre)| pre)
    }
}

type Release = (u32, u32, u32);

fn parse_version(value: &str) -> Result<(Release, Option<&str>), IdError> {
    const WHAT: &str = "version";
    const SHAPE: &str =
        "must be MAJOR.MINOR.PATCH with an optional -pre-release, like 1.4.0 or 0.3.0-beta.1";
    if !is_release_version(value) {
        // The checks below only pick which message names the rule that failed; the acceptance
        // decision is the shared one in `release_version.rs` (also used by `build.rs`).
        if value.len() > 64 {
            return Err(err(WHAT, value, "must be at most 64 characters"));
        }
        if value.contains('+') {
            return Err(err(
                WHAT,
                value,
                "build metadata (`+...`) is not allowed; use a pre-release (`-...`) instead",
            ));
        }
    }
    let (release, pre) = match value.split_once('-') {
        Some((release, pre)) => (release, Some(pre)),
        None => (value, None),
    };
    let release = parse_release(release).ok_or_else(|| err(WHAT, value, SHAPE))?;
    if let Some(pre) = pre {
        let valid_ident = |id: &str| {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !(id.len() > 1 && id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit()))
        };
        if !pre.split('.').all(valid_ident) {
            return Err(err(
                WHAT,
                value,
                "the pre-release must be dot-separated words of letters, digits, and `-`, with no leading zeros in numbers",
            ));
        }
    }
    Ok((release, pre))
}

/// `MAJOR.MINOR.PATCH`: numbers with no leading zeros and at most 9 digits.
fn parse_release(value: &str) -> Option<Release> {
    let number = |part: &str| {
        let digits_ok = !part.is_empty()
            && part.len() <= VERSION_PART_MAX_DIGITS
            && part.bytes().all(|b| b.is_ascii_digit())
            && !(part.len() > 1 && part.starts_with('0'));
        digits_ok.then(|| part.parse::<u32>().ok()).flatten()
    };
    let mut parts = value.split('.');
    let release = (
        number(parts.next()?)?,
        number(parts.next()?)?,
        number(parts.next()?)?,
    );
    parts.next().is_none().then_some(release)
}

impl JsonSchema for Version {
    fn schema_name() -> Cow<'static, str> {
        "Version".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Semantic version MAJOR.MINOR.PATCH with an optional -pre-release, e.g. 1.4.0 or 0.3.0-beta.1. No build metadata. At most 64 characters.",
            "pattern": format!(
                "^{NUMBER}\\.{NUMBER}\\.{NUMBER}(-{PRERELEASE_IDENT}(\\.{PRERELEASE_IDENT})*)?$"
            ),
            "maxLength": 64,
        })
    }
}

/// Which versions of Irori an extension works with: `>=A.B.C`, or `>=A.B.C, <X.Y.Z` with
/// the upper bound above the lower one (checked here, but not by the JSON Schema).
///
/// Deliberately narrower than Cargo's version requirements: one way to write each range.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CoreRequirement(String);

string_newtype!(CoreRequirement, |v| parse_requirement(v).map(|_| ()));

fn parse_requirement(value: &str) -> Result<(Release, Option<Release>), IdError> {
    const SHAPE: &str = "must be `>=A.B.C` or `>=A.B.C, <X.Y.Z`, like `>=0.1.0, <0.2.0`";
    let invalid = || err("Irori version requirement", value, SHAPE);
    let rest = value.strip_prefix(">=").ok_or_else(invalid)?;
    let (lower, upper) = match rest.split_once(", <") {
        Some((lower, upper)) => (lower, Some(upper)),
        None => (rest, None),
    };
    let lower = parse_release(lower).ok_or_else(invalid)?;
    let upper = upper
        .map(|u| parse_release(u).ok_or_else(invalid))
        .transpose()?;
    // Not expressible in JSON Schema, so only Rust checks it.
    if upper.is_some_and(|upper| upper <= lower) {
        return Err(err(
            "Irori version requirement",
            value,
            "matches no version: the upper bound must be above the lower bound",
        ));
    }
    Ok((lower, upper))
}

impl CoreRequirement {
    fn bounds(&self) -> (Release, Option<Release>) {
        parse_requirement(&self.0).expect("CoreRequirement is validated on construction")
    }

    /// Whether Irori `core` satisfies this requirement. A pre-release of Irori counts as its
    /// release, so `0.2.0-dev` satisfies `>=0.2.0`.
    pub fn matches(&self, core: &Version) -> bool {
        let (lower, upper) = self.bounds();
        let core = core.release();
        core >= lower && upper.is_none_or(|upper| core < upper)
    }
}

impl JsonSchema for CoreRequirement {
    fn schema_name() -> Cow<'static, str> {
        "CoreRequirement".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Compatible Irori versions: `>=A.B.C`, or `>=A.B.C, <X.Y.Z`, e.g. `>=0.1.0, <0.2.0`.",
            "pattern": format!("^>={NUMBER}\\.{NUMBER}\\.{NUMBER}(, <{NUMBER}\\.{NUMBER}\\.{NUMBER})?$"),
        })
    }
}

// --- Paths and hosts ------------------------------------------------------------------------

/// One path segment: starts with a letter, digit, or `_` (so never `.`, `..`, or hidden), then
/// letters, digits, `.`, `_`, `-`.
const SEGMENT: &str = "[A-Za-z0-9_][A-Za-z0-9._-]*";

fn is_segment(segment: &str) -> bool {
    segment
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn check_length(what: &'static str, value: &str) -> Result<(), IdError> {
    if value.len() > 255 {
        return Err(err(what, value, "must be at most 255 characters"));
    }
    Ok(())
}

/// A file inside an extension package, relative to its root, e.g. `bin/esphome`. Segments are
/// separated by `/`; none may be empty or start with `.`, so a path can't leave the package.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PackagePath(String);

string_newtype!(PackagePath, check_package_path);

impl PackagePath {
    /// Whether copying this declared file would replace one the packager writes itself.
    ///
    /// The manifest is copied first, then each declared icon and schema. A path of
    /// `irori-extension.toml`, or `bin/<bin_name>` where the built binary is about to be
    /// written, would replace that file and leave a package the host can't run.
    pub fn overwrites_packaged_file(&self, bin_name: &str) -> bool {
        self.as_str() == "irori-extension.toml" || self.as_str() == format!("bin/{bin_name}")
    }
}

fn check_package_path(value: &str) -> Result<(), IdError> {
    const WHAT: &str = "package path";
    check_length(WHAT, value)?;
    if !value.split('/').all(is_segment) {
        return Err(err(
            WHAT,
            value,
            "must be a relative path like `bin/esphome`: `/`-separated names of letters, digits, `.`, `_`, `-`, none starting with `.`",
        ));
    }
    Ok(())
}

impl JsonSchema for PackagePath {
    fn schema_name() -> Cow<'static, str> {
        "PackagePath".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "A path relative to the extension package root, e.g. `bin/esphome`. Segments use letters, digits, `.`, `_`, `-` and do not start with `.`.",
            "pattern": format!("^{SEGMENT}(/{SEGMENT})*$"),
            "maxLength": 255,
        })
    }
}

/// A serial or USB device under `/dev`, e.g. `/dev/ttyUSB0` or `/dev/serial/by-id/usb-…`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SerialPath(String);

string_newtype!(SerialPath, check_serial_path);

fn check_serial_path(value: &str) -> Result<(), IdError> {
    const WHAT: &str = "serial device";
    check_length(WHAT, value)?;
    match value.strip_prefix("/dev/") {
        Some(rest) if rest.split('/').all(is_segment) => Ok(()),
        _ => Err(err(
            WHAT,
            value,
            "must be a device path under /dev, like `/dev/ttyUSB0`",
        )),
    }
}

impl JsonSchema for SerialPath {
    fn schema_name() -> Cow<'static, str> {
        "SerialPath".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "A serial or USB device path under /dev, e.g. `/dev/ttyUSB0`.",
            "pattern": format!("^/dev(/{SEGMENT})+$"),
            "maxLength": 255,
        })
    }
}

/// A file or folder on the machine: under Irori's own folders (`$CONFIG`, `$DATA`, optionally
/// followed by `/sub/path`), or an absolute path (`/`, `/home/pi`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HostPath(String);

string_newtype!(HostPath, check_host_path);

fn check_host_path(value: &str) -> Result<(), IdError> {
    const WHAT: &str = "host path";
    check_length(WHAT, value)?;
    let segments_ok = |rest: &str| {
        rest.is_empty()
            || rest
                .strip_prefix('/')
                .is_some_and(|r| r.split('/').all(is_segment))
    };
    let valid = if let Some(rest) = value
        .strip_prefix("$CONFIG")
        .or_else(|| value.strip_prefix("$DATA"))
    {
        segments_ok(rest)
    } else {
        value == "/" || (!value.is_empty() && segments_ok(value))
    };
    if !valid {
        return Err(err(
            WHAT,
            value,
            "must be `$CONFIG`, `$DATA`, or an absolute path like `/home/pi`, optionally followed by `/`-separated names (no trailing `/`, no names starting with `.`)",
        ));
    }
    Ok(())
}

impl HostPath {
    /// Inside Irori's config or data folder, rather than anywhere on the machine.
    pub fn is_irori_folder(&self) -> bool {
        self.0.starts_with("$CONFIG") || self.0.starts_with("$DATA")
    }
}

impl JsonSchema for HostPath {
    fn schema_name() -> Cow<'static, str> {
        "HostPath".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "`$CONFIG`, `$DATA`, or an absolute path, optionally followed by `/`-separated names, e.g. `$CONFIG/rules` or `/home/pi`. Anything outside `$CONFIG` and `$DATA` means full access to the machine.",
            "pattern": format!("^((\\$CONFIG|\\$DATA)(/{SEGMENT})*|/|(/{SEGMENT})+)$"),
            "maxLength": 255,
        })
    }
}

/// An internet host an extension connects to: a hostname (`api.switch-bot.com`), or every
/// subdomain of one (`*.example.com`). Lowercase, so each host has one spelling.
///
/// Local-network targets are rejected so they can't hide behind this permission: IP addresses,
/// single-label names, and names under local-only domains (`.local`, `.home.arpa`, …) need `lan`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NetworkHost(String);

string_newtype!(NetworkHost, check_network_host);

const LABEL: &str = "[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?";
/// The last label: starts with a letter, so an IP address never matches.
const TOP_LABEL: &str = "[a-z]([a-z0-9-]{0,61}[a-z0-9])?";

/// Domains that only exist on a local network: mDNS (`local`), RFC 6761 (`localhost`), RFC 8375
/// (`home.arpa`), ICANN's private-use `internal`, and common router defaults (`lan`, `home`).
const LOCAL_DOMAINS: [&str; 6] = ["local", "localhost", "home.arpa", "internal", "lan", "home"];

fn check_network_host(value: &str) -> Result<(), IdError> {
    const WHAT: &str = "network host";
    let host = value.strip_prefix("*.").unwrap_or(value);
    let label_ok = |label: &str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    if host.len() > 253 || !host.split('.').all(label_ok) {
        return Err(err(
            WHAT,
            value,
            "must be a lowercase hostname like `api.example.com` or `*.example.com` (labels of a-z, 0-9, `-`, up to 63 characters each, 253 in total)",
        ));
    }
    let top = host.rsplit('.').next().unwrap_or(host);
    if !host.contains('.') || !top.starts_with(|c: char| c.is_ascii_lowercase()) {
        return Err(err(
            WHAT,
            value,
            "must be an internet hostname with a domain, like `api.example.com`; for IP addresses and devices on your network, use `lan = true`",
        ));
    }
    if LOCAL_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
    {
        return Err(err(
            WHAT,
            value,
            "is a local-network name; use `lan = true` for devices on your network",
        ));
    }
    Ok(())
}

impl JsonSchema for NetworkHost {
    fn schema_name() -> Cow<'static, str> {
        "NetworkHost".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let local = LOCAL_DOMAINS.map(|d| d.replace('.', "\\.")).join("|");
        // Two branches so the 253-character limit applies to the hostname, with or without `*.`.
        json_schema!({
            "type": "string",
            "description": "An internet hostname, e.g. `api.example.com`, or `*.example.com` for every subdomain. Not an IP address or a local-network name (`.local`, `.home.arpa`, `.internal`, `.lan`, `.home`): those need `lan`.",
            "anyOf": [
                { "pattern": format!("^({LABEL}\\.)+{TOP_LABEL}$"), "maxLength": 253 },
                { "pattern": format!("^\\*\\.({LABEL}\\.)+{TOP_LABEL}$"), "maxLength": 255 },
            ],
            "not": { "pattern": format!("(^|\\.)({local})$") },
        })
    }
}

// --- Extension metadata (author, license, source) -------------------------------------------

/// Who wrote or maintains an extension: 1–100 characters on one line, no leading or trailing
/// whitespace, no control characters. Shown as given, not verified remotely.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Author(String);

string_newtype!(Author, check_author);

fn check_author(value: &str) -> Result<(), IdError> {
    check_text("author", value, 100, "must be at most 100 characters")?;
    if value.contains(['\u{2028}', '\u{2029}']) {
        return Err(err(
            "author",
            value,
            "must be a single line (no line or paragraph separators)",
        ));
    }
    Ok(())
}

impl JsonSchema for Author {
    fn schema_name() -> Cow<'static, str> {
        "Author".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Who wrote or maintains the extension. 1-100 characters on one line, no leading or trailing whitespace.",
            "pattern": text_pattern(LINE_SEPARATORS),
            "minLength": 1,
            "maxLength": 100,
        })
    }
}

/// Maximum length of an SPDX license expression in an extension manifest.
const LICENSE_MAX_LEN: usize = 128;

/// An extension's license as an [SPDX license expression](https://spdx.github.io/spdx-spec/v2.3/SPDX-license-expressions/),
/// e.g. `Apache-2.0`, `MIT OR Apache-2.0`, or `GPL-2.0-only WITH Classpath-exception-2.0`.
/// At most 128 characters. Shown as given, not verified remotely.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SpdxExpression(String);

string_newtype!(SpdxExpression, check_spdx_expression);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpdxTok<'a> {
    LParen,
    RParen,
    And,
    Or,
    With,
    Word(&'a str),
}

fn check_spdx_expression(value: &str) -> Result<(), IdError> {
    const WHAT: &str = "license";
    if value.is_empty() {
        return Err(err(WHAT, value, "must not be empty"));
    }
    if value.len() > LICENSE_MAX_LEN {
        return Err(err(WHAT, value, "must be at most 128 characters"));
    }
    if value.starts_with(' ') || value.ends_with(' ') {
        return Err(err(WHAT, value, "must not start or end with whitespace"));
    }
    let bytes = value.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' => i += 1,
            b'(' => {
                tokens.push(SpdxTok::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(SpdxTok::RParen);
                i += 1;
            }
            b if is_spdx_word_byte(b) => {
                let start = i;
                while i < bytes.len() && is_spdx_word_byte(bytes[i]) {
                    i += 1;
                }
                let word = &value[start..i];
                let tok = match word {
                    "AND" => SpdxTok::And,
                    "OR" => SpdxTok::Or,
                    "WITH" => SpdxTok::With,
                    _ => SpdxTok::Word(word),
                };
                if matches!(tok, SpdxTok::And | SpdxTok::Or | SpdxTok::With) {
                    let space_before = start > 0 && bytes[start - 1] == b' ';
                    let space_after = i < bytes.len() && bytes[i] == b' ';
                    if !space_before || !space_after {
                        return Err(err(
                            WHAT,
                            value,
                            "must be a valid SPDX expression (spaces are required around AND, OR, WITH)",
                        ));
                    }
                }
                tokens.push(tok);
            }
            _ => {
                return Err(err(
                    WHAT,
                    value,
                    "must be a valid SPDX expression (e.g. `Apache-2.0` or `MIT OR Apache-2.0`)",
                ));
            }
        }
    }
    let mut pos = 0;
    parse_spdx_or(&tokens, &mut pos, value)?;
    if pos != tokens.len() {
        return Err(err(
            WHAT,
            value,
            "must be a valid SPDX expression (e.g. `Apache-2.0` or `MIT OR Apache-2.0`)",
        ));
    }
    Ok(())
}

fn is_spdx_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'+' | b':')
}

fn is_spdx_idstring(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        && !matches!(s, "AND" | "OR" | "WITH")
}

fn is_spdx_license_ref(s: &str) -> bool {
    let rest = if let Some(after_doc) = s.strip_prefix("DocumentRef-") {
        let Some((doc_id, after_colon)) = after_doc.split_once(':') else {
            return false;
        };
        if !is_spdx_idstring(doc_id) {
            return false;
        }
        after_colon
    } else {
        s
    };
    rest.strip_prefix("LicenseRef-")
        .is_some_and(is_spdx_idstring)
}

fn is_spdx_simple(s: &str) -> bool {
    if is_spdx_license_ref(s) {
        return true;
    }
    let id = s.strip_suffix('+').unwrap_or(s);
    is_spdx_idstring(id) && !id.starts_with("LicenseRef-") && !id.starts_with("DocumentRef-")
}

fn parse_spdx_or(tokens: &[SpdxTok<'_>], pos: &mut usize, raw: &str) -> Result<(), IdError> {
    parse_spdx_and(tokens, pos, raw)?;
    while tokens.get(*pos) == Some(&SpdxTok::Or) {
        *pos += 1;
        parse_spdx_and(tokens, pos, raw)?;
    }
    Ok(())
}

fn parse_spdx_and(tokens: &[SpdxTok<'_>], pos: &mut usize, raw: &str) -> Result<(), IdError> {
    parse_spdx_atom(tokens, pos, raw)?;
    while tokens.get(*pos) == Some(&SpdxTok::And) {
        *pos += 1;
        parse_spdx_atom(tokens, pos, raw)?;
    }
    Ok(())
}

fn parse_spdx_atom(tokens: &[SpdxTok<'_>], pos: &mut usize, raw: &str) -> Result<(), IdError> {
    const WHAT: &str = "license";
    const MSG: &str = "must be a valid SPDX expression (e.g. `Apache-2.0` or `MIT OR Apache-2.0`)";
    match tokens.get(*pos).copied() {
        Some(SpdxTok::LParen) => {
            *pos += 1;
            parse_spdx_or(tokens, pos, raw)?;
            if tokens.get(*pos) != Some(&SpdxTok::RParen) {
                return Err(err(WHAT, raw, "unclosed `(` in SPDX expression"));
            }
            *pos += 1;
            Ok(())
        }
        Some(SpdxTok::Word(word)) if is_spdx_simple(word) => {
            *pos += 1;
            if tokens.get(*pos) == Some(&SpdxTok::With) {
                *pos += 1;
                match tokens.get(*pos).copied() {
                    Some(SpdxTok::Word(exc))
                        if is_spdx_idstring(exc)
                            && !exc.starts_with("LicenseRef-")
                            && !exc.starts_with("DocumentRef-") =>
                    {
                        *pos += 1;
                    }
                    _ => {
                        return Err(err(
                            WHAT,
                            raw,
                            "expected an SPDX license exception id after `WITH`",
                        ));
                    }
                }
            }
            Ok(())
        }
        _ => Err(err(WHAT, raw, MSG)),
    }
}

impl JsonSchema for SpdxExpression {
    fn schema_name() -> Cow<'static, str> {
        "SpdxExpression".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "An SPDX license expression, e.g. `Apache-2.0` or `MIT OR Apache-2.0`. At most 128 characters.",
            "pattern": "^[A-Za-z0-9(]([A-Za-z0-9.+:() -]*[A-Za-z0-9+)])?$",
            "minLength": 1,
            "maxLength": LICENSE_MAX_LEN,
        })
    }
}

/// Maximum length of an extension's repository URL.
const SOURCE_URL_MAX_LEN: usize = 500;

/// An extension's repository address (`http://` or `https://`). At most 500 characters.
/// Shown as given, not verified remotely.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SourceUrl(String);

string_newtype!(SourceUrl, check_source_url);

fn check_source_url(value: &str) -> Result<(), IdError> {
    const WHAT: &str = "source URL";
    if value.is_empty() {
        return Err(err(WHAT, value, "must not be empty"));
    }
    if value.len() > SOURCE_URL_MAX_LEN {
        return Err(err(WHAT, value, "must be at most 500 characters"));
    }
    let Some(after_scheme) = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
    else {
        return Err(err(WHAT, value, "must start with `http://` or `https://`"));
    };
    let split = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let (authority, rest) = after_scheme.split_at(split);
    if !is_valid_url_authority(authority) {
        return Err(err(
            WHAT,
            value,
            "must include a valid host after `http://` or `https://`",
        ));
    }
    if !rest.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(err(
            WHAT,
            value,
            "must not contain whitespace or control characters",
        ));
    }
    Ok(())
}

fn is_valid_url_authority(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some((ipv6, after)) = rest.split_once(']') else {
            return false;
        };
        if ipv6.is_empty() || !ipv6.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return false;
        }
        let port = match after {
            "" => None,
            p => match p.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
        };
        return port.is_none_or(is_valid_url_port);
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if !port.is_none_or(is_valid_url_port) {
        return false;
    }
    !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

fn is_valid_url_port(port: &str) -> bool {
    (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit())
}

impl JsonSchema for SourceUrl {
    fn schema_name() -> Cow<'static, str> {
        "SourceUrl".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Address of the extension's repository (`http://` or `https://`). At most 500 characters.",
            "pattern": "^https?://([A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?(\\.[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?)*|\\[[0-9A-Fa-f:]+\\])(:[0-9]{1,5})?([/?#][!-~]*)?$",
            "maxLength": SOURCE_URL_MAX_LEN,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole schema for `T`, with the `$defs` it refers to (an action's `ActionWay`).
    fn validator<T: JsonSchema>() -> jsonschema::Validator {
        let schema = SchemaGenerator::default().into_root_schema_for::<T>();
        jsonschema::validator_for(schema.as_value()).expect("valid schema")
    }

    /// Rust and the schema must agree on every case.
    fn agree<T>(cases: &[(&str, bool)])
    where
        T: JsonSchema + for<'a> TryFrom<&'a str>,
    {
        let validator = validator::<T>();
        for &(s, expected) in cases {
            assert_eq!(T::try_from(s).is_ok(), expected, "rust on {s:?}");
            assert_eq!(
                validator.is_valid(&serde_json::Value::from(s)),
                expected,
                "schema on {s:?}"
            );
        }
    }

    #[test]
    fn versions() {
        let nines = format!("{0}.{0}.{0}", "9".repeat(9));
        let ten_digits = format!("1{}.0.0", "0".repeat(9));
        let long = format!("1.0.0-{}", "a".repeat(58));
        let too_long = format!("1.0.0-{}", "a".repeat(59));
        agree::<Version>(&[
            ("0.1.0", true),
            ("1.4.0", true),
            ("0.3.0-beta.1", true),
            ("1.0.0-0", true),
            ("1.0.0-0a", true),
            ("1.0.0-x-y-z.--", true),
            (&nines, true),
            (&long, true),
            (&too_long, false),
            (&ten_digits, false),
            ("1.0", false),
            ("1.0.0.0", false),
            ("01.0.0", false),
            ("1.0.0-01", false),
            ("1.0.0-", false),
            ("1.0.0-beta..1", false),
            ("1.0.0+build", false),
            ("v1.0.0", false),
            ("1.0.0 ", false),
            ("", false),
        ]);
        let v = Version::try_from("0.3.0-beta.1").expect("valid");
        assert_eq!(v.release(), (0, 3, 0));
        assert_eq!(v.pre_release(), Some("beta.1"));
    }

    #[test]
    fn core_requirements() {
        agree::<CoreRequirement>(&[
            (">=0.1.0", true),
            (">=0.1.0, <0.2.0", true),
            (">=0.1.0, <0.1.1", true),
            (">=0.1", false),
            ("^0.1.0", false),
            (">=0.1.0,<0.2.0", false),
            (">=0.1.0, <=0.2.0", false),
            (">=0.1.0-beta", false),
            ("0.1.0", false),
        ]);
        // Ordering is checked on construction; the schema can't compare the bounds.
        for empty in [">=0.2.0, <0.2.0", ">=0.2.0, <0.1.9"] {
            let e = CoreRequirement::try_from(empty).expect_err("matches no version");
            assert!(e.to_string().contains("matches no version"), "{e}");
        }
        let req = CoreRequirement::try_from(">=0.2.0, <0.3.0").expect("valid");
        let v = |s: &str| Version::try_from(s).expect("valid");
        assert!(!req.matches(&v("0.1.9")));
        assert!(req.matches(&v("0.2.0")));
        assert!(req.matches(&v("0.2.0-dev")));
        assert!(req.matches(&v("0.2.99")));
        assert!(!req.matches(&v("0.3.0")));
    }

    #[test]
    fn paths_and_hosts() {
        agree::<PackagePath>(&[
            ("bin/esphome", true),
            ("config.schema.json", true),
            ("_build/a-b.c", true),
            ("/bin/esphome", false),
            ("bin/", false),
            ("bin//esphome", false),
            ("../esphome", false),
            ("bin/.hidden", false),
            ("bin\\esphome", false),
        ]);
        let manifest = PackagePath::try_from("irori-extension.toml").expect("a valid path");
        let binary = PackagePath::try_from("bin/irori-ext-x").expect("a valid path");
        let schema = PackagePath::try_from("config.schema.json").expect("a valid path");
        assert!(manifest.overwrites_packaged_file("irori-ext-x"));
        assert!(binary.overwrites_packaged_file("irori-ext-x"));
        assert!(!binary.overwrites_packaged_file("irori-ext-other"));
        assert!(!schema.overwrites_packaged_file("irori-ext-x"));
        agree::<SerialPath>(&[
            ("/dev/ttyUSB0", true),
            (
                "/dev/serial/by-id/usb-ITead_Sonoff_Zigbee_3.0_USB_Dongle_Plus-if00-port0",
                true,
            ),
            ("/dev", false),
            ("/dev/", false),
            ("/dev/../etc/passwd", false),
            ("ttyUSB0", false),
        ]);
        agree::<HostPath>(&[
            ("$CONFIG", true),
            ("$DATA/cache", true),
            ("/", true),
            ("/home/pi", true),
            ("$CONFIG/", false),
            ("/home/pi/", false),
            ("$HOME", false),
            ("home/pi", false),
            ("/home/../etc", false),
            ("", false),
        ]);
        let label63 = "a".repeat(63);
        let host253 = format!("{label63}.{label63}.{label63}.{}", "a".repeat(61));
        let host254 = format!("{host253}a");
        agree::<NetworkHost>(&[
            ("api.switch-bot.com", true),
            ("*.example.com", true),
            ("1password.com", true),
            ("local.example.com", true),
            ("example.local.com", true),
            ("192.168.1.20", false),
            ("8.8.8.8", false),
            ("example.123", false),
            ("localhost", false),
            ("nas", false),
            ("esp32-desk.local", false),
            ("*.local", false),
            ("printer.home.arpa", false),
            ("home.arpa", false),
            ("vault.internal", false),
            ("router.lan", false),
            ("nas.home", false),
            (&host253, true),
            (&format!("*.{host253}"), true),
            (&host254, false),
            (&format!("*.{host254}"), false),
            (&format!("{}.com", "a".repeat(64)), false),
            ("API.example.com", false),
            ("-api.example.com", false),
            ("api-.example.com", false),
            ("api..example.com", false),
            ("*.com", false),
            ("*.", false),
            ("*", false),
            ("a.*.example.com", false),
            ("example.com.", false),
            ("https://example.com", false),
        ]);
    }

    /// `ProtocolContribution::validate` is the actual authority on this — it's what every
    /// manifest is checked against — but a JSON Schema consumer never runs Rust code, so the
    /// exported schema should reject the same ids. Uniqueness across `actions` can't be
    /// expressed in JSON Schema; `validate`'s own doc comment on the field says why.
    #[test]
    fn protocol_action_ids_are_slugs_the_schema_and_the_parser_agree_on() {
        let validator = validator::<ProtocolAction>();
        let action = |id: &str, label: &str| serde_json::json!({"id": id, "label": label});
        assert!(validator.is_valid(&action("permit_join", "Permit joining")));
        for id in [
            "", "   ", "Permit", "foo/bar", "foo?x", "foo#x", "foo bar", "a__b", "_a",
        ] {
            assert!(!validator.is_valid(&action(id, "Permit joining")), "{id}");
        }
        assert!(
            !validator.is_valid(&action("permit_join", "")),
            "blank label"
        );
        assert!(
            !validator.is_valid(&action("permit_join", "   ")),
            "whitespace-only label"
        );

        let manifest = |id: &str| {
            serde_json::from_value::<ExtensionManifest>(serde_json::json!({
                "extension": {
                    "id": "zigbee",
                    "name": "Zigbee",
                    "version": "0.1.0",
                    "irori": ">=0.0.0"
                },
                "contributes": {
                    "protocol": [{
                        "iot_class": "local_push",
                        "entity_kinds": ["light"],
                        "actions": [{"id": id, "label": "Permit joining"}]
                    }]
                }
            }))
        };
        assert!(manifest("permit_join").is_ok());
        let rejected = manifest("foo/bar").expect_err("a slash is not one path segment");
        assert!(rejected.to_string().contains("action id"), "{rejected}");
    }

    /// An action that asks for a line of text (Matter's pairing code) and takes a while to
    /// answer. A blank field label or an answer time of nothing or forever is refused.
    #[test]
    fn an_action_can_ask_for_text_and_say_how_long_it_takes() {
        let manifest = |action: serde_json::Value| {
            serde_json::from_value::<ExtensionManifest>(serde_json::json!({
                "extension": {
                    "id": "matter",
                    "name": "Matter",
                    "version": "0.1.0",
                    "irori": ">=0.0.0"
                },
                "contributes": {
                    "protocol": [{
                        "iot_class": "local_push",
                        "entity_kinds": ["switch"],
                        "actions": [action]
                    }]
                }
            }))
        };
        let shared = serde_json::json!({
            "id": "shared", "label": "It is set up in another app",
            "fields": [{"id": "code", "label": "Pairing code", "placeholder": "3497-011-2332"}]
        });
        let new = serde_json::json!({
            "id": "new", "label": "It is new", "hint": "Fresh out of its box",
            "settings": ["bluetooth", "wifi_ssid"],
            "fields": [{"id": "code", "label": "Pairing code", "hint": "On the device"}]
        });
        let parsed = manifest(serde_json::json!({
            "id": "add_device", "label": "Add", "ways": [shared, new], "answer_within_seconds": 120
        }))
        .expect("a valid action with two ways");
        let action = &parsed.contributes.protocol[0].actions[0];
        assert_eq!(action.ways.len(), 2);
        assert_eq!(action.ways[1].settings, ["bluetooth", "wifi_ssid"]);
        assert_eq!(action.ways[0].fields[0].id, "code");
        assert_eq!(action.answer_within_seconds, Some(120));

        // What `validate` refuses: each named in the error.
        let way = |way: serde_json::Value| {
            manifest(serde_json::json!({"id": "add_device", "label": "Add", "ways": [way]}))
                .expect_err("refused")
                .to_string()
        };
        let blank = way(serde_json::json!({"id": "new", "label": "  "}));
        assert!(
            blank.contains("way `new` needs a non-empty label"),
            "{blank}"
        );
        let bad_id = way(serde_json::json!({"id": "New Device", "label": "New"}));
        assert!(bad_id.contains("way id"), "{bad_id}");
        let twice = way(serde_json::json!({
            "id": "new", "label": "New",
            "fields": [{"id": "code", "label": "Code"}, {"id": "code", "label": "Again"}]
        }));
        assert!(
            twice.contains("field ids lists `code` more than once"),
            "{twice}"
        );
        let setting_twice = way(serde_json::json!({
            "id": "new", "label": "New", "settings": ["bluetooth", "bluetooth"]
        }));
        assert!(
            setting_twice.contains("settings lists `bluetooth`"),
            "{setting_twice}"
        );
        let blank_field = way(serde_json::json!({
            "id": "new", "label": "New", "fields": [{"id": "code", "label": ""}]
        }));
        assert!(
            blank_field.contains("field `code` needs a non-empty label"),
            "{blank_field}"
        );
        let same_way = manifest(serde_json::json!({
            "id": "add_device", "label": "Add",
            "ways": [{"id": "new", "label": "New"}, {"id": "new", "label": "Also new"}]
        }))
        .expect_err("two ways with one id");
        assert!(
            same_way.to_string().contains("way ids lists `new`"),
            "{same_way}"
        );
        let many = manifest(serde_json::json!({
            "id": "add_device", "label": "Add",
            "ways": (0..=MAX_ACTION_WAYS)
                .map(|n| serde_json::json!({"id": format!("w{n}"), "label": "A way"}))
                .collect::<Vec<_>>()
        }))
        .expect_err("too many ways");
        assert!(many.to_string().contains("at most 4 ways"), "{many}");
        for seconds in [0, MAX_ACTION_ANSWER_SECONDS + 1] {
            let too = manifest(serde_json::json!({
                "id": "add_device", "label": "Add", "answer_within_seconds": seconds
            }))
            .expect_err("out of range");
            assert!(too.to_string().contains("answer_within_seconds"), "{too}");
        }
        let searching = manifest(serde_json::json!({
            "id": "search", "label": "Search again", "on_open": true
        }))
        .expect("a plain button can run on open");
        assert!(searching.contributes.protocol[0].actions[0].on_open);
        let asks_first = manifest(serde_json::json!({
            "id": "add_device", "label": "Add", "ways": [new], "on_open": true
        }))
        .expect_err("a form can't run on open");
        assert!(asks_first.to_string().contains("on_open"), "{asks_first}");

        let validator = validator::<ProtocolAction>();
        assert!(validator.is_valid(&serde_json::json!({
            "id": "add_device", "label": "Add", "ways": [new], "answer_within_seconds": 300
        })));
        assert!(!validator.is_valid(&serde_json::json!({
            "id": "add_device", "label": "Add", "answer_within_seconds": 301
        })));
        assert!(!validator.is_valid(&serde_json::json!({
            "id": "add_device", "label": "Add", "ways": [{"id": "new", "label": ""}]
        })));
        assert!(
            !validator.is_valid(&serde_json::json!({
                "id": "add_device", "label": "Add", "input": {"label": "Code"}
            })),
            "the one-field `input` is gone"
        );
    }

    #[test]
    fn full_access() {
        let mut p = Permissions {
            host_fs: vec![HostPath::try_from("$CONFIG/rules").expect("valid")],
            ..Permissions::default()
        };
        assert!(!p.full_access());
        p.host_fs.push(HostPath::try_from("/home").expect("valid"));
        assert!(p.full_access());
        assert!(
            Permissions {
                host_shell: true,
                ..Permissions::default()
            }
            .full_access()
        );
    }

    #[test]
    fn authors() {
        let max = "a".repeat(100);
        let too_long = "a".repeat(101);
        agree::<Author>(&[
            ("Irori", true),
            ("Ada Lovelace <ada@example.com>", true),
            ("Jörg · Home", true),
            (&max, true),
            (&too_long, false),
            ("", false),
            (" Irori", false),
            ("Irori ", false),
            ("Line 1\nLine 2", false),
            ("Line 1\u{2028}Line 2", false),
            ("Line 1\u{2029}Line 2", false),
        ]);
    }

    #[test]
    fn spdx_expressions() {
        let max = "a".repeat(LICENSE_MAX_LEN);
        let too_long = "a".repeat(LICENSE_MAX_LEN + 1);
        // Cases where Rust and the JSON Schema agree.
        agree::<SpdxExpression>(&[
            ("Apache-2.0", true),
            ("MIT", true),
            ("MIT OR Apache-2.0", true),
            ("GPL-3.0-or-later", true),
            ("GPL-2.0+ WITH Classpath-exception-2.0", true),
            ("(MIT OR Apache-2.0) AND BSD-3-Clause", true),
            ("LicenseRef-Proprietary", true),
            ("DocumentRef-spdx-tool-1.2:LicenseRef-MIT-Style-2", true),
            (&max, true),
            (&too_long, false),
            ("", false),
            (" Apache-2.0", false),
            ("Apache-2.0 ", false),
            ("MIT/Apache-2.0", false),
            ("MIT, Apache-2.0", false),
            ("Apache_2.0", false),
            ("MIT\nOR Apache-2.0", false),
        ]);
        // Grammar rules that only Rust's SPDX parser enforces.
        for bad in [
            "Apache 2.0",
            "MIT or Apache-2.0",
            "MIT AND",
            "OR MIT",
            "(MIT OR Apache-2.0",
            "MIT OR Apache-2.0)",
            "()",
            "MIT WITH",
            "MIT WITH (Classpath-exception-2.0)",
            "(MIT OR Apache-2.0) WITH LLVM-exception",
            "MIT++",
            "LicenseRef-Foo+",
            "DocumentRef-only",
            "DocumentRef-:LicenseRef-x",
            "LicenseRef-",
            "(MIT)AND(Apache-2.0)",
            "AND",
            "OR",
            "WITH",
        ] {
            assert!(
                SpdxExpression::try_from(bad).is_err(),
                "rust accepted bad SPDX {bad:?}"
            );
        }
    }

    #[test]
    fn source_urls() {
        let base = "https://example.com/";
        let max = format!("{base}{}", "a".repeat(SOURCE_URL_MAX_LEN - base.len()));
        let too_long = format!("{max}a");
        agree::<SourceUrl>(&[
            ("https://github.com/nicosandller/irori_os", true),
            (
                "https://github.com/nicosandller/irori_os/tree/main/extensions/demo",
                true,
            ),
            ("http://localhost:8080/repo", true),
            ("http://127.0.0.1:8080/ext", true),
            ("http://[::1]:8080/ext", true),
            ("https://example.com", true),
            ("https://example.com/", true),
            ("https://example.com/repo?ref=main#readme", true),
            (&max, true),
            (&too_long, false),
            ("", false),
            ("github.com/nicosandller/irori_os", false),
            ("ftp://example.com/repo", false),
            ("javascript:alert(1)", false),
            ("file:///etc/passwd", false),
            ("HTTPS://example.com/repo", false),
            ("https://", false),
            ("https:///path", false),
            ("https://example.com/with space", false),
            ("https://user:pass@example.com/repo", false),
            ("https://-bad.example.com", false),
            ("https://example..com", false),
            ("https://example.com:123456", false),
        ]);
    }
}
