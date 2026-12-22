# Spec: the public API

Status: **shipped** (ROADMAP C16, C17).

This is the door for a program that is not Irori's own page. The page signs in with a
session cookie (`docs/specs/config.md` §3.10). A script, a wall tablet, or an extension
that dials in uses a token. The CLI (`docs/specs/cli.md`) does both: `irori login` keeps
the page's session, and `--token` is a program token.

Home Assistant's API is the reference for the shape: an HTTP API plus a websocket, and a
long-lived token sent as `Authorization: Bearer`. Irori keeps the parts that make a
program easy to write and leaves the rest out.

- Commands are HTTP. The websocket only pushes changes. There is no second copy of every
  call on the socket.
- A token carries scopes. It is not a copy of its owner, and it is not held to its owner's
  rooms: only an owner makes one, and an owner has the whole home (`access.md` §5).
- A token cannot mint tokens, add people, install extensions, or restart Irori. That stays
  on the page, with the owner's session. It does not send a command to an `update` entity
  either: that installs software (`access.md` §2.1).
- There is one token, shown once. There is no refresh-token exchange.

---

## 1. Who is calling

| Caller | Credential | May |
|---|---|---|
| The page | Session cookie, and `x-irori-ui: 1` on every change | Whatever that person's role allows (C14), and of the home only the rooms they have (`access.md` §1). A person with only some rooms is answered as if the rest of the home were not there: it is missing from every list, `404` by its id, and the addresses that describe the home as a whole are `403` |
| Irori's CLI, signed in | The same session cookie, and `x-irori-ui: 1` on every change | Whatever that person's role allows. It is Irori's own program, so it sends the header the page sends |
| A program | `Authorization: Bearer <secret>` | The scopes on its token |
| An extension that dials in | A token made for that extension, on `/api/extension` | Speak the extension protocol (§6) |

A request that sends a bearer token is that token, even if a cookie is on it too. The page
does not send a bearer token. Only `Bearer`, or a header with no scheme, is a token. Another
scheme, such as `Basic` from a reverse proxy, is ignored and the cookie is used. A bad
bearer token is still refused: it does not fall through to the cookie.

A bearer token does not need `x-irori-ui`. That header exists so a website cannot use the
browser's cookie. A token is a secret the program was given. The CLI does not send the
header with a token, and a token that tries to change how the home is set up gets the
same refusal the page's API already returns.

### 1.1 A home with no owner: the setup code

Until the home's owner has a password, it trusts whoever sets it up, and only them. When Irori
starts with no owner it makes a setup code (`XXXX-XXXX-XXXX`, twelve letters and digits), prints
it to its terminal and its log, and keeps it in `<data>/setup.code`, readable by Irori's own user
only. It is the same code from one start to the next until the owner is set up, and then it is
deleted. Taking the owner's password out of the files makes a new one.

While there is no owner, every address under `/api/` needs the code except `GET /api/health`,
`GET /api/session` and `POST /api/setup/code`. That is reads as much as changes, and the live
socket. Without it the answer is `401` and says where the code is. It is sent either way:

| Who | How |
|---|---|
| The page | Asks for it on the welcome's first step and sends it to `POST /api/setup/code` (`{ "code": "…" }`). The right code is answered `204` with an `irori_setup` cookie (`HttpOnly`, `SameSite=Strict`, `Secure` with `--tls`, a day long) that carries it from then on; a wrong one is `403`. `GET /api/session` says `"code": true` while this browser has yet to give it |
| Irori's CLI | `x-irori-setup-code: <code>`. Without `--url` it reads `setup.code` next to the `cli.url` it uses; `--setup-code` (`IRORI_SETUP_CODE`) gives it for a server elsewhere. A file's code is never sent to a `--url` |
| A program | `x-irori-setup-code: <code>` |

A change sent with the cookie also needs `x-irori-ui: 1`, the setup addresses included, as a
locked home asks of every change: cookies ignore ports, so the browser would send it to this server from another page on
the same machine too. A program sending the header doesn't. Wrong codes are counted per machine
like wrong passwords: after five, `POST /api/setup/code` answers `429` for half a minute, and the
tries made while waiting aren't written in the activity log.

A code Irori finds as it starts that it can't have made for this home is replaced with a new one:
one in a data folder that had no database yet, or one other users could read.

Over plain http on the network the code and its cookie travel unencrypted until the owner is set
up. Set the owner up straight away, or serve with `--tls`. The welcome shows the address it was
opened at and asks for the code only there: a look-alike page at another address can ask for it
too, so the address is the thing to check.

A bearer token and an extension's own token are secrets of their own and don't need it. When
somebody has a password but no owner does (the owner's was taken out of the files), the home asks
who is there as usual, and only the setup addresses (`/api/setup`, `/api/setup/backup/…`) need
the code.

The code is there because a home with no owner is the owner's to whoever reaches it, and a web
page open in the browser of the person installing it can reach it too: by DNS rebinding it gets
the browser to treat this server as the page's own site, which no `Origin` or header check can
tell apart. The page can't read the code, which is only where Irori was started.

The API is not open to other websites. There is no CORS header on `/api/…`. A program calls
Irori directly. A page on another origin cannot.

Errors are `{ "error": "…" }` with an HTTP status. The sentence says what was wrong.

## 2. Tokens

An owner creates a token on the page (`POST /api/tokens`). The response carries the secret
once. Irori keeps the SHA-256 of it, the same way it keeps a session, and cannot show it
again.

```json
{ "name": "Kitchen tablet", "scopes": ["states:read", "services:call"], "areas": ["kitchen"] }
```

`name` is what the person types. The id is a slug of it (`kitchen_tablet`). Two tokens
cannot share an id. `areas` is optional: left out, the token has the whole home within its
scopes; given as a list of area ids, it sees and controls only what is in those rooms
(`docs/specs/access.md` §5). An empty list (`[]`) sees nothing. Extension tokens cannot set
`areas`.

A token belongs to the person who created it. It works while that person still has a
password, or while the home has no passwords yet. Removing the person, or setting the home
up again through the welcome, revokes their tokens. Changing a password does not: a token
is its own secret, and is revoked by deleting it.

The secret is `irori_` and 64 hex characters from 32 random bytes. A home holds at most 32
tokens.

`GET /api/tokens` lists them without secrets. `DELETE /api/tokens/<id>` revokes one. Both
are for an owner on the page. A token cannot call them.

### 2.1 Scopes

The same names an extension declares (`docs/specs/extensions.md`). A token lists the ones
it needs and no others.

| Scope | Allows |
|---|---|
| `registry:read` | `GET /api/devices`, `/api/entities`, `/api/areas`, `/api/floors`, `/api/floorplan`, `/api/extensions`, `/api/helpers`, `/api/apps` |
| `states:read` | `GET /api/states`, `GET /api/entities/<entity_id>/picture` |
| `registry:read` and `states:read` | `GET /api/home` (the whole picture) |
| `history:read` | `GET /api/history/<entity_id>` (a button's or scene's presses too, [entities.md](entities.md) §5.3), `GET /api/history/<entity_id>/summary?since=<RFC3339>` |
| `services:call` | `POST /api/command` |
| `events:read`, with the two reads above | `GET /api/ws` |

Anything else — users, extensions, the floorplan's edits, restart, the assistant, tokens, the
activity log (`GET /api/audit`) — answers `403` to a token. The message names the limit: `this token does not include
states:read`, or `a token cannot change the home's configuration`.

A service call made with a token is recorded as `origin.type = "api"` and that token's id
(`docs/specs/entities.md` §6). A call from the page stays `user`.

## 3. HTTP

`/api/dev/…` is gone. The same paths live at `/api/…`, with the same methods and bodies.
`/api/health`, `/api/session`, and `/api/setup` were already there.

`GET /api/health` is open: anyone who can reach the port may ask it. Besides the version, the
uptime, the boot id and the database's state, it counts what Irori lost by falling behind since
this start: `history.dropped_changes` (state changes the recorder couldn't save) and
`history.missed_events` (the home's events that never reached the recorder). `fell_behind`, absent
when nothing was lost in the last day, lists the spells in which something was, oldest first:
`{ "lost", "from", "to", "count" }`, with `lost` one of `history` (changes that aren't in
history), `automations` (events an automation engine wasn't sent, so a flow may not have run) or
`reports` (state reports an extension sent faster than the core took them in). Losses within a
minute of each other are one spell, and the newest 20 of each kind are kept, in memory: a restart
forgets them. Only counts and times are said, never which entities. Settings shows them as a
notice beside the System row (issue #97).

`GET /api/home` is the picture the page shows: devices, entities, states, extensions,
areas, floors, held devices, the floorplan when one has been drawn, and `installs`: the updates
waiting their turn to install, each with its `entity_id` and how many are `ahead` of it.

For the owner it also has `gone`, left out while it's empty: the devices their own extension said
were gone without anyone removing them, kept with their names, rooms and history
([config.md](config.md) §3.2). Each is `{ "id", "name", "protocol", "removed", "expires",
"entities" }`: when it went, when it is forgotten unless it comes back first, and how many
entities it had. `DELETE /api/devices/<id>` on one of them forgets it for good now.

`POST /api/devices/add` is `{ "protocol": "<extension id>" }`, for an owner: it adds every device
that extension has found and is holding (the `held` list; "Add all"), or, with
`"devices": ["<device id>", …]`, only those of them ("Add selected"; an id that isn't among that
extension's held devices is passed over), as `PATCH /api/devices/<id>
{ "added": true }` would one at a time, in a single edit of `devices.toml`
([config.md](config.md) §3.2). The devices join the home a few hundred events' worth at a time,
each step waiting for the listeners on the event stream to catch up, so none of them (the history,
the websocket, an automation engine) falls far enough behind to miss events. A listener that has
stopped reading altogether is waited for once, for half a second; the remaining steps then go a
short pause apart instead of waiting on it. That listener misses events, as it would anyway; the
ones that are reading still miss none. The answer comes once all of them have
joined. The answer is `{ "added": <how many> }`. With `"entities": ["<unique id>", …]` only the
held devices that would bring any of those entities (by the extension's own `unique_id`s) are
added: what an extension's page asks for when something it brings over uses them
([automations.md](automations.md) §B4). With `"preview": true` nothing is added, and the answer
names what would be: `{ "added": 0, "would_add": [{ "id", "name" }, …] }`. Devices of other
extensions are left as they are. An extension that holds nothing answers `{ "added": 0 }` and
writes nothing; one that isn't installed is `404`. It is written in the activity log as
`devices_added`, with the extension as its target and the count as its detail.

A device that another extension already reaches ([protocols.md](protocols.md) §6.1) is not in
`held` and is never added this way. In `devices`, the device it copies carries `also_through`,
the extensions that reach it too, and a copy that was added before its twin was found carries
`duplicate_of`. Both are left out when they don't apply, so a home where no extension names
connections is served exactly as before.

`GET /api/devices/<id>/handover`, for an owner, says what handing that device over to the other
way of reaching it would do ([config.md](config.md) §3.11). It changes nothing: cancelling is not
sending. It answers for a copy that is in the home with its twin (`duplicate_of`), handing over to
the twin, and for a device another one was handed over to, handing back; otherwise `404`. The
answer is `{ "from": side, "to": side, "back", "name", "area"?, "entities": [{ "from", "to",
"name", "to_name" }], "left_behind": [{ "id", "name" }], "automations": [uses], "helpers": [uses],
"blocked"? }`, where a side is `{ "id", "name", "through" }` (`through`: the extension's name) and
`uses` is `{ "id", "name", "entities" }`.

Entities are paired one to one, never by guessing. A pair must be the same kind and the same class
(a temperature with a temperature, or neither with a class), with readings of the same type
(number or text) in the same unit. The same standing (a diagnostic with a diagnostic) settles it
first, and the same name where several are still alike. Any left unpaired are in `left_behind`.

`blocked` says why it can't be done now, in words for the page:

- the device being handed over to can't be reached: its extension isn't running, or, handing over,
  an entity that would stand for one of this device's is unavailable;
- an automation, a helper or a door or window on the floorplan names an entity in `left_behind`;
- the Automations extension is installed but can't be asked which automations name the device;
- handing over, an automation would have an error once rewritten that it doesn't have now
  (`flows.validate`).

`POST /api/devices/<id>/handover` with `{ "to": "<device id>" }` does it, answering with the plan
it carried out. `to` must be the device the plan names, or nothing is done (`409`); a blocked
plan is `409` with the reason. One handover is carried out at a time. Handing back, the device
handed back to is first added back to the home. Then the automations are rewritten, through the
Automations extension (`flows.get` and `flows.save`, so each is a new version of the flow that can
be restored), then the helpers in `extensions/helpers.toml`, then the home in one edit of the
config files. An automation the extension refuses stops it there with `502`, naming the
automations already changed; trying again picks up where it stopped. An automation edited by
someone else between its rewrite being read and saved loses that edit; the earlier version can be
restored. Every whole mention of an entity is rewritten, in fields and in
expressions (`num('sensor.x')`), never part of a longer id. Nothing is sent to either extension's
devices or to what is behind a bridge: Home Assistant is never written to. It is written in the
activity log as `device_handed_over`, with the device as its target and the one it went to as its
detail.

An extension that proposes floors and rooms ([protocols.md](protocols.md) §6.9) carries them in
`GET /api/home` as `suggested_layout`: `{ "floors"?: [{ "name", "level"? }], "areas"?: [{ "name",
"floor"? }] }`, holding only the ones the home doesn't have by those names (trimmed, ignoring
case). Like the rest of `extensions`, it is shown only to someone who sees the whole home, and
only the owner can accept it. It is left out when there's nothing to bring over, so a home whose
extensions propose nothing reads as it always did.

`POST /api/extensions/<id>/layout`, with the `suggested_layout` the owner was shown as its body, is
the owner accepting it. Only what is both in that body and still proposed counts (the same floor at
the same level, the same room on the same floor), so an extension that changes its proposal after
the page drew it can't add to what the owner agreed to. It makes those missing
floors, then those missing rooms, each on the floor it was proposed on, in one edit of `areas.toml`
([config.md](config.md) §5), and answers `{ "floors": [Floor…], "areas": [Area…] }` with what it
made. A floor or room that's there already is left exactly as it is. With nothing missing it
answers both lists empty and writes nothing; an extension that isn't installed is `404`. Devices
whose `suggested_area` names a new room land in it at once. It is written in the activity log as
`layout_brought_over`, with the extension as its target and what was made ("2 rooms, 1 floor") as
its detail.

`GET /api/network` is every running protocol's network map ([protocols.md](protocols.md) §6.8):
`{ "networks": [{ "extension", "name"?, "detail"?, "scanned_at"?, "nodes", "links" }…] }`, by
extension id. A person with only some rooms gets `403` (`docs/specs/access.md` §2.3), and so does
a token.

`POST /api/command` is `{ "entity_id", "command", "data"? }`. `command` is one of the
entity's actions (`turn_on`) or `toggle`. The response is the entity's state once the
protocol has confirmed, or an error.

`GET /api/entities/<entity_id>/picture` is what a camera sees now, as its protocol sends it
([protocols.md](protocols.md) §5.2): the image itself, `Cache-Control: no-store`, and a
`Content-Security-Policy` that lets nothing in it run, since a picture may be an SVG. `404` for
anything that isn't a camera, `504` when the camera didn't answer within 5 seconds, `502` with
the protocol's reason when it had no picture to give.

`GET /api/entities/<entity_id>/live?quality=low|high` is a camera's live video
([protocols.md](protocols.md) §5.3), as a WebSocket. It opens on the same terms as `/api/ws`
(a browser only from Irori's own page, closed when the sign-in that opened it ends) and for the
same people as the camera's picture. `404` for anything that isn't a camera they have, `409` for
one that can't be watched live in that quality, `400` for a quality that isn't one. Once open:

1. The page sends `{ "accepts": ["avc1", "mp4a"] }`: the codecs it can play.
2. The server sends `{ "playing": { "mime": "video/mp4; codecs=\"…\"" } }`, then the init
   segment and the video as binary frames, fragmented MP4 ready for Media Source Extensions.
3. When the stream stops it sends `{ "ended": { "reason": "…" } }` and closes. A page that falls
   behind skips ahead to a keyframe on its own; it never holds up anyone else.

A token needs `states:read`, as for a picture.

`GET /api/entities/<entity_id>/talk` talks through a camera's speaker
([protocols.md](protocols.md) §5.4), as a WebSocket, on the same terms as its live video. Talking
is a command, so it is for the people who may send the camera one, and it is written in the
activity log (`camera_talked`). `404` for anything that isn't a camera they have, `409` for one
without a speaker. Once open:

1. The server sends `"listening"` when the camera's speaker is open.
2. The page sends sound as binary frames: 16-bit little-endian PCM at 8 kHz, one channel, 20 ms
   (320 bytes) each. Frames sent before `listening` are dropped; a frame that is empty, over 4 KB
   or half a sample ends the talk.
3. When the talk ends (the page closes, 3 seconds of nothing, 10 minutes, the camera hung up) the
   server sends `{ "ended": { "reason": "…" } }` and closes. A talk that can't start, because
   someone else is talking through the camera or its extension isn't running, opens only to say
   that in `ended`: a browser isn't told why a socket was refused.

A token needs `services:call`, as for a command.

`GET /api/history/<entity_id>` is `{ "entity", "states", "by"?, "truncated"?, "gaps"? }`: the
last day's changes, oldest first, at most 2,000. When the day had more, the oldest are left out and
`truncated` is `true`, so a chart or a replay knows its start is missing. `gaps` lists where the
day has holes because Irori fell behind, `{ "from", "to", "count" }` oldest first: a change of this
entity the recorder couldn't save, or events the recorder's listener never got, which may have
been anyone's and so are a hole in every entity's day. Absent when there are none; kept since this
start. The device page hatches them on the chart and says them over the history. `by` maps the context of a
command (the `parent_id` of a state change that answered it) to who sent it, when the activity
log has the command: the owner and a person with the whole home are told the name, a person with
some rooms is told their own and "someone" for the rest (`docs/specs/access.md` §3.1).
`borrowed`, `{ "from", "until" }`, says the changes before `until` were read from the system the
entity's protocol bridges (`from` names the extension), for this answer only: Irori wasn't
recording the entity yet, and keeps no copy (`docs/specs/protocols.md` §5.7). The summary,
`{ "entity", "points", "borrowed"? }`, says the same of its hours. Both leave it out when every
change is Irori's own.

`GET /api/audit` is the activity log, for an owner (a token gets `403`):
`{ "entries": [AuditEntry…], "older"? }`, newest first. The query narrows it: `user` (an id; what
that person did and what programs made for them did), `action` (`command`, `sign_in`…), `outcome`
(`ok`, `denied`, `failed`), `since` (RFC 3339), `limit` (at most 1000, 200 if left out) and
`before` (a row's `id`; `older` is the one to ask with to read on). An `AuditEntry` is `id`, `at`,
`actor` (`{kind: person|token|extension|irori|nobody, …}` with the name as it was), `action`,
`target?`, `outcome`, `detail?`, `context_id?`, `client?`. A query it can't read is `422`.

`GET /api/apps` lists the extensions' pages: all of them for an owner, and for a regular user only
the pages that limit what they can do (`automations.md` §B1, `access.md` §4.1).
`POST /api/apps/<extension>/rpc` is a page's question to its engine (`automations.md` §B3). It is for
the page, not for a token. A regular user's question is answered only by such an extension,
as the person who asked, and is `404` for any other.

## 4. The websocket

`GET /api/ws` upgrades. The cookie or the bearer token is checked on the upgrade, the same
way as any other request. A rejected upgrade is a normal HTTP error. There is no
auth-required round trip after the socket opens, and the client sends nothing.

When the request carries `Origin`, that origin's host and port have to be this server's
`Host`. A page on another site is refused. A program that sends no `Origin` still connects.
The socket closes when the sign-in or the token that opened it ends.

Each text frame is one JSON object.

The first frame is the current picture:

```json
{ "type": "snapshot", "home": { } }
```

`home` is the body of `GET /api/home`.

After that, Irori pushes:

| Frame | When |
|---|---|
| `{ "type": "state", "entity_id", "state" }` | One entity's state changed. `state` is an `EntityState`. |
| `{ "type": "changed" }` | Anything else: a device or entity appeared or was renamed, a device was found and is waiting to be added, an extension's status, the place, or settings (areas, floors, the plan). Read `GET /api/home` again. |

A client that falls behind is sent a fresh `snapshot` instead of a gap. When the socket
closes, the client connects again and gets a snapshot.

The page uses this and does not poll the home. It still asks `/api/health` on a slow
cadence, because uptime and the boot id are not home events.

## 5. What the page tells an extension's page

The shell posts `{ "irori": 1, "event": "changed" }` to an extension's frame when the
picture changes (`docs/specs/automations.md` §B4). The frame reads the shell's current
registry and states through the bridge. It does not call `/api/…` itself.

## 6. An extension that dials in

A package Irori starts itself still speaks newline JSON on stdin and stdout
(`docs/specs/protocols.md` §10). An extension that runs somewhere else dials in.

Its manifest says `inbound = true` and has no `run` command. Irori does not start a
process. It waits, and the Extensions page says so.

```toml
[extension]
id = "zwave"
name = "Z-Wave"
version = "0.1.0"
irori = ">=0.1.0"
inbound = true

[[contributes.protocol]]
iot_class = "local_push"
entity_kinds = ["switch", "sensor"]
```

The owner creates a token for it, after the package is installed:

```json
{ "name": "Z-Wave", "extension": "zwave" }
```

No scopes. This token cannot call the HTTP API. It only opens `GET /api/extension`.

Each text frame is one JSON message, the same `FromExt` and `ToExt` a child process
writes as a line. Irori sends `hello` first, with the extension's settings, then the
service calls and the rest. The extension sends `describe_device`, `state_report`, and
the other messages a protocol already sends. One connection at a time. A second is
refused while the first is open. Irori pings the connection. If nothing comes back, or a
frame isn't one of those messages, the link is dropped. When it drops, Irori waits for it
to connect again. That wait is not a failure of the extension.

The extension's declared API scopes are still enforced on the engine operations it sends
(`docs/specs/automations.md` §B2). The token is who it is, not an extra set of scopes.

An inbound extension has no stderr pipe, so its log window stays empty. What it's doing
comes from the protocol messages it sends, and from the status Irori shows while it waits.
There is no log message on this socket.

## 7. Not in this spec

| Topic | Where |
|---|---|
| Per-area permissions, an audit log | `docs/specs/access.md` (C28), for people and access tokens |
| Signing extension packages | C26 |
| CORS, refresh tokens, a command channel on the websocket | Left out on purpose (§1) |
