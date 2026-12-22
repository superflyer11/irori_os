# Spec: protocol contract

Status: **accepted for Phase 0** (M0.6, part B). Changes go through a PR that updates this file,
the types in `crates/irori-types`, the generated `schemas/`, and the examples in
`fixtures/types/` together; CI fails if the last three disagree.

How a protocol is packaged and declared is in [extensions.md](extensions.md) (part A). The
vocabulary it speaks (devices, entities, state, context) is in [entities.md](entities.md).

---

## 1. Purpose

A protocol brings devices into Irori: ESPHome boards, MQTT devices, a cloud API. This spec
is the **one contract** every protocol follows, built-in (Rust, in the binary) or external
(any language, its own process) (ROADMAP D15, D16). It has to be:

- **Enough.** ESPHome, MQTT, and cloud APIs must fit without special cases in the core. If one
  doesn't fit, the contract changes, never the core.
- **Safe for the core.** A crashing, slow, or misbehaving protocol can't take down the core or
  other protocols, or corrupt the registry.
- **Small.** A protocol author learns a handful of operations, not the core's internals.

## 2. At a glance

```mermaid
sequenceDiagram
    participant C as Core
    participant I as Protocol (e.g. ESPHome)
    C->>I: start, with its validated settings
    I->>C: describe device "Desk lamp"
    I->>C: describe entity "Lamp" (light, dimmable)
    I->>C: report state: on, brightness 128
    Note over C: assigns light.desk_lamp,<br/>adds timestamps and context
    C->>I: service call light.turn_off
    I-->>C: result: ok
    I->>C: report state: off (caused by that call)
    I->>C: set availability: unavailable (device lost Wi-Fi)
```

The protocol only ever speaks in **its own ids** (`unique_id`). The core owns everything else:
the user-facing ids, timestamps, contexts, history, and checking that what it's told makes sense.

## 3. Lifecycle and supervision

1. **Start.** The core takes the protocol's settings — its table in `secrets.toml`
   ([config.md](config.md) §3.4) — checks them against its config type, and starts it with them.
   Invalid settings mean `failed` with the error and no retry, until the settings change.
   **The error must not quote a value**: settings are where secrets live, and the reason is
   logged and shown.
2. **Running.** The protocol connects to its devices, describes them, reports state, and
   handles service calls until it's told to stop.
3. **Stop.** When disabled or when Irori shuts down, the protocol is told to stop and has
   **5 seconds** to return. After that its task is cancelled, or its process killed.
4. **Crash.** A panic, an error returned from `run`, or an exiting process marks it `failed`.
   All its entities become `unavailable` and keep their last value. The core starts it again
   after 1 s, then 2 s, 4 s, … up to 5 minutes between attempts; the delay resets after
   10 minutes of running. A process that answers pings and says nothing at all, pongs
   included, for **90 seconds** counts as crashed too: it's killed, its entities become
   `unavailable`, and it's restarted the same way. It's pinged once it has said nothing for
   between 30 and 60 seconds. Messages to a process are written by a task of their own, so one
   that stops reading holds up only them, up to 64 waiting. Past that, a message waits for room
   until the 90 seconds are up, and gets at least 30 seconds, so one that has stopped reading
   too is ended within **120 seconds** of its last word. Turning it off or changing its settings
   never waits to say `stop`: it gets its grace period either way.
5. **Restart.** A restarted protocol describes its devices and entities again. The registry
   keeps them in between, matched by `unique_id`, so ids, areas, and names the user set survive.
   Nothing is removed unless the protocol removes it (§5).
6. **New settings.** When a protocol's own settings change, the core stops it (with the same
   5-second grace) and starts it again with the new ones straight away: no backoff, because it
   didn't fail. A change to another protocol's settings doesn't touch it. A protocol never
   reloads settings itself; restarting is the one way they arrive, so there is exactly one code
   path to get right.

**The rest of the home.** A built-in whose manifest asks for API scopes (Helpers does) is
handed the rest of the home in-process (`irori_protocol::home::Home`): entities, states and
their changes, history, the home's place, and service calls made as the extension, with the
call that caused them as their parent. Each needs its scope, as an engine's requests do
([automations.md](automations.md) §B2).

**Isolation.** Built-in protocols run in their own task, and **must never block**: no
long computation, blocking I/O, or `std::thread::sleep`, in `run` or before it returns its
future. Blocking one task blocks a shared worker, which no supervision can undo, so slow or
blocking work belongs in `tokio::task::spawn_blocking` or its own thread. This is a rule rather
than a guarantee because built-in protocols are first-party code, shipped and reviewed with
the core; anyone else's code runs as a separate process, where the operating system enforces the
boundary. Revisit if third-party code is ever allowed in-process (ROADMAP open question 7).

The core never waits on a protocol while holding its own state: operations reach the core
through bounded queues;
state reports for the same entity are merged so only the latest waits in line, and at most 4096
entities' reports wait at once (further ones are dropped and logged); service calls time out
after **10 seconds**. A panic while the protocol is starting counts as a crash. Third-party code only runs as an external process, never in the
core's process.

## 4. Identity

- The protocol names each device and entity with a `unique_id` it chooses and **never
  changes**: a MAC address, a Zigbee IEEE address, a cloud API's device id. It must be unique
  within the protocol.
- The core assigns the ids people see. A `DeviceId` is the protocol id and `unique_id` as a
  slug, and an `EntityId` builds on its device's id (or on `suggested_object_id`) — never on a name
  a person chose ([entities.md](entities.md) §4.3). People rename devices and entities; the
  protocol never notices, because it keeps using `unique_id`.
- The protocol id is the extension id (D25). Every device and entity it describes gets
  `protocol = <its id>`; it can't describe entries for another protocol.

## 5. Operations

**What a protocol can do:**

| Operation | Data | Notes |
|---|---|---|
| Describe a device | `DeviceDescription` (§6.1) | Adds it, or updates the one with the same `unique_id` |
| Describe an entity | `EntityDescription` (§6.2) | Same. Its device must be described first |
| Remove a device | `unique_id` | Also removes its entities. After a person's unpair it is forgotten for good, as one a person removed. Said on the protocol's own, it is only *gone*: out of the home, with its names, room, floorplan spot and history kept and its entity ids held, back as it was if described again, forgotten after 30 days or when a person says so ([config.md](config.md) §3.2) |
| Remove an entity | `unique_id` | Out of the home. Its name and history are kept, and its id is held for it until Irori restarts ([config.md](config.md) §3.2) |
| Report state | `StateReport` (§6.3) | A new value for one of its entities |
| Record hours | `unique_id`, list of `PastHour` | Authoritative hourly summaries for a numeric sensor whose readings arrive late, stored at each reading's hour rather than when it arrived |
| Set availability | entity `unique_id`s, or a device `unique_id` for all its entities; `available` \| `unavailable` | §6.4 |
| Set health | `running`, or `degraded` with a reason | §6.5 |
| Set waiting | what it found but can't use until a person helps, replacing the last list | §6.6 |
| Set unmodeled | what it found that Irori has no entity kind for yet, replacing the last list | §6.7 |
| Suggest a layout | floors and rooms, by name, that the owner can bring over; replacing the last proposal | §6.9 |
| Handle service calls | receives `ServiceCall` (§7), replies with a result | For its own entities only |
| Offer actions | which of its manifest's `actions` can be used right now, replacing the last list | §5.1 |
| Say an action is open | an action id, and how long it has left, or that it has closed | §5.1 |
| Handle actions | receives an action id, and whether to start it or stop it early; replies with a result | §5.1 |
| Unpair a device | receives a device `unique_id` and `force`; replies with a result | Only with `unpairs` in its manifest. §5.1 |
| Send a picture | receives a camera or image entity's `unique_id`; replies with a picture or why there's none | Only for its own `camera` and `image` entities. §5.2 |
| Send live video | receives a camera entity's `unique_id`, a quality and the codecs the page plays; sends an init segment, then video, until told to stop | Only for its own `camera` entities that say `live`. §5.3 |
| Answer another extension | receives a question (a method and its parameters) from an extension its manifest names in `answers`; replies with JSON or why not | Only with `answers` in its manifest. §5.5 |
| Tidy up before removal | is told it's about to be removed; undoes what it changed outside Irori, replies with a result | Only with `tidies_up` in its manifest. An error keeps it installed unless the owner uninstalls it anyway. §5.6 |
| Lend history | receives an entity's `unique_id`, a stretch of time and whether hours are wanted; replies with the changes or hourly summaries the bridged system kept | Only with `history` in its manifest. §5.7 |
| Store small data | key (1–128 characters) → JSON value, up to 64 KB each; load, store, forget | Private to the protocol, kept across restarts of it and of Irori, in the data directory's database. E.g. pairing keys, a cloud token refresh, the value a helper was left at. Not for settings (a person's decisions go in the config directory) and not for history |
| Log | leveled, structured log lines | Tagged with the protocol id |

**A removal someone else can say (MQTT).** Home Assistant's MQTT discovery removes an entity
by publishing an empty retained message on its config topic, and any client on the broker can
publish one: Home Assistant or Zigbee2MQTT re-pairing, renaming or restarting with other
settings, or a client spoofing it. The MQTT extension therefore never removes anything on such a
message. It stops listening on that entity's state and availability topics and marks the entity
`unavailable`, and that is all: the entity stays in the home with its name, room and history
until a person removes its device, and a config published on the topic again brings it back
under the same id. The Zigbee extension's own broker is reached by its own Zigbee2MQTT only; it
reports a cleared config as *Remove an entity*, which keeps the entity's history (above).

**Where an external protocol may keep files.** Its working directory is its own package
directory, which uninstalling deletes whole — right for a manifest and a binary, wrong for
anything underneath them. So the host also gives it `IRORI_EXTENSION_DATA`: an absolute path to
`$DATA/extension-data/<id>`, created before the process starts, for what has to outlive the
package. Zigbee is the case that makes this matter — Zigbee2MQTT's network key and pairing table
live in a directory of its own, and losing them strands every paired device. An update
(`extensions.md`) replaces the package and leaves this directory alone. Small values belong in the storage above instead; this
is for a subprocess's own files, which Irori can't hold for it.

### 5.1 Actions, and unpairing

Most protocols find devices by listening. Some have to be told to look: a Zigbee network takes a
new device only while it's open to joining. That is an **action**, declared in the manifest
(`[[contributes.protocol.actions]]`: `id`, `label`, and `seconds` for one that lasts a while) and
shown as a button on the extension's "+ Add device" screen. One with `place = "network"` is a button
on the network map instead (§6.8): Zigbee's **Scan network**. It is open while it runs, and that
isn't the network listening for devices, so the "+ Add device" screen leaves it out.

- The manifest says an action exists. The protocol says when it can be used (Zigbee's only once
  Zigbee2MQTT is up), and the button isn't offered before that.
- A timed action is **open** for a while. The protocol says so, with how long is left, and says
  again when it closes. It says how long rather than until when, so the core counts on its own
  clock. The page counts down from that, and the same number reaches a second tab or a reloaded
  page. The protocol reports what's true however it came about: Zigbee2MQTT's own "Permit join"
  switch opens the same network, and that shows as the same countdown.
- An open action can be **stopped** early. The protocol receives the same action with `stop` set.
- An action can have **ways**, each a small form: `[[...actions.ways]]` with `id`, `label`, an
  optional `hint`, `fields = [{ id, label, hint?, placeholder? }]` (lines of text) and
  `settings = [...]` (names from the extension's `config_schema`). At most 4 ways, 4 fields and 8
  settings each. Matter's "Add device" has two: *It is set up in another app* (a pairing code) and
  *It is new, or reset* (a pairing code, plus Bluetooth and the Wi-Fi network to join).
  - The page shows a choice of way when there's more than one, then that way's settings,
    prefilled the way the settings form is, then its fields.
  - The call carries the way and every one of its fields, trimmed, not empty and at most 512 bytes.
    The API refuses a missing way when there's more than one, a blank or unknown field, a setting
    the way doesn't list, and anything at all for an action without ways.
  - The settings that came with it are saved first. When that changed what the extension runs
    with, the API waits, up to a minute, for it to start again and offer the action again, and
    then calls it. So the action always runs on the settings in the form. The API answers with
    why when the extension stopped instead.
- An action that does its work before answering says how long it may take with
  `answer_within_seconds` (1 to 300). The core waits that long for it instead of the usual ten
  seconds. Adding a Matter device takes up to two minutes, about five over Bluetooth. While it waits, the protocol keeps
  serving everything else: it answers the action from a task of its own.

A protocol whose devices are paired to a network it keeps declares `unpairs = true`. Removing one
of its devices then asks the protocol to unpair it first ([config.md](config.md) §3.2):

- The protocol asks its network to let the device go. When the network agrees, the protocol
  removes the device (the ordinary *Remove a device* operation) and then replies.
- If the device doesn't answer, the protocol replies with why, and nothing changes: the device is
  still paired and still in the home.
- With `force`, the protocol drops the device from the network's records without waiting for the
  device to agree. This is for a device that is asleep, broken or gone.
- A protocol refuses what can't be unpaired. Zigbee refuses its own controller. Matter refuses a
  device it reaches through a bridge: that one leaves through the bridge's own app.

On the wire these are `action_call { id, action_id, stop, way, fields }` and
`unpair_device { id, unique_id, force }`, both answered with `action_result { id, error }`, and
`set_action_open { action_id, closes_in_ms }` from the protocol.

### 5.2 Pictures

A camera's picture isn't state: it would fill history and mean nothing to a flow. A page asks for
one when it wants it (`GET /api/entities/{id}/picture`, [api.md](api.md)), and the core asks the
camera's protocol. An `image` entity's picture is asked for the same way: the one it keeps now.

- The protocol replies with the picture as it is now: its type (`image/jpeg`, `image/png`,
  `image/webp` or `image/svg+xml`) and its bytes, at most 2 MB. Anything else is refused.
- It replies within 5 seconds, or the page is told the camera didn't answer in time.
- A protocol with no cameras replies that it has none. The SDK's `next_action` does that for it.

On the wire the request is `camera_picture { id, unique_id }`, answered with
`picture_result { id, picture: { content_type, data }, error }`, `data` being the bytes as
base64. In the SDK it is `Incoming::Picture`, from `ProtocolContext::next`.

### 5.3 Live video

A camera that says `live` ([entities.md](entities.md)) can be watched. Like its picture, its video
isn't state. A page opens `GET /api/entities/{id}/live` ([api.md](api.md)), and the core asks the
camera's protocol for a stream.

- **The container is fragmented MP4**, which browsers play through Media Source Extensions. The
  protocol makes it: an **init segment** (`video/mp4; codecs="…"`, at most 64 KB) once, then
  **fragments** (at most 4 MB each), a fragment that starts at a keyframe marked `key`. Neither
  the core nor the page knows anything about codecs.
- **The request says what to send**: one of the camera's `qualities` (`low`, its small stream, or
  `high`, its full size) and `accepts`, the codec families the page can play as MP4 names them
  (`avc1`, `hvc1`, `mp4a`, `flac`; the core leaves out any other name). The protocol sends video
  the page can play, and sound only in a codec it can; when there's no video it can play, it ends
  the stream saying so.
- **One stream for everyone.** The core asks for one stream per camera, quality and `accepts`,
  however many pages watch it. A page that comes later is sent the init segment the protocol
  already sent, and joins at the next keyframe. When the last page leaves, the stream runs on for
  10 seconds, so a page reloading doesn't make the camera start over, and then the core tells the
  protocol to stop. A camera sends **at most 4 streams** at once (each is a session on the
  camera, and cameras allow only a few); a page asking for a fifth is told so.
- **Video never waits.** Every hop between the camera and the page is a small queue that drops
  what doesn't fit instead of waiting, and then drops everything up to the next keyframe, since a
  decoder shows nothing useful until then anyway. A slow page costs its own frames, never the
  protocol's state reports or anyone else's view. In an extension process, video has its own queue
  to stdout, behind every other message.
- The protocol starts within about 15 seconds or the page is told the camera didn't start. A
  protocol with no cameras ends the stream at once saying so; the SDK's `next_action` does that
  for it.
- A camera reports `streaming` while it sends a stream, and `idle` again after.

On the wire the request is `live_start { stream, unique_id, quality, accepts }` and
`live_stop { stream }`; the protocol answers with `live_init { stream, mime, data }`,
`live_fragment { stream, key, data }` and `live_end { stream, error }`, `data` being the bytes as
base64. In the SDK it is `Incoming::Live`, whose `LiveFeed` refuses rather than waits
(`fragment` says whether it was `Sent` or `Skipped`) and whose `closed()` resolves when nobody
watches any more.

### 5.4 Talking through a camera

A camera that says `talk` ([entities.md](entities.md)) has a speaker a person can talk through,
like a walkie-talkie: the page sends sound while they hold a button. A page opens
`GET /api/entities/{id}/talk` ([api.md](api.md)), and the core asks the camera's protocol to open
its speaker.

- **The sound is the plainest there is**: 16-bit signed little-endian PCM, one channel, 8000
  samples a second, the rate every camera speaker takes. The page sends 20 ms (320 bytes) at a
  time, and a chunk is never more than 4 KB or half a sample. The protocol turns it into whatever
  its camera wants (G.711 µ-law or A-law for an ONVIF backchannel), so nothing between the page
  and the protocol knows about codecs.
- **One person at a time.** A camera's speaker plays one voice. While someone is talking through
  it, anyone else who tries is told so, rather than the voices being mixed or one cutting the
  other off.
- **The protocol says when it's listening.** It opens the speaker, says it's ready, and only then
  does the page show the person they're on. It has about 10 seconds to do that.
- **Sound never waits.** Like video, every hop drops a chunk that doesn't fit rather than holding
  anything up: a missing 20 ms is a click, a queue that backs up is a voice arriving seconds late.
- **Silence ends it.** 3 seconds with no sound, or 10 minutes in all, and the core closes the
  talk; the protocol closes the speaker when its sound ends. A protocol with no talking cameras
  ends the talk at once saying so; the SDK's `next_action` does that for it.

On the wire the request is `talk_start { stream, unique_id }`, then `talk_audio { stream, data }`
for each chunk (`data` the bytes as base64) and `talk_stop { stream }`; the protocol answers with
`talk_ready { stream }` and `talk_end { stream, error }`. In the SDK it is `Incoming::Talk`, whose
`audio` is the chunks and whose `line` says `ready()` and `end(error)`.

### 5.5 Questions from another extension

A protocol that bridges another system can answer questions about it that aren't devices or
entities: the Home Assistant extension tells the Automations extension about Home Assistant's
own automations, so the owner can bring one over as a flow
([flows.md](flows.md) §8, issue #198).

- **The one asked decides who may ask.** Its manifest names the extensions in `answers`
  ([extensions.md](extensions.md) §4). The core passes a question on only from one of them,
  and says which one asked; nobody else's question reaches it, and no API scope is needed.
- **An engine asks** with `ask_extension { id, extension, method, params }`
  ([automations.md](automations.md) §B2), answered with `answer` like its other requests.
- **The protocol receives it as `app_request`** with `from` set to the asker's id, and answers
  with `app_answer { id, value?, error? }`, the pair an engine's page uses. In the SDK it is
  `Incoming::Ask`, with `from`, `method` and `params`, answered with `reply`.
- **It has 20 seconds** to answer, as it may have to read the system it bridges first.
- **A core older than 1.9.0 doesn't know the message**, and drops the link of an extension
  that sends it. An engine that asks says `irori = ">=1.9.0"` in its manifest, and so does a
  protocol with `answers`, which an older core's manifest check refuses.

### 5.6 Tidying up before it's removed

A protocol that changed something outside Irori that only it can undo is asked to undo it before
it's removed: the Home Assistant extension switches back on the Home Assistant automations it
switched off for flows that ran in their place (issue #199).

- **Only with `tidies_up = true`** in its manifest ([extensions.md](extensions.md) §4). Any
  other extension is removed exactly as before, and never sees the message.
- **On the wire** it is `removing { id }`, answered with `action_result { id, error? }`. In the
  SDK it is `Incoming::Removing`, answered with `reply`. A protocol with nothing to undo answers
  at once.
- **An error keeps it installed, until the owner says otherwise.** The removal is refused with
  the protocol's words, which say what's left and what to do. A protocol that isn't running, or
  doesn't answer within 30 seconds, isn't removed either. The refusal is `409` with `code:
  "undo_failed"`, and the Extensions page then offers **Uninstall anyway**
  (`DELETE /api/extensions/<id>?force=true`): the protocol is still asked, in case it can undo
  it now, and is removed whatever it answers, leaving what it couldn't undo as it is. Uninstalling
  never becomes impossible because the other system is gone for good.
- **It is sent only when the extension is removed**, not when Irori stops or the extension is
  updated or restarted: then it is `stop`, and what it changed stays until it runs again.
### 5.7 History from before Irori

A protocol that bridges a system with its own history (Home Assistant's recorder) can lend it,
so a person trying Irori sees charts, and can backtest a flow, from the first day. It declares
`history = true` in its manifest ([extensions.md](extensions.md) §6.1). Nothing asks a protocol
that doesn't, so a home without one does no extra work.

- **Asked, never pushed.** The core asks when a page opens an entity's history or an engine
  reads it (`history:read`), one entity at a time. Nothing is asked when the protocol connects.
- **Only before Irori's own record.** The stretch asked for ends where Irori's own record of the
  entity begins (its first change, or for hours its first hourly summary), or now when it has
  none. The two never cover the same moment, so nothing is counted twice. At the seam, Irori's
  first change is dropped from what's shown when it says the same as the last lent one: it's
  the protocol saying what the entity is as it connected, not a change. So is the row Irori
  wrote itself as the entity was added, with no value yet; a device that said it didn't know
  is kept.
- **Only onto all of Irori's own.** When Irori's own changes were cut to the newest 2,000,
  nothing is lent: it would end where Irori's record begins, and the stretch between that and
  the oldest change shown would be covered by neither. A page says it was cut instead.
- **Never stored.** What's lent is joined with Irori's own history in the answer and kept in
  memory for up to 10 minutes. It's never written to `irori.db`. Pages say where it came from:
  `/api/history/{id}` and its `summary` carry `borrowed: { from, until }` ([api.md](api.md)).
- **Bounded.** At most 7 days of changes and 366 days of hours; at most 2,000 changes (the
  newest) and 8,784 hours in an answer, and 2,000 changes for an entity once joined with Irori's
  own; two questions at a time across the home; 8 seconds to answer, after which Irori's own
  history is shown alone. An engine's one question fills in at most 24 entities this way, all
  within the same 8 seconds: once they're up, nothing more is asked. The core checks each change
  against the entity, as it would a report, drops what's outside the stretch, and keeps only
  what it checked.
- **Changes** are `{ at, availability?, state }`, `state` the entity kind's value or `null`
  when the system didn't know it. While the system had lost the device (`unavailable`), `state`
  is the last value it had, as in Irori's own record.
  **Hours** are `{ start, value, min?, max? }`: the hour's average for a measurement, or how much
  a counter changed.

On the wire the request is `past_history { id, unique_id, since, until, hourly? }`, answered
with `past_history_result { id, changes?, hours?, error? }`. In the SDK it is
`Incoming::History`, from `ProtocolContext::next`; `next_action` refuses it for a protocol that
doesn't read it.

**What it can't do:** see or change other protocols' devices and entities (without the `api`
permissions, [extensions.md](extensions.md) §7), touch rules, write history, or set timestamps and
contexts itself.

## 6. Messages from the protocol

JSON field names are `snake_case`; optional fields may be omitted. Unknown fields are rejected.
Schemas: `schemas/device-description.schema.json`, `entity-description`, `state-report`.

### 6.1 DeviceDescription

| Field | Type | Required | Notes |
|---|---|---|---|
| `unique_id` | `UniqueId` | yes | |
| `name` | `Name` | yes | Updated each time the device is described. Once people can rename devices (config spec, M0.7), a name they set wins |
| `manufacturer`, `model`, `sw_version`, `hw_version`, `serial_number` | string | no | Informational, updated every time |
| `suggested_area` | `Name` | no | An area name the device reports for itself (ESPHome's `area`). Used only when the device is new and has no area; the core matches it to an existing area by name |
| `via_device_unique_id` | `UniqueId` | no | The bridge or hub it's reached through. Not its own `unique_id` |
| `connections` | `[{ "kind": "mac" \| "ieee" \| "serial", "value": string }]` | no | What hardware it is, for an extension that reaches devices another extension may reach too (a bridge to another hub). Left out by an extension that talks to its devices directly. An empty `value` is refused |

**One device, two extensions.** A `unique_id` belongs to its extension, so a plug reached both
through a bridge to another hub and by its own extension would be two devices. `connections`
says what the device is, and the core recognises it:

- Values are kept in one spelling. A `mac` (EUI-48) or `ieee` (EUI-64) address is lowercase,
  without `:`, `-`, `.`, spaces or a leading `0x`: `AA:BB:CC:DD:EE:FF` is `aabbccddeeff`. A
  `serial` is trimmed and otherwise kept as it is.
- A device with connections is compared with the devices of *other* extensions, by their
  `connections`, their `serial_number`, and their `unique_id` when it is an address: 12 hex
  digits is a MAC (ESPHome, TP-Link, SwitchBot), 16 an IEEE address (Zigbee: `0x…`, and
  Zigbee2MQTT's `zigbee2mqtt_0x…`). A serial number only ever matches a serial number. A
  `unique_id` that isn't an address, like Matter's fabric and node or a Cast or ONVIF uuid,
  matches by serial number alone. A serial number is only unique within one maker, so two
  devices match on it only when their `manufacturer` is the same, ignoring case, or one of them
  doesn't name one.
- An identifier one extension gives to more than one of its devices (a maker's placeholder
  serial number, say) tells nothing apart and matches nothing. Nor does a serial number that
  is a placeholder on its face: fewer than four letters or digits, one character repeated,
  counting digits (`123456789`), or, ignoring case and punctuation, one of `unknown`, `none`,
  `null`, `n/a`, `default`, `serial`, `serial number`, `not available`, `test` or `test_sn`.
- On a match, the device that named connections is the copy: its `duplicate_of` is the other
  device's id ([entities.md](entities.md) §4.3). Of several matches, it is a copy of the first in
  id order that named no connections. When every match named some, the one to keep is the one
  in the home, then the one seen first in this run, then the first by id; the others are its
  copies, so two copies never point at each other.
- A copy that isn't in the home isn't held or offered: it is left out of the found list, and "Add
  all" passes it over. The device it copies lists the copy's extension in `also_through`.
- A copy that was added before its twin was found stays in the home, and both carry the flags.
  Its page offers to hand it over to its twin, which keeps its name, room, floorplan spot and
  history and takes over the automations that used it; it can be handed back
  ([config.md](config.md) §3.11, [api.md](api.md) §3).
- When the other device is gone from its extension, the copy is offered again. Taking a device
  out of the home is not that: it is still found, and its copies stay copies.
- An extension that never sends `connections` changes nothing: until one does, the core builds
  no index and compares nothing.

### 6.2 EntityDescription

| Field | Type | Required | Notes |
|---|---|---|---|
| `unique_id` | `UniqueId` | yes | |
| `name` | `Name` | if no device | Leave out for a device's main feature (a smart plug's relay): it then uses the device's name |
| `device_unique_id` | `UniqueId` | if no name | The device it belongs to |
| `suggested_object_id` | slug | no | The part after `.` in its entity id, when it's new. Otherwise derived from the names |
| `capabilities` | `Capabilities` ([entities.md](entities.md) §4.4) | yes | `capabilities.kind` is the entity's kind, and must be one of the manifest's `entity_kinds` |
| `entity_category` | `config` \| `diagnostic` | no | When it's one of the device's settings or diagnostics ([entities.md](entities.md) §4.4). Without one, the device's page lists the entity under Controls or Sensors by its kind. Updated each time it's described |

Describing an existing entity again updates its name and capabilities (a nameless entity follows
its device's name); it never changes its kind or its id. A different kind needs a different
`unique_id`. If the new capabilities no longer fit the stored value, the value is forgotten
(`null`) until the next report.

### 6.3 StateReport

| Field | Type | Required | Notes |
|---|---|---|---|
| `unique_id` | `UniqueId` | yes | |
| `state` | `State` ([entities.md](entities.md) §5.3), or `null` | yes, even when `null` | `null` when the device doesn't know (e.g. it just rebooted) |
| `attributes` | map of `AttributeKey` → any JSON | no | Replaces all attributes; leave out to clear them |
| `caused_by` | `ContextId` | no | The context of the service call this change answers |
| `replayed` | bool | no, default `false` | The protocol is repeating what it last heard rather than hearing something new, e.g. a retained MQTT message delivered on (re)subscribing. For an `event` it means "not a press" ([entities.md](entities.md) §5.3); for anything else it changes nothing |

The core turns a report into the entity's `EntityState`: it sets `last_reported`, updates
`last_changed` and `last_updated` if something changed, and sets the context:

- with `caused_by`: a new context whose `parent_id` is that call's context, so "the lamp turned
  off because rule X ran" is traceable;
- without: a new context with `origin: device`.

Report what the device says, when it says it. A protocol shouldn't report a value it only
asked for (optimistic state) unless the device can't report back; see open question 2.

### 6.4 Availability

Separate from state (ROADMAP D20). Describing an entity marks it `available`: the protocol is
in touch with it, whether it's new or described again after a restart. When a device drops off the
network, set it `unavailable` (per device, or per entity); the last value stays. Setting the same
availability again counts as hearing from the device (it moves `last_reported`); the core marking
entities unavailable after a crash doesn't, so "last heard from" stays true. When the
protocol itself stops or crashes, the core marks all its entities `unavailable`.

### 6.5 Health

What the protocol says about itself, shown on the Extensions page:

- `running`: everything's fine.
- `degraded` + reason: working, with a problem worth showing. For example `2 of 5 devices
  unreachable`. (What it found and has no kind for goes in its unmodeled list, §6.7, not here.)

`starting`, `failed`, and `disabled` are set by the core ([extensions.md](extensions.md) §8).

### 6.6 Waiting

Something the protocol has found and can't use until a person does something: a device that
wants an encryption key, one that has to be paired, an account to sign in to. The protocol
sends the **whole list** whenever it changes (an empty list when nothing waits), and the core
shows it with the extension. It is cleared whenever the protocol stops, because a list from a
stopped protocol is out of date.

| Field | Type | Required | Notes |
|---|---|---|---|
| `unique_id` | `UniqueId` | yes | The handle the device will have once it's in the registry, so what a person provides now stays attached to it (ROADMAP D31) |
| `name` | `Name` | yes | What it announced itself as |
| `reason` | string | yes | What's needed, in a sentence: `it wants an encryption key`, `the encryption key doesn't match` |
| `secret` | `{ path, label, hint? }` | no | Where a secret that would unlock it goes |

Waiting items are **not** devices in the registry. Nothing is known about them beyond what they
announced, and a device with no entities that can't do anything is worse to show than a clear
"found, needs a key".

**Secrets.** `secret.path` is a list of table keys inside the protocol's own table in
`secrets.toml`, e.g. `["keys", "00:11:22:33:44:55"]`. The UI can take a secret for any
protocol without knowing what it means, and the core writes it to exactly that place. The
core accepts a secret **only at a path the protocol is currently asking for**: until there is
sign-in (ROADMAP D12), an endpoint that wrote anything anywhere would let anyone on the network
rewrite anyone's settings. A secret, once given, is never sent back, and the protocol receives
it on its next start (§3, step 6).

**A login.** A secret request with `username: { label, placeholder? }` asks for a username as
well: a camera's login, an account's. The page shows both fields, and the core writes the two side
by side, at `path` + `username` and `path` + `password` (`["cameras", "<id>"]` becomes
`[<extension>.cameras.<id>]` with `username` and `password` in it). The API refuses a username
for a request that didn't ask for one, and a login without one.

### 6.7 Unmodeled

What a protocol found that Irori has no entity kind for yet: a device's fan, its infrared
blaster, a setting it exposes as a `number`. Like waiting (§6.6), the protocol sends the **whole
list** whenever it changes, across all its devices, and the core clears it when the protocol
stops. A separate operation rather than a field on `DeviceDescription`, because some protocols
learn about a device's parts one message at a time (MQTT discovery publishes each component on
its own topic).

| Field | Type | Required | Notes |
|---|---|---|---|
| `device_unique_id` | `UniqueId` | no | The device it's on. Left out when it isn't on one |
| `platform` | slug | yes | What the protocol calls this kind of thing (`fan`, `infrared`). Deliberately not an entity kind |
| `name` | `Name` | no | |
| `reason` | string | no | Why Irori can't use it, when it's a kind Irori has but this one couldn't be read or was refused: a command template that needs Jinja, a value the core turned down. Left out for a kind Irori doesn't have |

A thing of a kind Irori has that it can't use is listed the same way, with its `reason`, rather
than dropped with only a log line.

These are **not entities**: no id, no state, nothing to call. The device's page lists them ("Also
has Ceiling fan (fan), which Irori doesn't support yet"), and the extension's card lists those
that aren't on a device in the home. Nothing is made up for them, because a kind is part of an
entity's id ([entities.md](entities.md) §3) and a placeholder kind would have to change, breaking
every rule that named it. When Irori gains the kind, the protocol describes the thing as an
entity and leaves it off this list.

### 6.8 Network

A map of the protocol's networks as it sees them (`set_networks`, or `set_network` for one):
Irori or the controller it runs, the coordinators, border routers, access points and routers
between, and its devices, with what reaches what. The Devices page's **Network map** tab draws
every protocol's maps as one home: each map's `controller` is Irori, so they all meet in the
middle, and an `access_point` with the same id in two maps (the home's Wi-Fi, for Matter and
ESPHome; `access_point_id` makes it from the access point's MAC address, or `wifi` when that isn't
known) is one. Only the home's own devices are drawn: a node whose `device_unique_id` isn't a
device in the home is left out, unless an added device's way to Irori runs through it, and a map
with none of the home's devices on it isn't drawn at all. Two maps of the same name say whose each
is ("Matter (Demo)"). A device's messages travel along its path to Irori, at most one spark a
device every 10-18 s, each a little after its message and one at a time. A device can be dragged
somewhere else on the map, and that browser keeps it there (node ids on the joined map are the
extension's id and which of its maps, then the node's own, so they hold from one visit to the next).

The protocol sends **every map** whenever one changes, and the core keeps the last ones, in
memory, until the protocol stops. An empty list takes them away. They aren't published to every
page the way the rest of an extension's status is: they change often, and only the Network map tab
reads them, every few seconds (`GET /api/network`, [api.md](api.md) §3).

| Field | Type | Required | Notes |
|---|---|---|---|
| `name` | string, 1-100 | no | "Zigbee", "Matter": the network's name on the map, and which colour it's drawn in. Without one, the extension's name |
| `detail` | string, ≤ 200 | no | "Channel 15, PAN 0x1a62", "Thread network home-42" |
| `scanned_at` | RFC 3339 time | no | When its links were last measured, for a protocol that measures them now and then (Zigbee's scan) rather than all the time |
| `nodes[].id` | 1-64 of letters, digits, `_.:-` | yes | Its id in this map, once each |
| `nodes[].name` | string, 1-100 | yes | |
| `nodes[].role` | `controller`, `coordinator`, `border_router`, `access_point`, `router`, `end_device`, `sleepy_end_device`, `device`, `cloud` | yes | `device` is one on the home's own network (Wi-Fi or Ethernet). `cloud` is a vendor's servers a cloud protocol reaches its devices through ("SwitchBot cloud"): drawn as the way into them, and a network with one is drawn in the cloud colour |
| `nodes[].medium` | `thread`, `wifi`, `ethernet`, `zigbee`, `bluetooth`, `ip`, `serial`, `internet` | no | How it's connected. `internet` is the link to and from a vendor's cloud |
| `nodes[].device_unique_id` | `UniqueId` | no | The device it is, when it's one of the protocol's |
| `nodes[].detail` | string, ≤ 200 | no | "Thread router, channel 25" |
| `nodes[].host` | lowercase host name, ≤ 253, no trailing dot | no | Its mDNS host (`fuchsia-dce5-5ba4-40db.local`; `host_name` makes it). Nodes in different maps with one host are one node on the joined map: a Nest Hub is a Cast device and a Thread border router, and is drawn once, as the device, the way into Thread |
| `links[].from`, `links[].to` | node ids | yes | `from` is the end further from the controller, when known |
| `links[].medium` | as above | no | A `serial` or `ethernet` link without a quality is drawn as a cable |
| `links[].quality` | `poor`, `fair`, `good`, `excellent` | no | Steps, not a raw signal strength: a map that changes on every report isn't one anyone can read. `LinkQuality::from_rssi` and `from_lqi` make them |
| `links[].reading` | string, ≤ 16 | no | What was measured, for the link's label and the side panel: "-61 dBm", "LQI 148", "USB" |
| `links[].detail` | string, ≤ 200 | no | |

At most 8 maps per protocol, each with at most 512 nodes and 2048 links. A map with a link to a
node it doesn't have, or an id used twice, is refused (and logged), and the last good ones stay.

What draws a map today:

- **Zigbee**: the coordinator and every device Zigbee2MQTT knows (`bridge/devices`), and the links
  its network scan measured (`bridge/request/networkmap`, raw). The scan is slow and busy on the
  radio, so it runs a minute after starting, then every 6 hours, and when someone presses **Scan
  network** on the map (an action with `place = "network"`, §5.1). Until then the links are drawn
  but not measured.
- **Matter**: the Thread network, its border routers, and the Wi-Fi and Ethernet devices, from the
  controller's own diagnostics.
- **ESPHome**: every device on the home's Wi-Fi, each with its signal when it has a Wi-Fi signal
  sensor.
- **SwitchBot**: Irori, then "SwitchBot cloud" over the internet, then each hub and each device on
  Wi-Fi of its own, and the devices behind a hub hanging off it over Bluetooth.
- **ONVIF Cameras**: each camera, wired straight to Irori or on the home's Wi-Fi. A Reolink says which
  through its own API; another camera through ONVIF's network interfaces when it gives their
  type, and one that doesn't say is drawn on Wi-Fi.
- **Home Assistant**: Irori, then Home Assistant on the home's network, then each device that comes
  over, straight from Home Assistant or from the device it's reached through (a bulb through its
  Hue bridge, a Zigbee device through Zigbee2MQTT). A device is on Zigbee, Bluetooth or the home's
  network when Home Assistant knows its address there, and an online service it lists as a device
  (the weather, the sun) is reached over the internet.
- **Demo**: all three, made up, so the map can be seen without hardware.

### 6.9 Suggested layout

How the home is divided, as a protocol knows it: a bridge to another home system (Home Assistant)
has that system's floors and areas. The protocol proposes them with `suggest_layout`, and the
owner brings them over in one step. Nothing is made until they do, and nothing that exists is
ever renamed, moved or removed: a proposal only adds what's missing.

| Field | Type | Required | Notes |
|---|---|---|---|
| `floors[].name` | `Name` | yes | |
| `floors[].level` | integer, -128 to 127 | no | 0 is the entrance level, negative is below ground. Left out is 0 |
| `areas[].name` | `Name` | yes | A room |
| `areas[].floor` | `Name` | no | The floor it's on: one in the same proposal, or one Irori already has. A name that's neither leaves the room on no floor |

The protocol sends the **whole proposal** whenever it changes; an empty one withdraws it. The core
keeps the latest, in memory, until the protocol stops, crashes or is removed, like waiting
(§6.6). A name said twice (compared trimmed and ignoring case) is kept once, the first time, and
a proposal keeps at most 256 floors and 1024 rooms.

The owner's home (`GET /api/home`, [api.md](api.md) §3) shows the proposal on the extension as
`suggested_layout`, holding only the floors and rooms the home doesn't have by those names yet,
matched as a `suggested_area` is (trimmed, ignoring case; [config.md](config.md) §5). Once the home
has them all the field is gone, so an extension that never proposes anything looks exactly as it
did. A room the owner removes later is proposed again while the protocol still names it.

Accepting (`POST /api/extensions/{id}/layout`) carries what the owner was shown, and makes the
missing floors and rooms that are both in it and still proposed, in one edit of `areas.toml`, each
room on the floor it was proposed on. One added or changed after the page drew it stays on offer. Devices whose `suggested_area` names one
of the new rooms land in it at once, unless a person has said where they are (config.md §5).

A core from before `suggest_layout` doesn't know the message, and an unknown message ends the
protocol's link, as does a name that isn't a valid `Name`. A protocol that proposes a layout
requires a core that knows it in its manifest's `irori`, and sends only names it has trimmed and
checked.

## 7. Service calls

### 7.1 Standard services

Each entity kind has standard services. A protocol handles the ones for every kind in its
manifest's `entity_kinds`.

| Service | `data` | Notes |
|---|---|---|
| `light.turn_on` | `brightness` 1–255, `color_temp_kelvin` 1000–20000, `rgb` `[r, g, b]`; all optional; not both color settings | No data: on at its last brightness and color |
| `light.turn_off` | none | |
| `switch.turn_on` | none | |
| `switch.turn_off` | none | |
| `number.set_value` | `value`, a finite number within the number's `min`–`max` | |
| `number.increment`, `number.decrement` | `by` (optional), a number above zero. Left out, the number's own `step` | **Never sent to a protocol**: the core works out the value it comes to, from the value the number has or was last told to have, stopping at `min` or `max`, and sends that as `number.set_value`. So every number counts, a device's setting or a counter Irori keeps. Refused while the number hasn't said its value |
| `select.select_option` | `option`, one of the select's `options` | |
| `text.set_value` | `value`, a string within the text's lengths | |
| `button.press` | none | |
| `cover.open`, `cover.close` | none | `cover.toggle` resolves to one of them: an open or opening cover closes |
| `cover.stop` | none | Needs `stop` |
| `cover.set_position` | `position` 0–100 | Needs `position` |
| `cover.set_tilt` | `tilt` 0–100 | Needs `tilt` |
| `lock.lock`, `lock.unlock` | `code`, optional | The code is required when the lock `requires_code`. `lock.toggle` unlocks a locked or locking lock and locks anything else |
| `lock.open` | `code`, optional | Needs `open` |
| `alarm_control_panel.alarm_arm_home`, `…alarm_arm_away`, `…alarm_arm_night`, `…alarm_arm_vacation`, `…alarm_arm_custom_bypass` | `code`, optional | Needs that mode among its `arm_modes`. The code is required when the panel has a `code_format` and `code_arm_required`; digits only when the format is `number` |
| `alarm_control_panel.alarm_disarm` | `code`, optional | The code is required when the panel has a `code_format` and `code_disarm_required` |
| `alarm_control_panel.alarm_trigger` | `code`, optional | Needs `trigger` |
| `vacuum.start`, `vacuum.pause`, `vacuum.stop`, `vacuum.return_to_base`, `vacuum.locate`, `vacuum.clean_spot` | none | Each needs the capability of its name (`return_to_base` needs `return_home`) |
| `vacuum.set_fan_speed` | `fan_speed`, one of its `fan_speeds` | |
| `lawn_mower.start_mowing`, `lawn_mower.pause`, `lawn_mower.dock` | none | Each needs the capability of its name |
| `scene.turn_on` | none | Home Assistant's name for setting a scene |
| `camera.turn_on`, `camera.turn_off` | none | Its privacy switch. Only for one with `on_off` |
| `camera.enable_motion_detection`, `camera.disable_motion_detection` | none | Only for one with `motion_detection` |
| `camera.move` | `{ pan?, tilt?, zoom?, seconds? }`, speeds from -1 to 1, at least one; `seconds` 0.1 to 10, 0.5 when absent | Turns it at those speeds for `seconds`, then it **stops on its own**, so a lost `camera.stop` never leaves it turning; a page holding a button sends it again before it runs out. `pan`/`tilt` only for one with `pan_tilt`, `zoom` for one with `zoom` |
| `camera.stop` | none | Stops a move now. For one with `pan_tilt` or `zoom` |
| `camera.go_to_preset` | `{ preset }` | One of its `presets`' ids. For one with `presets` |
| `timer.start` | `duration` (optional), seconds above 0, at most a year | Left out: its own `duration`, or what was left when it was paused |
| `timer.pause`, `timer.cancel`, `timer.finish` | none | |
| `timer.change` | `by`, seconds to add, or to take away when negative | Taken past its end, it finishes |
| `notify.send_message` | `message`, 1–4096 characters; `title` (optional), 1–255 | A title only for one with `title` |
| `remote.turn_on` | `activity` (optional), one of its `activities` | `remote.toggle` resolves to `turn_on` or `turn_off` |
| `remote.turn_off` | none | |
| `remote.send_command` | `command`, 1–32 names its protocol knows (`volume_up`); `device` (optional), which of the devices it drives; `repeats` (optional), 1–255 | |
| `todo.add_item` | `item`, 1–255 characters | Needs `add` |
| `date.set_value` | `date`, a calendar day (`2026-10-14`) | Home Assistant's field names, here and below |
| `time.set_value` | `time`, a time of day (`06:45:00`, or `06:45`) | |
| `datetime.set_value` | `datetime`, a `Timestamp` | An ESPHome device counts seconds from 1970 to 2106, and refuses a moment outside that |
| `valve.open`, `valve.close`, `valve.stop`, `valve.set_position` | as the cover's | As a cover's, without tilt. `valve.toggle` closes an open or opening valve |
| `siren.turn_on` | `tone` (one of its `tones`), `volume_level` 0.0–1.0, `duration` 1–86400 s; all optional | Each needs the siren to say it can. `siren.toggle` resolves to `turn_on` or `turn_off` |
| `siren.turn_off` | none | |
| `climate.set_hvac_mode` | `hvac_mode`, one of its `hvac_modes` | |
| `climate.set_temperature` | `temperature`, or both `target_temp_low` and `target_temp_high` (low ≤ high), in °C within its `min_temp`–`max_temp`; optionally `hvac_mode` to switch to | A single target needs `target_temperature`; a range needs `target_temperature_range` |
| `climate.set_humidity` | `humidity` %, within its `target_humidity` range | |
| `climate.set_fan_mode`, `climate.set_swing_mode`, `climate.set_preset_mode` | `fan_mode`, `swing_mode`, `preset_mode`: one of its lists | |
| `climate.turn_on` | none | Back to the last mode it was in other than `off` (the protocol remembers it), or its first mode that isn't. `climate.toggle` resolves to `turn_on` from `off`, `turn_off` from anything else |
| `climate.turn_off` | none | Needs `off` among its modes. Its own power switch when it has one (MQTT's `power_command_topic`), otherwise the `off` mode |
| `water_heater.set_temperature` | `temperature` in °C within its `min_temp`–`max_temp`; optionally `operation_mode` to switch to | Needs `target_temperature` |
| `water_heater.set_operation_mode` | `operation_mode`, one of its `operation_modes` | |
| `water_heater.turn_on`, `water_heater.turn_off` | none | Its own switch when it has one (`on_off`); otherwise the `off` mode, and back to the last mode other than `off`, as a climate entity. `water_heater.toggle` resolves to one or the other |
| `humidifier.turn_on`, `humidifier.turn_off` | none | `humidifier.toggle` resolves to one or the other |
| `humidifier.set_humidity` | `humidity` %, within its `humidity` range | |
| `humidifier.set_mode` | `mode`, one of its `modes` | |
| `media_player.turn_on`, `media_player.turn_off` | none | Each needs its flag. There is no `media_player.toggle` |
| `media_player.volume_set` | `volume` 0–100 | Needs `volume` |
| `media_player.volume_mute` | `mute` bool | Needs `mute` |
| `media_player.media_play`, `media_player.media_pause`, `media_player.media_play_pause`, `media_player.media_stop` | none | Always available. `media_play_pause` plays when it isn't playing and pauses when it is; the protocol decides from the last status |
| `media_player.media_seek` | `position`, seconds, finite, 0 or more | Needs `seek` |
| `media_player.media_next_track`, `media_player.media_previous_track` | none | Need `queue` |
| `media_player.play_media` | `content_type` and `content_id`, each non-blank (up to 255 and 2048 characters); optional `title`, `artist`, `album`, `image_url` | Needs `play_media` |
| `update.install` | none | Needs `install`. Installs the latest version. Refused while one is already installing, and when the entity says nothing is available (a skipped version included) |
| `update.check` | none | Needs `check`. Looks for a newer version now |
| `update.skip`, `update.clear_skipped` | none | **Never sent to a protocol**: the core answers them (below) |
| `fan.turn_on` | `percentage` 1–100, `preset_mode`; both optional | `fan.toggle` resolves to `turn_on` or `turn_off` |
| `fan.turn_off` | none | |
| `fan.set_percentage` | `percentage` 0–100 | 0 turns it off. Needs a `speed_count` |
| `fan.oscillate` | `oscillating` bool | Needs `oscillate` |
| `fan.set_direction` | `direction` `forward` \| `reverse` | Needs `direction` |
| `fan.set_preset_mode` | `preset_mode`, one of its `preset_modes` | |

`sensor` and `binary_sensor` have no services.

**What the core resolves first,** so protocols don't have to:

- **Toggle.** People and rules can call `light.toggle`; the core reads the current state and
  sends `turn_on` or `turn_off`. Until the device reports back, the core remembers what it last
  told the entity to be and resolves the next toggle against that, so two toggles at once cancel
  out instead of both doing the same thing. That memory is cleared when the device reports, and
  whenever a call doesn't reach the protocol or comes back failed: an error, a timeout, a
  dropped call, or a caller who gives up before delivery. A caller who gives up *after* delivery
  leaves it in place, because the protocol has the call and its report is still coming.

  Calls on one entity are also handled one at a time, but that's ordering, not a guarantee: a
  caller who gives up mid-call releases its turn while the protocol may still be working, so
  two commands can briefly overlap at the device. Correctness rests on the remembered command
  above, not on the ordering.
- **Updates, one at a time.** A Zigbee update takes from ten minutes to an hour and fills the
  network every other device shares, so the core sends a protocol one `update.install` at a
  time. An install asked for while another runs on the same protocol succeeds at once and waits
  its turn; `GET /api/home` lists what is waiting (`installs`). The next goes when the running
  one ends: it leaves `in_progress`, its installed version changes, its protocol reports a
  `last_error`, it never starts within two minutes, or it says nothing for ninety. A protocol reports what the device says
  (`in_progress`, `progress`, the versions) and nothing else is asked of it. An install that
  couldn't be sent when its turn came says why in the entity's `last_error`, since nobody is
  waiting for the answer by then.
- **Skipping.** `update.skip` and `update.clear_skipped` change what the core remembers about
  the entity ([entities.md](entities.md) §5.3) and are never sent on.
- **Friendlier parameters.** `brightness_pct` from people becomes `brightness`.
- **Capabilities.** A call asking for something the entity can't do (brightness on a
  non-dimmable light, a color temperature outside its range) is rejected before it reaches the
  protocol.

### 7.2 ServiceCall

What the protocol receives. Schema: `schemas/service-call.schema.json`.

| Field | Type | Notes |
|---|---|---|
| `service` | service name (§7.1) | |
| `unique_id` | `UniqueId` | Which entity, in the protocol's terms |
| `data` | object | The service's data; left out when empty |
| `context` | `Context` | Why it's being called. Pass `context.id` back as `caused_by` when reporting the result |

There's deliberately no `entity_id`: that's the user's name for the entity and can change at any
time (§4). The core has already checked that the entity belongs to this protocol, is of the
service's kind, and can do what's asked, and it checks again right before sending, in case the
protocol changed the entity meanwhile. A change in the last moment still reaches the
protocol, which answers with an error like any other device trouble (§7.3): the core never
holds the registry while waiting on a protocol (§3).

### 7.3 Result

The protocol replies once per call, **after the device accepted the command** (not after the
new state is confirmed; that comes as a state report):

- `ok`
- `error` with a code and a message for people:
  - `unavailable`: the device can't be reached right now;
  - `failed`: the device or service refused or failed, e.g. the cloud API returned an error.

The core adds `timeout` when there's no reply within 10 seconds. Errors go back to whoever made
the call (the UI, the CLI, a rule's trace).

## 8. What the core checks

Beyond the types (layer 2), the core checks every operation against the registry and the
manifest (layer 3), and rejects it with a message naming the problem:

- an entity's kind is in the manifest's `entity_kinds`;
- `device_unique_id` and `via_device_unique_id` refer to devices this protocol described;
  `via` chains have no cycles;
- an entity isn't re-described with a different kind;
- a state report's kind matches the entity's, and fits its capabilities (`brightness` only if
  dimmable, a sensor value matching `value_type`);
- `caused_by` is the context of a call delivered to this protocol in the last 5 minutes (the
  core remembers up to 1024 per protocol).

A rejected describe returns the error to the protocol. A rejected state report is logged and
dropped, and the Extensions page shows how many were rejected.

## 9. Built-in protocols (Rust)

Built-in protocols implement a trait from the SDK (`irori-protocol`). Roughly:

```rust
pub trait Protocol: Send + 'static {
    /// Its settings. The config schema is generated from this type.
    type Config: DeserializeOwned + JsonSchema + Send;

    /// The manifest, e.g. `include_str!("../irori-extension.toml")`.
    const MANIFEST: &'static str;

    /// Runs until told to stop. Returning an error, or panicking, marks it failed.
    fn run(
        config: Self::Config,
        ctx: ProtocolContext,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send;
}
```

`ProtocolContext` offers exactly the operations in §5 and nothing else. Service calls arrive
through it, and it ends when the protocol should stop:

```rust
async fn run(config: Config, mut ctx: ProtocolContext) -> Result<(), ProtocolError> {
    let mut lamp = connect(&config.address).await?;
    ctx.describe_device(lamp.device()).await?;
    ctx.describe_entity(lamp.entity()).await?;
    loop {
        tokio::select! {
            call = ctx.next_call() => match call {
                Some(call) => call.reply(lamp.apply(&call.service).await),
                None => return Ok(()), // told to stop
            },
            update = lamp.next_update() => ctx.report_state(update?),
        }
    }
}
```

The exact API is settled in M1.1, with `extensions/demo` as the reference protocol to copy.

## 10. External protocols

External protocols are separate processes, in any language. They do the **same operations**,
as JSON messages over a connection to the core, with the payloads defined in §6–§7.

**Framing.** A child process speaks on stdin and stdout: one JSON object per line, each tagged
by its `"type"`. A line is at most 8 MiB (`MAX_LINE`), not counting its newline; either side
ends the link on a longer one, so the core stops and restarts an extension that sends one. Its
stderr is its log, shown on its card. There is no `log` message. Every
message is one of two enums in `crates/irori-protocol/src/process.rs`: `FromExt` (extension
→ core) and `ToExt` (core → extension). Their JSON Schemas are
[`schemas/extension-to-core.schema.json`](../../schemas/extension-to-core.schema.json) and
[`schemas/core-to-extension.schema.json`](../../schemas/core-to-extension.schema.json),
generated from those types, so check messages against them. A message with an `id` is
answered with the same `id`. Sample conversations are in
`crates/irori-protocol/tests/fixtures/`.

**Lifecycle**

| Direction | `type` | Fields | Meaning |
|---|---|---|---|
| core → | `hello` | `settings`, `pings`? | The first message, always from the core: the extension's settings ([extensions.md](extensions.md) §5). `pings: true` offers pings to an extension that answers them. |
| → core | `pong` | — | Sent once after a `hello` with `pings: true`, to say this extension answers pings, then in answer to each `ping`. Answer from the code that does the work, not from a thread that only reads the pipe: the answer is what tells the core the extension isn't hung. The Rust library does this for you. |
| core → | `ping` | — | Are you still there? Sent only to an extension that said it answers, when it has been quiet. One that sends nothing for 90 s is taken for hung and restarted, within 120 s if it has stopped reading too (§3). One that never answers is never pinged. |
| core → | `stop` | — | Finish up and exit. Killed if it hasn't within the grace period (default 5 s). |
| → core | `set_health` | `health`: `"running"` or `{"degraded": reason}` | What the extension says about itself (§6.5). |

**Devices, entities and state** (answered with `reply`, unless noted)

| Direction | `type` | Fields | Meaning |
|---|---|---|---|
| → core | `describe_device` | `id`, `device`: `DeviceDescription` | A device, new or changed (§6.1). |
| → core | `describe_entity` | `id`, `entity`: `EntityDescription` | An entity, new or changed (§6.2). |
| → core | `remove_device`, `remove_entity` | `id`, `unique_id` | It's gone (§5). |
| → core | `set_availability` | `id`, `target`: `{"device": uid}` or `{"entities": [uid…]}`, `availability` | Which entities can be reached (§6.4). |
| → core | `state_report` | `report`: `StateReport` | A new state (§6.3). Not answered. |
| → core | `record_hours` | `id`, `unique_id`, `hours`: `[PastHour…]` | Authoritative hourly summaries for a numeric sensor whose readings arrive late, stored at each reading's hour (§5). |
| core → | `reply` | `id`, `error`? | The answer to the messages above, and to `store`. |
| → core | `set_waiting`, `set_unmodeled`, `set_networks` | `waiting` / `unmodeled` / `networks` (lists) | Devices waiting to be added, what it found but doesn't model, the networks it sees (§6.6–§6.8). Each replaces the last. Not answered. |
| → core | `suggest_layout` | `floors`?, `areas`? (lists) | Floors and rooms it proposes (§6.9). Replaces the last proposal; both empty withdraws it. Not answered. |

**Calls and actions**

| Direction | `type` | Fields | Meaning |
|---|---|---|---|
| core → | `service_call` | `id`, `call`: `ServiceCall` | Do something (§7). |
| → core | `service_result` | `id`, `error`?: `{code, message}` | Done, or why not (§7.3). |
| → core | `set_available_actions` | `actions` | The extension's own buttons on its card. |
| → core | `set_action_open` | `action_id`, `closes_in_ms`? | A timed action is open (for this long), or closed. |
| core → | `action_call` | `id`, `action_id`, `stop`?, `way`?, `fields`? | Someone pressed one of its actions. |
| core → | `unpair_device` | `id`, `unique_id`, `force`? | Take a device off the network. Only to a protocol whose manifest says `unpairs`. |
| core → | `removing` | `id` | It's about to be removed: undo what only it can undo outside Irori. Only to a protocol whose manifest says `tidies_up` (§5.6). |
| → core | `action_result` | `id`, `error`? | The answer to `action_call`, `unpair_device` and `removing`. |
| core → | `camera_picture` | `id`, `unique_id` | A page wants a picture from this camera. |
| → core | `picture_result` | `id`, `picture`?: `{content_type, data}` (base64), `error`? | The picture, or why there's none. |
| core → | `past_history` | `id`, `unique_id`, `since`, `until`, `hourly`? | An entity's history from before Irori recorded it (§5.7). Only to a protocol whose manifest says `history`. |
| → core | `past_history_result` | `id`, `changes`?, `hours`?, `error`? | What the bridged system kept for that stretch, oldest first. |

**Live video and talk** (§5.3, §5.4; not answered: `stream` ties each one to its stream)

| Direction | `type` | Fields | Meaning |
|---|---|---|---|
| core → | `live_start` | `stream`, `unique_id`, `quality`, `accepts`? | Start sending this camera's video at `low` or `high`, in a format the page plays. |
| core → | `live_stop` | `stream` | Nobody is watching any more. |
| → core | `live_init` | `stream`, `mime`, `data` (base64) | The stream's MIME type and its fMP4 header. |
| → core | `live_fragment` | `stream`, `data` (base64), `key`? | One piece of video; `key` when a viewer can start from it. |
| → core | `live_end` | `stream`, `error`? | The stream ended, or why it couldn't go on. |
| core → | `talk_start` | `stream`, `unique_id` | Someone wants to speak through this camera. |
| core → | `talk_audio` | `stream`, `data` (base64 16-bit PCM, 8 kHz, mono) | Sound to play, at most 4 KB. |
| core → | `talk_stop` | `stream` | They let go. |
| → core | `talk_ready` | `stream` | The camera is listening. |
| → core | `talk_end` | `stream`, `error`? | The talk ended, or why. |

**Storage** (`extension_kv`, kept across restarts and updates)

| Direction | `type` | Fields | Meaning |
|---|---|---|---|
| → core | `load` | `id`, `key` | Read a value. |
| core → | `loaded` | `id`, `value`?, `error`? | The value, absent if none. |
| → core | `store` | `id`, `key`, `value`? | Write a value. No `value` deletes it. Answered with `reply`. |

**Automation engines** (each needs an API scope; answered with `answer`;
[automations.md](automations.md) §B2)

| Direction | `type` | Fields | Meaning |
|---|---|---|---|
| → core | `get_registry`, `get_states` | `id` | Every entity; every entity's current state. |
| → core | `get_history` | `id`, `entities`, `since` | Recent changes, oldest first. |
| → core | `get_reach` | `id`, `user` | What a person can see and do now. |
| → core | `subscribe` | `id`, `states`?, `registry`? | Start receiving the two messages below. |
| → core | `call_service` | `id`, `entity_id`, `command`, `data`?, `run_id`, `parent_id`? | Ask an entity to do something, as a run of the engine. |
| → core | `ask_extension` | `id`, `extension`, `method`, `params`? | Ask another extension something it answers this one (§5.5). No scope: the one asked names this extension in `answers`. |
| → core | `note` | `action`, `target`, `detail` | Something the engine did, for the activity log. Not answered. |
| core → | `answer` | `id`, `value`?, `error`? | The answer to the operations above. |
| core → | `state_changed` | `entity_id`, `old_state`?, `new_state` | A state changed (after `subscribe` with `states`). |
| core → | `registry_changed` | `missed`? | Something was added, changed or removed (after `subscribe` with `registry`). Ask again. With `missed`, the engine fell behind and wasn't sent that many events: read the states again too. |

**The extension's page**

| Direction | `type` | Fields | Meaning |
|---|---|---|---|
| core → | `app_request` | `id`, `method`, `params`, `caller`?: `{user?, owner}`, `from`? | The extension's page asked it something; with `from`, another extension did (§5.5). |
| → core | `app_answer` | `id`, `value`?, `error`? | Its answer, to its page or to the extension that asked (§5.5). The engine library sends an answer that would be longer than a line can be (Framing) as an `error` saying it was too large, so the core doesn't end the engine for it. |

`?` marks a field that may be left out. A test in `crates/irori-protocol/tests/wire.rs` fails
when a message type is in the code but missing from these tables.

The core starts a package that has `run` and supervises it like a built-in (§3). A package
with `inbound = true` is not started. Its program connects to `GET /api/extension` with the
token made for it. Each text frame is one `FromExt` or `ToExt`, the same JSON a child process
writes as a line (`docs/specs/api.md` §6). There is no stderr pipe.
Built-in and external protocols must be indistinguishable from the UI.

## 11. Not in this spec (on purpose)

| Topic | Where it's decided |
|---|---|
| Where settings live, and hot reload | [config.md](config.md) |
| Settings that aren't secret (`extensions/<id>.toml`) | [config.md](config.md) §7, when a protocol needs one |
| How people call services, including `toggle` and `brightness_pct` | [api.md](api.md) and [rules.md](rules.md) |
| Message envelope, transport, and tokens for external protocols | [api.md](api.md) §2 and §6 |
| Entity kinds beyond v1 (cover, button, select, …) | Additive changes to [entities.md](entities.md) §4.4, as protocols need them |
| Discovery (mDNS, HA MQTT Discovery) | Inside each protocol; the contract only sees the resulting descriptions |

## 12. Changes from the roadmap draft

ROADMAP M0.6 sketched a trait with `setup`, `run(&mut self)`, and `handle_service(&self)`. This
spec changes that:

- **Service calls arrive through the context**, not a separate trait method. With `run` holding
  `&mut self` for as long as the protocol runs, `handle_service(&self)` couldn't be called at
  the same time without every protocol adding locks. One message loop is simpler, and it's
  exactly how external protocols work.
- **`setup` is folded into `run`.** The core checks settings before starting; a restart simply
  calls `run` again.
- **Protocols use `unique_id`s; the core assigns ids.** So users can rename entities without
  the protocol knowing, and a restarted protocol maps back to the same entries.
- **The manifest is the TOML file**, embedded with `include_str!`, instead of a `manifest()`
  method, so built-in and external extensions share one format.
- **Operations are named** (`describe`, `report`, `set availability`) and have typed payloads
  with schemas and golden examples.

## 13. Open questions

1. **Custom services and events.** ESPHome devices have buttons and can fire events; cloud APIs
   have actions like "reboot". Options: new entity kinds (`button`, `event`, already next in
   [entities.md](entities.md) §4.4), or custom services under the protocol's id
   (`esphome.reboot`). Decide with the ESPHome protocol, before rules (M0.3) need them.
2. **Optimistic state.** For devices that can't report back (some IR or 433 MHz ones), should the
   protocol report the requested state, flagged as assumed? Decide when the first such
   device appears.
3. **Native toggle.** Some devices toggle atomically; resolving toggle in the core can race with
   a physical button press. Pass `toggle` through when an entity declares it supports it?
4. **Unsupported entities.** When a device has entities of kinds Irori doesn't have yet, should
   the protocol only mention them in its health, or describe them so the Devices page can list
   "not supported yet"? The second makes gaps visible, which matters while testing in real homes.
