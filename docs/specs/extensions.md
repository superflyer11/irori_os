# Spec: extension manifest

Status: **accepted for Phase 0** (M0.6, part A). Changes go through a PR that updates this file,
the types in `crates/irori-types`, the generated `schemas/`, and the examples in
`fixtures/types/` together; CI fails if the last three disagree.

The runtime contract for protocol extensions is in [protocols.md](protocols.md) (part B).

---

## 1. Purpose

Everything beyond the core is an **extension** (ROADMAP D21): the ESPHome extension, a future
SwitchBot connector, a dashboard, a terminal app. An extension is one package with a manifest
that says:

- **who it is:** id, name, version, and which versions of Irori it works with;
- **what it contributes:** a protocol, an automation engine, an app page; dashboards and cards
  later (D22);
- **what it may access:** the local network, internet hosts, serial ports, files, a shell (D23).

Official first-party extensions live in this repo under `extensions/` and are **not** linked
into the `irori` binary. Each is a folder with a program in it. Tests may still start the same
crate in-process through the `Protocol` trait. From the UI they look the same.

## 2. The model at a glance

```mermaid
flowchart LR
    manifest["irori-extension.toml"] --> info["[extension]<br/>id · name · version · irori"]
    manifest --> contributes["[contributes]"]
    manifest --> permissions["[permissions]<br/>lan · bluetooth · network · serial · host_fs · host_shell · api"]
    contributes --> protocol["protocol"]
    contributes --> automation["automation"]
    contributes --> app["app"]
    contributes -.-> dashboard["dashboard · card<br/>(reserved)"]
```

## 3. The package

```
esphome/
  irori-extension.toml     the manifest (required)
  config.schema.json       JSON Schema for its settings (optional, external extensions)
  bin/esphome              the program (external extensions)
```

The manifest is TOML because people write it by hand. Irori reads it into the JSON data model
and checks it with the same types and JSON Schema (`schemas/extension-manifest.schema.json`)
as everything else, so editors and LLM tooling can validate it too.

Install (the Extensions page, or `POST /api/extensions/<id>/install`) copies a package into
`$DATA/extensions/<id>/` and starts it. Official packages come from, in order: packages shipped
beside the binary (`IRORI_OFFICIAL_PACKAGES` or `/usr/share/irori/extensions`), a git checkout of
this repo (`cargo build`, only when this isn't the binary the release workflow built, and cargo
is on its PATH), or a GitHub release of this repo — a distributed release always takes this last
path, the same as a machine with no checkout at all. Uninstall stops the process, removes its
devices, and deletes the package. Update (the same request with `"update": true`, offered on
the page when the catalog's version isn't the installed one) stops the process, replaces the
package and starts it again: its devices, settings and `extension-data` are untouched, and what
the old package had that the new one doesn't (what it downloaded for itself) is carried over.
Updating Irori doesn't update installed extensions. A third-party tarball URL uses the same machinery
(`POST /api/extensions/install`); how those URLs are discovered is later.

An official extension's version is its own, not Irori's: the one in its manifest, which the
catalog (`extensions/official.toml`) repeats so the page knows it before anything is installed. A
test fails when the two differ. Raise it in both files when the extension's package changes, or
an installed copy is never offered the change. The package itself still comes from the Irori
release that built it (`<bin>-<target>.tar.gz` under that release's tag), so each release ships
every official extension at the version its catalog names.

One extension is installed, updated or uninstalled by one request at a time, and the work
finishes even if the page that asked is closed. While it's underway the catalog
(`GET /api/catalog`) gives that extension `"busy": "installing"`, `"updating"` or
`"uninstalling"`, so every page shows it. A second Install, Update or Uninstall is refused with
409, "`<id>` is already installing", and `"underway": "installing"` beside the error, which is
how a page tells that refusal from any other and follows the work instead of showing an error.
A third-party URL is claimed only once its package is downloaded and its id is known, so it isn't
shown as busy while downloading. A download that stalls (under 1 kB/s for a minute) fails rather
than holding the claim; a build from a checkout has no time limit. A package is fetched into
`$DATA/extensions/download-<n>/`, made when the fetch starts so two never share one. If Irori
stops in the middle, the next start deletes that folder. An update that had moved the old package
aside (`download-<n>.old`) without putting the new one in its place puts the old one back; one
that had, but hadn't finished carrying over what the old package fetched for itself, finishes
that before deleting the old one. An old package that can't be read is left where it is, with a
warning: it may be the only copy. Uninstalling an extension also deletes any old package of its that
an update kept, so a restart can't put it back.

How packages are signed is still Phase 3 (ROADMAP §8.1).

## 4. Example

```toml
[extension]
id = "switchbot"
name = "SwitchBot"
version = "0.3.0"
irori = ">=0.1.0, <0.2.0"
description = "SwitchBot plugs, meters, and curtains, through the SwitchBot cloud API."
config_schema = "config.schema.json"

[[contributes.protocol]]
iot_class = "cloud_polling"
entity_kinds = ["switch", "sensor"]
run = { command = "bin/switchbot" }

[permissions]
network = ["api.switch-bot.com"]
```

More, valid and invalid, in `fixtures/types/extension-manifest/`.

## 5. `[extension]`

| Field | Type | Required | Notes |
|---|---|---|---|
| `id` | slug (`^[a-z0-9]+(_[a-z0-9]+)*$`, 1–64 chars) | yes | Also the id of the protocol it contributes (D25), so it appears in `Device.protocol` |
| `name` | `Name` | yes | Shown in the UI |
| `version` | version, see below | yes | |
| `irori` | requirement, see below | yes | Which versions of Irori it works with |
| `description` | 1–500 chars, one line | no | |
| `author` | 1–100 chars, one line | no | Who wrote or maintains the extension, shown as given (not verified remotely). Shown on the Extensions page and before installing by address; left out, the UI shows "not given" |
| `license` | SPDX expression (1–128 chars) | no | An [SPDX license expression](https://spdx.github.io/spdx-spec/v2.3/SPDX-license-expressions/), e.g. `Apache-2.0` or `MIT OR Apache-2.0`, shown as given (not verified remotely). Left out, the UI shows "not given" |
| `source` | `http://` or `https://` URL (1–500 chars) | no | Address of the extension's repository, shown as given (not verified remotely). Left out, the UI shows "not given" |
| `config_schema` | package path | no | JSON Schema (draft 2020-12) for its settings. External extensions only: a built-in extension's schema is generated from its Rust config type. The settings form also reads a few keywords of its own: `writeOnly` (a secret: kept in `secrets.toml`, never sent back; the page is told only that one is saved), `format: "serial-port"` (offer the ports plugged in), `format: "hex"` (checked as hex before saving, spaces taken out), `x-irori-warn: {"starts_with": "<text>", "except_starts_with": ["<text>", …], "text": "<warning>"}` (a warning beside a text field while its value starts with that text, ignoring case, unless it starts with one of the optional exceptions, such as an `http://` address on this machine), `x-irori-secret-for: "<setting>"` on a secret (the secret belongs to that ordinary setting, such as a token to an address: saving a different value for the setting removes the stored secret unless the same save gives a new one, and the form says it needs entering again; a first value for the setting, the same value, and any other setting leave it alone), and `x-irori-group: "<name>"` (drawn with the other fields naming the same section, folded on the settings page; a form that asks for those fields, such as adding a device, opens it while nothing in it is saved) |
| `icon` | package path | no | A square SVG shown beside the extension and its devices. Always displayed as an image (`<img>`, served with a no-script content policy), never inlined into a page. A built-in extension embeds the same file (`Protocol::ICON`), and the two must agree. Irori's binary also carries each official extension's icon, so the Extensions page shows it before Install; a running extension's own icon is served first |
| `entity_format` | integer ≥ 1 | no | The entity format it reads through the API (registry, states, history, events, its page's bridge). Default 1, the first. Irori sends it entities and states in that format, leaving out kinds and fields added since: see below |
| `inbound` | bool | no | The program connects to Irori instead of Irori starting it (`docs/specs/api.md` §6). No `run` command. Only a protocol or an automation engine. Default false |

**Versions** are [Semantic Versioning](https://semver.org) `MAJOR.MINOR.PATCH` with an optional
pre-release: `1.4.0`, `0.3.0-beta.1`. No build metadata (`+abc`), so two equal versions are
always spelled the same. Each number has at most 9 digits; at most 64 characters in total.

**The `irori` requirement** is `>=A.B.C`, or `>=A.B.C, <X.Y.Z` with the upper bound above the
lower. That's all: one way to write each range, and nothing to misread. Before 1.0, minor
versions may break extensions, so extensions should cap the next minor (`>=0.1.0, <0.2.0`). A
pre-release of Irori counts as its release: `0.2.0-dev` satisfies `>=0.2.0`. A build that isn't a release is
always a development build of the next one (`crates/irori-types/next-release`, e.g. `0.7.0-dev`),
so extensions built beside it can require the version they'll ship with.

An extension whose requirement doesn't match the running Irori isn't started; it shows as
`failed` with the reason, e.g. `requires Irori >=0.2.0, this is 0.1.0`.

**Entity formats.** Extensions parse what they're sent strictly, as Irori does, so one built
before a kind or a field existed can't read it: an unknown kind in an entity id, or an unknown
field, fails the whole message, and an engine whose registry fails stops. So each extension says
which format it reads, and Irori converts down (`irori_types::format`):

| Format | Adds |
|---|---|
| 1 | `light`, `switch`, `sensor`, `binary_sensor` |
| 2 | `entity_category` on entities, `options` on text sensors, Home Assistant's full sensor and binary sensor class lists (a first-format reader gets the classes it had: `presence` as `occupancy`, a class it never had left out) |
| 3 | `number` |
| 4 | `select` |
| 5 | `text` |
| 6 | `button` |
| 7 | `event` |
| 8 | `cover` |
| 9 | `lock` |
| 10 | `fan` |
| 11 | `valve` |
| 12 | `siren` |
| 13 | `climate` |
| 14 | `water_heater` |
| 15 | `humidifier` |
| 16 | `media_player` |
| 17 | `update` |
| 18 | `alarm_control_panel` |
| 19 | `date`, `time`, `datetime` |
| 20 | `vacuum` |
| 21 | `lawn_mower` |
| 22 | `scene` |
| 23 | `device_tracker` |
| 24 | `timer` |
| 25 | `schedule` |
| 26 | `camera` |
| 27 | Cameras' `live`, `qualities`, `pan_tilt`, `zoom` and `presets`, and their state's `presets` (an older reader gets cameras without them) |
| 28 | `image`, `notify`, `remote`, `weather`, `calendar`, `todo` |
| 29 | Water heaters' modes of their own, beside Home Assistant's (`manual_heating`); an older reader isn't sent a water heater that has one, nor a state in one |
| 30 | `description` and `table` on entities (an older reader gets entities without them) |

A reader of an older format isn't sent entities of newer kinds at all (nor their states, history
or changes), and is sent the others without the newer fields or values. Every change to what an
entity or state looks like on the wire adds a format: a new kind or field, and also a new value
in a list that already exists (a class, a mode), since a strict reader fails on that too. An extension raises its `entity_format` once it has
learned what the new one adds.

**Package paths** (`config_schema`, `run.command`) are relative to the package root: `/`-separated
names of letters, digits, `.`, `_`, `-`, where no name starts with `.`. So a path can't point
outside the package, and there are no hidden files.

## 6. `[contributes]`

One list per contribution kind, written as TOML arrays of tables (`[[contributes.protocol]]`).

| Kind | Status | What it is |
|---|---|---|
| `protocol` | **Phase 1**, specified below and in [protocols.md](protocols.md) | Brings in devices and entities — MQTT, ESPHome, Zigbee, Matter, or a vendor API |
| `dashboard` | Reserved for Phase 2c (ROADMAP §6.4) | A pre-built view that binds to matching devices |
| `card` | Reserved for Phase 2c | A visualization used inside dashboards |
| `app` | **Specified** in [automations.md](automations.md) §B1, §B3 | A page of its own in the sidebar, served from the package |
| `automation` | **Specified** in [automations.md](automations.md) §B1, §B2 | An automation engine. The core does not ship one; engines are installed as extensions |

### 6.1 Protocol

| Field | Type | Required | Notes |
|---|---|---|---|
| `iot_class` | `local_push` \| `local_polling` \| `cloud_push` \| `cloud_polling` | yes | Shown as a badge; `cloud_*` means it needs the internet (D24) |
| `entity_kinds` | list of entity kinds, at least one, no repeats | yes | The kinds it creates. It must handle the standard services of each ([protocols.md](protocols.md) §6) |
| `run` | `{ command = <package path>, args = [<string>…] }` | external only | How the core starts it. Built-in extensions leave it out |
| `unpairs` | bool | no | Removing one of its devices takes it off the protocol's network too ([protocols.md](protocols.md) §5.1) |
| `missing_hint` | string (1–300) | no | What to check when a device isn't found. Shown on its "+ Add device" screen with a button that opens its settings |
| `answers` | list of extension ids, no repeats | no | The extensions that may ask it questions about what it bridges, e.g. `["automations"]` ([protocols.md](protocols.md) §5.5). Nobody else may. Needs `irori = ">=1.9.0"`: an older core refuses the field |
| `tidies_up` | bool | no | Removing it first asks it to undo what it changed outside Irori; an error keeps it installed unless the owner uninstalls it anyway ([protocols.md](protocols.md) §5.6). Needs `irori = ">=1.9.0"`: an older core refuses the field |
| `history` | bool | no | It can lend the history the system it bridges kept before Irori did, and is asked for it ([protocols.md](protocols.md) §5.7) |
| `actions` | list of `{ id, label, seconds?, place?, ways?, answer_within_seconds?, on_open? }` | no | Buttons on its "+ Add device" screen, or on the network map with `place = "network"`. `ways = [{ id, label, hint?, fields?, settings? }]` makes it a form: a choice of way, the settings that way changes, and lines of text (`fields = [{ id, label, hint?, placeholder? }]`); `answer_within_seconds` (1–300) is how long the core waits for the answer ([protocols.md](protocols.md) §5.1); `on_open = true` runs a plain action once each time its "+ Add device" screen opens, with no button (a search) |

**At most one protocol per extension** in this version (D25). The protocol's id is the
extension id.

**At most one process per extension**: it contributes a `protocol` or an `automation`, not both.
An `app` can accompany either, or come alone ([automations.md](automations.md) §B1).

### 6.2 Kinds this version doesn't implement

An extension may contribute kinds a given Irori doesn't implement: the reserved ones above, or
kinds added in a later Irori. This version **reads them, ignores them, and shows a warning**
(`contributes.dashboard isn't supported by this version of Irori yet; ignoring it`); they're
never an error. So an extension can ship a dashboard for newer Irori and still provide its
protocol on older ones.

They must still be lists of tables. Their fields aren't checked until the version that
implements them.

**Everything else unknown is an error.** An unknown field in `[extension]`, `[permissions]`, or
a protocol entry, or an unknown top-level table, is almost always a typo, so it fails loudly.
A manifest that needs a newer Irori for such a field says so in `irori`.

## 7. `[permissions]`

Everything defaults to no access. The owner sees the list when adding the extension, and any
increase on update needs approval again (D23).

| Field | Type | Grants |
|---|---|---|
| `lan` | bool | Devices on the local network: private and link-local addresses, and mDNS (`.local` names, service discovery) |
| `bluetooth` | bool | Bluetooth devices near the machine, through its adapter: scanning for their adverts, and connecting to them. On Linux that's BlueZ over D-Bus (`bluetoothd` running; in Docker, `/run/dbus` mounted) |
| `network` | list of hosts, no repeats | These internet hosts. A lowercase hostname with a domain (`api.switch-bot.com`), or `*.example.com` for every subdomain. Not IP addresses or local-network names (`.local`, `.home.arpa`, `.internal`, `.lan`, `.home`), which need `lan`, so local access can't hide behind this permission |
| `serial` | list of `/dev/…` paths, no repeats | These serial or USB devices, e.g. `/dev/ttyUSB0` |
| `host_fs` | list of paths, no repeats | These files and folders. `$CONFIG` and `$DATA` (optionally `/sub/path`) are Irori's own folders; any absolute path (`/`, `/home/pi`) is outside them |
| `host_shell` | bool | Running commands on the machine |
| `api` | list of scopes, no repeats | Irori API access beyond its own devices: `registry:read`, `states:read`, `events:read`, `services:call`, `history:read` ([automations.md](automations.md) §B2) |

**No permission is needed** for what every protocol extension does: creating and updating its own
devices and entities, reporting their state, and handling service calls for them.

**People.** `[[contributes.app]] users = true` is a permission of a different kind: it lets
regular users open the page, and trusts the extension to limit what they can do there
([access.md](access.md) §4.1). Until permissions are approved one by one (ROADMAP C26) it is
honoured for packages put there by an official install only (not for any package that calls
itself by an official id), so there is nothing for an owner to approve yet; when approval lands,
the prompt says it in plain words with the rest.

**Full access.** `host_shell = true`, or any `host_fs` path outside `$CONFIG` and `$DATA`, means
the extension can do anything on the machine. The UI and CLI must say that in those words, and
only the owner can approve it. A terminal app is honest about what it is instead of hiding it.

**Enforcement.** API scopes are enforced on every engine request over the wire
([automations.md](automations.md) §B2) and by the shell's bridge for app pages (§B4). `lan`, `bluetooth`,
`network`, `serial`, and host access are recorded, shown, and approved, but only enforced where the OS
makes it practical (ROADMAP M1.5). The UI must not suggest otherwise. When `network` is enforced,
it has to check the addresses a name resolves to as well: a public-looking name can point at a
local address.

## 8. Lifecycle

What the UI and CLI show for each extension and each of its contributions:

```mermaid
stateDiagram-v2
    [*] --> disabled: added, not enabled
    disabled --> needs_setup: enabled, a required setting is unset
    disabled --> starting: enabled
    needs_setup --> starting: the setting is given
    needs_setup --> disabled: disabled
    starting --> running
    starting --> failed: incompatible, bad config, crashed
    running --> degraded: reports a problem
    degraded --> running: recovers
    running --> failed: crashed
    degraded --> failed: crashed
    failed --> starting: automatic retry (backoff)
    running --> disabled: disabled
    degraded --> disabled: disabled
    failed --> disabled: disabled
```

| State | Meaning | Reason shown |
|---|---|---|
| `disabled` | Turned off in `irori.toml` (`[extensions] disabled`) | — |
| `needs_setup` | Never started: a setting its own `config_schema` marks required is unset. Not a failure, and not retried — only a person can fix it, so the core waits for the setting instead of restarting into the same crash | Which settings are missing |
| `starting` | Being set up | — |
| `running` | Working | — |
| `degraded` | Working, with a problem it reported, e.g. one of four devices unreachable | The extension's own message |
| `failed` | Not working | Why, e.g. `requires Irori >=0.2.0`, an invalid setting, or the crash; plus when the next retry is |

An extension's state is the worst of its contributions'. Supervision and retries are in
[protocols.md](protocols.md) §3.

### 8.1 A reason is something a person can act on

**A state a person can see must come with a reason they can do something about.** `exited exit
status: 1` is not one: it says what the operating system observed and nothing about what went
wrong. Neither is a reason that only exists in a terminal log the owner of a Pi in a cupboard
will never read.

So, for every extension run as its own process:

- Its **stderr is piped, never inherited**, and the host reads it continuously — an unread pipe
  fills and the extension blocks on its own next line of output — keeping the most recent lines
  and echoing each to Irori's log. Both views show the same lines: this extension's own at
  `GET /api/extensions/<id>/log` (below), and in Irori's own log on the Settings page, tagged
  with the extension the line came from.
- A **failure's reason is the host's own description plus the extension's last words**:
  `exited exit status: 1 — couldn't open /dev/ttyUSB0: No such file or directory`. The extension
  itself nearly always printed the real reason a moment before dying.
- The rest of what it said is at **`GET /api/extensions/<id>/log`**, and behind a link on its
  card, so one line on the card never has to be the whole story.
- A state that only a person can clear says so as itself rather than as a crash — that is what
  `needs_setup` is, rather than letting the extension fail its own deserialization and reporting
  the exit status.

A built-in extension has no process and so no output of its own; its failures arrive as a
`ProtocolError` whose message is the reason directly.

## 9. Validation

Same layers as [entities.md](entities.md) §7:

1. **JSON Schema** (`schemas/extension-manifest.schema.json`): shapes, patterns, enums, unknown
   fields, at most one protocol, no repeated list items.
2. **Rust types** (`irori-types`): everything above, plus what JSON Schema can't express: the
   `irori` upper bound must be above the lower, and `license` must parse as a well-formed SPDX
   expression (`*.schema-allows.toml` in the fixtures). `description` and `author` are one line:
   no control characters and no Unicode line or paragraph separators.
3. **When loading** (the core's extension host): the `irori` requirement matches this version;
   built-in extensions have no `run`, external ones do; `config_schema` exists and is a valid
   schema; the id isn't taken by another extension.

Warnings for ignored contribution kinds come from layer 2 (`ExtensionManifest::warnings`).

## 10. Not in this spec (on purpose)

| Topic | Where it's decided |
|---|---|
| Protocol lifecycle, services, and messages | [protocols.md](protocols.md) |
| Turning extensions off, and where their settings live | [config.md](config.md) §3.4–3.5. Approved permissions: planned for `extensions/<id>.toml` |
| Signing, registry index, `install`/`update` | Phase 3 (ROADMAP §8.1) |
| Dashboard and card fields | The phases that build them (§6) |
| Automation and app fields, engine wire operations | [automations.md](automations.md) |
| Namespaced ids (`author.switchbot`) | ROADMAP open question 12, before the registry opens |
| Homepage | Later, if extensions need a link separate from `source` |

## 11. Changes from the roadmap draft

ROADMAP M0.6 sketched the manifest. This spec changes it:

- **`services` is gone from the protocol entry.** Declaring `entity_kinds` already says which
  standard services it handles ([protocols.md](protocols.md) §6). Custom services are an
  open question there.
- **`lan` is its own permission**, separate from `network`. Local devices (ESPHome, Hue bridges)
  have addresses the author can't know in advance, and "on your network" versus "on the internet"
  is the distinction the owner cares about.
- **`irori` is written in full**, `>=0.1.0` rather than `>=0.4`, and only as `>=` with an
  optional `<`.

## 12. Open questions

1. **Reserved ids.** Should ids like `irori`, `core`, or `system` be reserved, so an extension
   can't look like part of Irori in logs and contexts? Likely yes; decide in M1.1.
2. **Permission granularity for `lan`.** Is "the whole local network" enough, or should an
   extension be able to ask for a subnet or specific addresses? Revisit when enforcement exists.
