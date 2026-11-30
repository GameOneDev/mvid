# Protocol

The source of truth is the `mvid-proto` crate. This document explains it.
If the two disagree, the code wins. Please file a bug.

Contents:

1. [Plugin data (peer ↔ peer, peer ↔ bridge)](#1-plugin-data)
2. [Framing and chunking](#2-framing-and-chunking)
3. [Reliability](#3-reliability)
4. [Pacing](#pacing)
5. [IPC between plugin and app](#5-ipc-plugin--app)
6. [Launching the app](#6-launching-the-app)
7. [Tokens and sealing](#7-tokens-and-sealing)
8. [Trust model](#trust-model)
9. [LiveKit naming](#9-livekit-naming)
10. [P2P relaying](#10-p2p-relaying)

---

## 1. Plugin data

mvid uses Mumble's plugin-data channel: `sendData` in the plugin API, which is
the `PluginDataTransmission` TCP message (type 26). These constraints come
from Mumble and Murmur and cannot be changed:

| Constraint | Value |
|---|---|
| Payload per message | ≤ 1000 bytes (`MUMBLE_MAX_DATA_LENGTH`) |
| `dataID` length | ≤ 100 bytes |
| Server rate limit | per client, shared by all of its plugins. Murmur defaults are 4 msg/s, burst 15 (`pluginmessagelimit` / `pluginmessageburst`). One message to N receivers costs one token. |
| Over the limit | dropped **silently**. The sender still gets OK. |
| Reach | any online session in any channel, with no ACL check. Murmur stamps `senderSession`. |
| Visibility | delivered to every *enabled* plugin on the receiving client |
| Requires | Murmur ≥ 1.4, plugin enabled by the user |

Every mvid message uses a `dataID` with the prefix `mvid/`. Messages with any
other prefix are ignored.

| dataID | Signals (`t` tag) | Sent by → to | Consumed by |
|---|---|---|---|
| `mvid/hello` | `hello {v, caps, reply, app}` | plugin → channel members (probe, `reply: false`), then reply to the sender (`reply: true`) | plugin; the bridge answers a probe with `bridge-hello` |
| `mvid/state` | `state {seq, screen, camera, screen_audio}` (`screen_audio` optional, default false: the screen share carries computer audio) | plugin → channel members | plugin (mirrored to the app as `PeerInfo`) |
| `mvid/ack` | `ack {ids}` | transport → sender of a reliable message (never sent by the bridge) | transport |
| `mvid/sig` | `watch {sid, kind}`, `unwatch {sid}`, `offer {sid, kind, sdp}`, `answer {sid, sdp}`, `reject {sid, reason}`, `bye {sid}` | app ↔ app, relayed by the plugins | app |
| `mvid/bridge-hello` | `bhello {v, url}` | bridge → users: on bridge sync, to joiners, in answer to `hello` probes, and periodically | app (the plugin forwards it unchecked with `from_hash`, and caches the latest one per sender for an app that connects later; the app decides trust) |
| `mvid/tok-req` | `treq {req, pk}` | app → bridge | bridge |
| `mvid/tok` | `tok {req, url, room, identity, sealed, exp}`, `terr {req, reason}` | bridge → app | app |

Field notes:

- **`caps`** is `{p2p, sfu, codecs[]}`, with codecs in lowercase (`vp8`, `vp9`,
  `av1`, `h264`).
- **`kind`** is `screen` or `camera`.
- **`reason`** is one of `not_sharing`, `too_many_viewers`, `no_app`,
  `wrong_channel`, `other`.
- **`sid`** is a 64-bit session id chosen by the viewer. It names one P2P
  PeerConnection.
- **`seq`** increases monotonically per sender. A receiver drops states older
  than the last one it saw.
- **`v`** is `PROTOCOL_VERSION`, currently 1.
- **Delivery mode.** By default these signals are sent reliably: `watch`,
  `unwatch`, `offer`, `answer`, `reject`, `bye`, `state`. `hello` and the
  bridge messages are best-effort, because the bridge re-announces and the app
  retries token requests. Exception: the `reject{no_app}` a plugin sends on
  its own when a `watch` arrives while no app is connected is best-effort and
  rate-limited (one per sender per 2 s), because anyone can send `watch`.
- **Bridges.** A bridge never answers `hello` and never ACKs. A plugin that
  received a `bridge-hello` from a session stops probing it until the
  session leaves, the connection ends, or the session shows up with another
  certificate hash.

## 2. Framing and chunking

A `Signal` is serialized as CBOR (`ciborium`, the same serde shape as the JSON
form with a `t` tag), then compressed with raw deflate at the best level. The
result is split into chunks. Each chunk is one Mumble plugin message:

```
byte 0     version   = 1 (FRAME_VERSION)
byte 1     flags     bit 0 = NEED_ACK; other bits reserved (0)
bytes 2-5  msg_id    u32 big-endian, unique per sender (wrapping, never 0)
byte 6     idx       0-based chunk index
byte 7     total     number of chunks, 1..=16
bytes 8..  data      ≤ 960 bytes
```

- **Size limits.** Header plus data is at most 968 bytes, under Mumble's
  1000-byte cap. A message holds at most 16 × 960 B ≈ 15 KB compressed.
  Decompressed input over 64 KiB is rejected, which guards against deflate
  bombs.
- **Reassembly.** Chunks are reassembled per `(sender session, msg_id)`.
  - Duplicates and reordering are tolerated.
  - A partial message is dropped 10 s after its first chunk.
  - At most 64 partial messages are kept per sender.
- **Typical sizes.** A complete non-trickle SDP offer compresses to about
  2–3 chunks. `hello`, `state`, `ack` and `bye` fit in one.

## 3. Reliability

`mvid_proto::transport::Transport` is a sans-IO state machine. The plugin
drives it, and so does the bridge for its own messages.

- **ACKs.** A reliable message has `NEED_ACK` set on all its chunks.
  - When the receiver has reassembled it, it queues an `ack {ids}` to the
    sender, batching up to 64 ids per peer.
  - It ACKs duplicates again, because the earlier ACK may have been lost.
  - ACKs are sent ahead of other queued traffic.
- **Retransmit.** The timer starts when the **last** chunk actually leaves the
  pacer. It starts at 1.5 s and doubles each time, for up to 4 retransmits.
  Retransmits go only to receivers that have not ACKed yet. When it gives up,
  the transport emits `Failed {msg_id, receivers}`, which reaches the app as
  `send_failed`.
- **Dedupe.** Delivered `(sender, msg_id)` pairs are remembered for 120 s.
  Senders seed `msg_id` from the clock, so ids from a previous run do not
  collide.
- **Peers.** Reliable messages go only to peers that answered `hello`, since a
  plugin-less client (or a bridge) never ACKs. The bridge clears `NEED_ACK`
  on everything it receives and sends nothing reliably. On `UserRemove` the transport forgets the
  peer: pending deliveries to that peer are treated as done, and queued
  packets to it are dropped. On disconnect it resets everything except the id
  counter.

## Pacing

Murmur drops over-limit messages silently, so the sender has to limit itself.
The transport uses a token bucket (`mvid_proto::pacer`):

| | Rate | Burst |
|---|---|---|
| Start, and maximum | 2 msg/s | 8 |
| Floor | 0.8 msg/s | 1 |

- **Backing off.** Every retransmit counts as a loss and halves both rate and
  burst, down to the floor.
- **Recovering.** After 20 reliable messages are ACKed without a retransmit,
  the rate goes up ×1.5 and the burst +1, up to the maximum.
- **Starting.** The bucket starts half full, so a reconnect cannot burst.
- **Cost.** One wire packet costs one token, however many receivers it has.
  Broadcasts such as `hello`, `state` and `bridge-hello` are therefore sent as
  one packet to many receivers.

This keeps mvid working when an admin lowers the limit to 1 msg/s, burst 1. A
P2P negotiation (`watch` + 3-chunk `offer` + 3-chunk `answer` + ACKs) then
takes about 30 s instead of under one second: the pacer starts at 2 msg/s,
loses chunks to Murmur's silent drops, and only reaches the floor after
several retransmits.

## 5. IPC (plugin ↔ app)

- **Transport.** A local socket from the `interprocess` crate: a Unix domain
  socket on macOS and Linux, a named pipe on Windows.
- **Socket name.** `mvid_proto::launch::ipc_socket_name(user, instance)`:
  `mvid-plugin-<user>.sock`, plus `-<n>` for extra instances under `mumble
  --multiple`.
- **Who listens.** The plugin listens and the app connects. Only one app
  connection is active at a time. A newly authenticated connection replaces
  the old one.
- **Framing.** UTF-8 JSON, one object per line, terminated by `\n`. A line may
  be at most 256 KiB. `IPC_VERSION = 1`. Messages are tagged with `"type"`.

**Handshake:**

1. The app sends `hello {ipc_version, token, app_version, caps}`. `token` is
   the random secret from the launch args, URL or discovery file. If the token
   is wrong, or no `hello` arrives within the auth timeout, the plugin closes
   the connection. On Unix both sides first check that the peer runs as the
   same OS user (socket peer credentials).
2. The plugin sends `welcome {ipc_version, plugin_version, mumble_pid}`, then a snapshot:
   `server`, `channel` and `root_tag`, then the latest `bridge-hello` it
   received from each bridge (up to 16) as `signal` messages, with the
   `from_hash` read when each one arrived. `refresh` replays them too.
   If the token is right but the app's `ipc_version` differs, the plugin sends only `welcome` (with
   its own version) and closes the connection; the app then shows
   "incompatible" and stops reconnecting to that endpoint.

**Plugin → app:**

| type | Fields | Meaning |
|---|---|---|
| `welcome` | `ipc_version`, `plugin_version`, `mumble_pid` | Handshake accepted. `mumble_pid` (optional; absent from older plugins) is the PID of the Mumble process the plugin runs in, so screen-share audio can leave Mumble out |
| `server` | `connected`, `server_hash`, `local_session`, `local_name`, `local_hash` | Connection state. `connected` means synchronized. |
| `channel` | `channel_id`, `channel_name`, `users[PeerInfo]` | Our channel and everyone in it, including us |
| `root_tag` | `bridge_hash`, `status` (`read` / `unsynchronized` / `unknown`) | Result of reading the root description |
| `signal` | `from`, `from_hash`, `from_name`, `signal` | A signal for the app. `from_hash` is read when the message arrives and is used for trust. |
| `send_failed` | `msg_id`, `to[]` | A reliable send gave up for these receivers |
| `queued` | `req`, `msg_id` | Reply to `send`: accepted, with the transport message id |
| `send_rejected` | `req`, `reason` | Reply to `send`: refused, nothing was sent. `reason` is `plugin_owned_signal` (`hello` / `state` / `ack`), `not_connected` (no synchronized server connection), `no_receivers` (empty `to[]`, or only ourselves), or the transport's error text (for example an encoding error). |
| `shutdown` | | Mumble is exiting or the plugin was disabled |

`PeerInfo` is `{session, name, hash, capable, app, screen, camera, screen_audio, is_local}`
(`screen_audio` optional, default false).

**App → plugin:**

| type | Fields | Meaning |
|---|---|---|
| `hello` | `ipc_version`, `token`, `app_version`, `caps` | Must be the first message |
| `send` | `req`, `to[]`, `signal`, `reliable` | Send a signal as plugin data |
| `set_state` | `screen`, `camera`, `screen_audio` (optional) | What we publish. The plugin broadcasts `state` to capable members, and posts "you are sharing your screen." when the screen share starts. |
| `log` | `html` | Post a local line to Mumble's chat log. Mumble escapes markup in plugin lines, so the plugin strips the HTML to plain text (at most 8 KiB). |
| `refresh` | | Read the root description again and resend the snapshots |
| `bye` | | The app is quitting |

Every `send` is answered by exactly one `queued` or `send_rejected` with the
same `req`. A reliable message that was queued may later produce
`send_failed` (with the real `msg_id`). mvid-app fails the P2P session or
token request a `send_rejected` belongs to at once instead of waiting for its
timeout.

Example:

```json
{"type":"send","req":3,"to":[7],"signal":{"t":"watch","sid":5,"kind":"screen"},"reliable":true}
```

## 6. Launching the app

When the plugin is loaded (`mumble_init`), it binds the IPC socket and
generates one random token. That token is valid until the plugin is unloaded
or disabled. The plugin never puts it in the chat log: Mumble HTML-escapes
plugin log lines, so links are impossible, and the chat log is not private.
The app gets the endpoint and token in one of two ways:

- **Discovery file (normal case).** While the socket is bound, the plugin
  keeps one file per Mumble instance, `<socket name>.url`, whose first line
  is `mvid://open?ipc=<name>&token=<token>`
  (`crates/mvid-plugin/src/discovery.rs`). It is written atomically (temp
  file + rename) and removed when the plugin stops. The directory is:

  | OS | Directory |
  |---|---|
  | Linux / other Unix | `$XDG_RUNTIME_DIR/mvid/`, else `$HOME/.cache/mvid/run/` |
  | macOS | `$HOME/Library/Caches/mvid/run/` |
  | Windows | `%LOCALAPPDATA%\mvid\run\` |

  On Unix the plugin creates the directory `0700` and the file `0600`
  (`O_NOFOLLOW`, `O_EXCL`). The user starts the app by hand; started without
  a launch target, the app (`crates/mvid-app/src/discovery.rs`) scans the
  directory every 2 s (`MVID_DISCOVERY_DIR` overrides it, for tests). It
  refuses a directory that is not a real directory owned by the user with no
  group/other bits, and reads only regular `*.url` files that pass the same
  checks (opened with `O_NOFOLLOW`, re-checked on the open handle, at most
  4 KiB); hidden and `.tmp` files are skipped. It tries the newest file
  first. An endpoint that closes before `welcome` (a file left by a crash, a
  refused token) is skipped for 10 s and the next file is tried. When a
  discovered connection ends, the app scans again, so a restarted Mumble
  (new file, new token) is picked up.
- **Autostart.** Only if the user opted in, the plugin launches the app
  itself after server sync, if no app is connected,
  passing `--ipc` and `--token`. The opt-in is the marker file
  `<config dir>/mvid/autostart` written by the app's settings (config dir as
  `dirs::config_dir()`: `~/Library/Application Support`, `%APPDATA%`,
  `$XDG_CONFIG_HOME` or `~/.config`), read at every server sync;
  `MVID_AUTOSTART=1` / `=0` in Mumble's environment overrides it.
  `MVID_APP=<path>` overrides where it looks.
  If the app cannot be started, the plugin posts a plain-text install hint in
  the chat log once.

The plugin never launches the app because someone else started sharing; it
only posts a plain-text line.

```
mvid-app --ipc <socket name> --token <token> [--watch <session>:<screen|camera>]
mvid://open?ipc=<name>&token=<token>
mvid://watch?ipc=<name>&token=<token>&session=<n>&kind=screen|camera
```

- **Encoding.** URL query values are percent-encoded. A single `mvid://...`
  argument is accepted in place of the flags, which is how Windows and Linux
  URL handlers deliver it. The installers still register the `mvid://`
  scheme (and macOS delivers such URLs as Apple Events to a running app), but
  the plugin itself only uses the URL form inside the discovery file.
- **macOS.** With autostart, the plugin launches the app through
  LaunchServices, not by forking: `open -n -a <mvid.app> --args --ipc ...
  --token ...` when the bundle is in `/Applications` or `~/Applications`,
  otherwise `open -n -a mvid --args ...` (LaunchServices looks the app up by
  name). That makes mvid.app its own TCC-responsible process, with its own
  camera and screen-recording consent. Never an `mvid://` URL (LaunchServices
  would deliver it as an Apple Event, not in argv), and always `-n` (without
  it `open` only activates a running instance and drops `--args`).
- **Single instance.** An app started with a launch target takes the
  single-instance socket `mvid-app-for-<ipc name>` (same-user check on Unix).
  A second launch for the same plugin endpoint forwards its target (a fresh
  token after a Mumble restart) to the running app and exits, unless it was
  started with `--no-single-instance`. A second Mumble instance (socket
  `mvid-plugin-<user>-1.sock`, ...) gets its own app instance. An app started without a launch
  target (discovery) does not take that socket.

## 7. Tokens and sealing

Plugin data is visible to **every** plugin loaded on the receiving client.
A LiveKit JWT must never travel in clear.

1. For each request the app generates an ephemeral X25519 key pair and sends
   `treq {req, pk}`, where `pk` is the 32-byte public key.
2. The bridge looks up the requester by the session Murmur stamped on the
   message, never by anything in the payload. It finds the requester's
   current channel and checks policy: the channel must be in
   `allowed_channels` if that allow-list is configured (default: all
   channels), the user must have a client certificate unless `require_cert`
   is turned off (default on), and the session must stay within
   `token_requests_per_minute`.
   A refusal is `terr {req, reason}` with `reason` one of `unknown_session`,
   `bad_public_key`, `channel_not_allowed`, `cert_required`, `rate_limited`,
   `internal_error`. Repeated rate-limit violations and a full outbound queue
   (`busy`) get no reply; the client retries (up to 3 times, 3 s apart, when
   no reply arrives). mvid-app handles the reasons like this:
   - `rate_limited` (and `busy`, should a bridge ever send it): stay in SFU
     mode ("connecting") and ask again after 5 s, then 15 s, then 30 s; after
     that, fall back to P2P.
   - `cert_required`: tell the user to create a Mumble certificate
     (Certificate Wizard) and reconnect, fall back to P2P, and send no more
     token requests to that bridge until the server connection is reset.
   - anything else: "Video bridge refused: <reason>", fall back to P2P.

   Otherwise it mints the JWT:
   - room `mvid-<server_key>-ch<channel_id>`
   - identity `s<session>-<cert hash>`, or `s<session>-nocert` for a user
     without a certificate when `require_cert = false`
   - name: the Mumble user name
   - grants: `room_join`, `can_subscribe`, `can_publish` with
     `can_publish_sources: ["camera", "screen_share", "screen_share_audio"]`,
     `can_publish_data: false`
   - TTL `token_ttl_secs` from the bridge config (default 120 s, allowed
     10..=86400)
3. The bridge seals the JWT to `pk` with a libsodium-compatible sealed box
   (`crypto_box` crate: X25519 + XSalsa20-Poly1305) and replies with
   `tok {req, url, room, identity, sealed, exp}`.
4. The app opens the box with its secret key and joins. The key is thrown
   away afterwards.

## Trust model

Who may act as a bridge decides where your video goes, so the app accepts
`bridge-hello` and `tok` only from a trusted certificate hash. The hash is the
lowercase hex SHA-1 of the sender's full DER certificate. It is what Mumble's
`getUserHash` reports, and Mumble reads it at the moment the message arrives.
The message content never decides trust, and neither do session ids, because
sessions are reused. The plugin does not filter bridge messages: it forwards
them with `from_hash`, and the check below runs in mvid-app (`trust.rs`).

A bridge hash is trusted if any of these holds, checked in order:

1. **Root channel tag.** The root channel description contains
   `mvid:v1;h=<40 hex>` (`mvid_proto::tag`). HTML may surround it.
   - Mumble sends a description inline only if it is **shorter than 128 UTF-16
     units, HTML included**.
   - A longer description arrives only as a hash, and the plugin API returns
     `MUMBLE_EC_UNSYNCHRONIZED_BLOB` until the user's client fetches it, for
     example by hovering the root channel. The plugin reports that as
     `root_tag.status = unsynchronized` and checks again periodically.
   - The tag itself is 50 characters. Keep the whole root description short.
   - Only the server admin can edit the root description, so the tag means
     "the admin vouches for this bot".
2. **Per-server pin (TOFU).** If a bridge announces itself but there is no
   tag, mvid-app asks the user once: "Trust video bridge `<hash>` for this
   server?". A yes is stored under the server's `getServerHash` in
   `pinned_bridges` in the app config. A different hash on the same server
   triggers the prompt again.
3. **Config pin.** `trusted_bridges` in the app config lists hashes trusted on
   every server, for managed deployments.

The check runs again on **every** bridge message. If no bridge is trusted, or
the bridge stops responding, mvid falls back to P2P.

**What P2P exposes.** In P2P mode, peers learn each other's IP addresses
through ICE candidates. The app shows a one-time notice. Configure a TURN
server (`turn` in the app config) to hide your address behind the relay. The
SFU mode only exposes your address to the SFU.

## 9. LiveKit naming

`mvid_proto::identity`:

| What | Format | Example |
|---|---|---|
| Room | `mvid-<server_key>-ch<channel_id>`. The server key is alphanumerics only, at most 16 characters. | `mvid-ab12cd34ef56aa77-ch17` |
| Participant identity | `s<session>-<cert hash or "nocert">` | `s5-3f2a…` |
| Track sources | `camera`, `screen_share`, `screen_share_audio` | a bridge older than screen-share audio rejects the audio track (`NOT_ALLOWED`); the video is shared without it |

mvid-app maps participants back to Mumble users by the session in the
identity; the hash part is not checked.
mvid-bridge parses room names to check webhook events against its channel
mirror.

## 10. P2P relaying

`mvid_proto::relay`, design: `docs/design/p2p-relay.md`. In direct mode a
viewer that receives a stream can pass it on to further viewers (decode and
re-encode; encoded frames cannot be forwarded with livekit 0.12.1). The
viewers form a tree rooted at the sharer (the **origin**): at most
`p2p_max_viewers` direct viewers (depth 1), each relay serves at most its
`p2p_relay_capacity` children, and the depth is at most `MAX_DEPTH = 3`.

**No plugin change.** The plugin decodes every `Signal`, so a new variant
or field would not pass an unchanged plugin. Relay signalling uses two
carriers it forwards untouched:

1. **SDP capability attribute**, a session-level line (before the first
   `m=`) in every `offer` and `answer` SDP a relay-capable app creates:

   ```
   a=x-mvid-relay:1;cap=<n>[;depth=<d>]
   ```

   `cap` = how many viewers the sender can relay to (0 = speaks the
   protocol, relays to nobody; at most 1 while it shares a stream itself).
   `depth` (in a relay's offer only) = the depth the receiving viewer will
   have. Unknown `;key=value` parts are ignored. New apps strip the line
   before applying an SDP; libwebrtc ignores it (tested in
   `mvid-app/tests/p2p_relay_loopback.rs`), so old apps are unaffected.
2. **Tunnel**: `answer {sid: 0, sdp: "mvid-relay:1:" + JSON}`. Sid 0 is never
   a real session (sids are non-zero; `watch {sid: 0}` is rejected with
   `reject{other}`). New apps never answer a tunnel message; an old app
   answers it with one rate-limited `bye {sid: 0}`, which marks the sender
   as legacy. Tunnel messages therefore go only to peers known to speak
   relay (from the SDP attribute or an earlier tunnel message, remembered per
   certificate hash for the app's run), plus the **blind probe** below.

Tunnel messages (`RelayMsg`, JSON tag `r`; all well under one chunk):

| `r` | Message | Direction | Delivery |
|---|---|---|---|
| `w` | `Watch {sid, kind, cap, serving, height, avoid[]}` | viewer → origin: relay-aware watch request | reliable |
| `rd` | `Redirect {sid, kind, origin, via, depth}` | origin (or a full relay) → viewer: watch through `via` | best effort, rate-limited |
| `rw` | `RelayWatch {sid, origin, kind, depth, cap, serving, height}` | viewer → relay | reliable |
| `rr` | `RelayReject {sid, reason}` (`full`, `not_relaying`, `not_ready`, `loop`, `depth`) | relay → viewer | best effort, rate-limited |
| `st` | `Status {origin, kind, parent, depth, children, cap, height, up}` | viewer → origin and → its parent; `parent: null` = stopped | best effort (soft state: on change, at most every 2 s, refreshed every 45 s, expires after 120 s) |
| `pa` | `Path {origin, kind, path[]}` | parent → child: the parent's ancestry (origin … the parent's parent); the child appends the sender | reliable |

`serving` = children for this stream, `height` = depth of the sender's
subtree (0 = none), `avoid` = relays that failed or refused it. Received
lists are cut to 8 entries and numbers clamped to their limits.

**Flow.**

1. A viewer watches with a plain `watch` (origin's support unknown) or a
   relay `Watch` (known). With a free direct slot the origin answers with an
   `offer` as always (a relay `Watch` goes through the normal consent path).
2. A full origin answers a plain `watch` with `reject{too_many_viewers}`; a
   relay-capable viewer then sends **one blind relay `Watch`** with the same
   sid (at most one per origin per 60 s; also when its request got no
   answer at all for 8 s). A `bye{sid: 0}`, or 8 s of silence, marks the
   origin as legacy and the reject stands.
3. For a relay `Watch` the full origin picks a relay from its tree (lowest
   depth, then most free slots, then lowest session; never the requester,
   its descendants, `avoid`ed or `up: false` nodes; respecting
   `depth + 1 + height <= 3`), reserves a slot there for 20 s (one per
   requester) and sends `Redirect`. Redirects need no consent (no address is
   revealed). No candidate: `reject{too_many_viewers}`.
4. The viewer accepts a `Redirect` only from the origin for its pending sid
   (or from the relay it asked); `via` must be a channel member other than
   itself and the origin. It opens a new session with the relay and sends
   `RelayWatch`.
5. The relay serves it with an ordinary `offer`/`answer` session (own sid)
   if relaying is on, it has consent (it never prompts), it receives the
   stream (session up and frames arrived), the requester is not in its path
   (`loop`) and the depth fits; otherwise, when full, it redirects a fresh
   viewer (`serving == 0`) to one of its children with room, or refuses.
6. Once connected the viewer sends `Status`; the relay sends `Path`.

**Recovery.** When a relay goes away (`bye`, leaves the channel, its app's
`PeerInfo.app` turns false, ICE failure, negotiation timeout, `RelayReject`)
a viewer that still wants the stream re-asks the origin with a relay
`Watch {avoid: [relay]}` after 0–1.5 s of jitter (plus 3 s per earlier
attempt; at most 3 attempts per 60 s), keeping its own children connected
(they see a freeze). A relay whose upstream delivered no frame for 30 s
re-parents itself the same way. Relays end their children with `bye` only
when the origin stops sharing or leaves, when they stop watching, turn
relaying off, lower their capacity, quit, or run out of attempts.

**Rate limiting.** Redirects, relay rejects and the `reject` of a full
relay-aware origin go through their own reply bucket (burst 8, 2/s), apart
from the plain replies (`reject`, `bye` for unknown sessions).
