# P2P relaying (viewers re-stream to other viewers)

Status: IMPLEMENTED (design reviewed; review changes are marked "Review:").
See §9 for where the implementation differs from the text below.

## 1. Goal

In P2P (direct) mode a sharer today sends one WebRTC stream per viewer, capped
by `Config::p2p_max_viewers` (1..=16, basic settings, `UiCommand::SetP2pMaxViewers`;
unchanged by this design). Every viewer costs the sharer one encoder and one
copy of the upload. For a large channel this does not scale.

With relaying, viewers that already receive a stream pass it on to further
viewers. Together they form a tree rooted at the sharer (the **origin**):

```
            origin O (max_viewers = 2)
            /                   \
        V1 (depth 1)          V2 (depth 1)
        /        \               |
   V3 (d2)     V4 (d2)        V5 (d2)
      |
   V6 (d3)
```

* The origin serves at most `p2p_max_viewers` viewers directly, as it does today.
* Every relay serves at most `p2p_relay_capacity` downstream viewers (a new
  setting, default 2), counted separately from `p2p_max_viewers`.
* The origin decides where a newcomer goes. Relays only accept, refuse, or
  redirect once more.
* When a relay disappears, its downstream viewers ask the origin again and
  get a new parent automatically.
* SFU mode does not change. Relaying exists only between P2P sessions.

## 2. Findings that shape the design

### 2.1 Forwarding encoded frames is not possible with livekit 0.12.1

* **Send side:** `libwebrtc 0.4.2` (used by livekit 0.12.1) can push
  pre-encoded frames: `NativeVideoSource::new_encoded` and
  `capture_encoded_frame`, backed by `PassthroughVideoEncoderFactory` and
  `EncodedVideoFrameBuffer` in `webrtc-sys 0.3.55`.
* **Receive side:** nothing gives us the encoded access units of a remote
  track. There is no encoded sink, and no frame transformer that exposes
  payloads to Rust; only `FrameCryptor` and `PacketTrailer` exist, and neither
  hands out the payload. Adding one would mean patching `webrtc-sys` C++ and
  rebuilding it against the pre-extracted libwebrtc. That is out of scope (no
  dependency or build changes).

**Decision: decode and re-encode.** The relay already decodes the stream to
show it.
* **Video:** `read_track` gets each `VideoFrame<Box<dyn VideoBuffer>>` from
  `NativeVideoStream`. After `sink.on_frame(...)` it also passes the same
  native buffer to a relay `NativeVideoSource::capture_frame`, with
  `timestamp_us = 0` so the frame is re-stamped and has no metadata.
  `capture_frame` takes any `AsRef<dyn VideoBuffer>` and hands over the
  ref-counted native buffer, so there is **no extra pixel copy**. Encoding
  happens once per downstream peer connection, exactly like the sharer
  pipeline.
  * Review: "no extra copy" holds only for the hand-off. On macOS the
    decoder can output native (CVPixelBuffer) buffers; a software encoder
    (VP8/VP9/AV1) then runs `ToI420()` once per encoder, i.e. one
    conversion per child. Count it in the CPU budget (§8).
  * Review: `NativeVideoSource::new` spawns its black-frame keepalive with
    `tokio::spawn`, so the hub must be created inside the runtime context
    (`handle.enter()`, as `rtc.rs` already does for audio playback). Its
    `VideoResolution` is the size of the last upstream frame (the hub only
    exists once frames flow, see `NotReady`).
* **Screen audio:** a second `NativeAudioStream` on the remote audio track
  (48 kHz, 2 channels, 10 ms frames) feeds a relay
  `NativeAudioSource::new(AudioSourceOptions::default(), 48000, 2, ..)`,
  created like `media/audio_capture`. A remote audio track cannot be added
  to another peer connection directly: libwebrtc sends silence for it.
* Adding the remote `RtcVideoTrack` itself to the downstream peer connection
  would also work for video. We do not do it, because it ties every downstream
  connection to one upstream connection. The relay `NativeVideoSource`
  decouples the two: when a relay changes its own parent, its downstream
  connections stay up and only see a short freeze.

### 2.2 The plugin decodes `Signal`, so new variants or fields cannot pass through it

`mvid-plugin` parses every `AppToPlugin::Send` into the `Signal` enum (JSON)
and re-encodes it (CBOR + deflate). On receipt it decodes CBOR into `Signal`
again and forwards everything except `Hello`, `State` and `Ack` to the app
(`core.rs` `on_signal`, the catch-all arm). For an **old plugin**:

* A new `Signal` variant from the app is an undecodable IPC line. The plugin
  logs and drops it, with no `SendRejected`.
* A new variant received from the wire is ACKed, then dropped when it fails to
  decode.
* New fields in existing variants are stripped by the decode/re-encode, in
  both directions.

**String fields pass through untouched.** So does `Signal::Answer { sid, sdp }`:
it is forwarded to the app, sent reliably by default, has no plugin-side
checks, and its payload can be up to about 15 KB compressed. The SDP text of
`Offer` and `Answer` also reaches the other app unchanged.

**Decision: no plugin change.** Relay signalling uses two carriers:

1. **SDP capability attribute:** a session-level line
   `a=x-mvid-relay:1;cap=<n>`. It goes in every `Offer` we create (as sharer
   or relay; it means "I speak the relay protocol") and every `Answer` we
   create (as viewer; it means "I speak relay; I can relay to `n` others").
   Review: a relay's `Offer` also carries `;depth=<d>` (the depth the child
   will have), so a child knows its depth before the first `Path` message
   (§3.1). It must be inserted in the session part (before the first
   `m=` line), which `embed_candidates` keeps first.
   libwebrtc's SDP parser ignores unknown attribute lines. New apps strip the
   line before applying an SDP anyway. This gives capability discovery in
   both directions with **zero extra messages**. Implementation must add a
   unit test that parses an SDP containing the line with
   `SessionDescription::parse`, to confirm old apps stay safe.
2. **Tunnel:** `Signal::Answer { sid: 0, sdp: "mvid-relay:1:" + json(RelayMsg) }`.
   * Sid 0 is never a real session: `P2pManager::next_sid` skips 0.
   * An old app treats it as an answer for an unknown session and sends one
     `Bye{sid:0}` reply.
   * Old replies are rate-limited: one per sender every 2 s. A tunnel message
     to an old app could therefore swallow a real `Reject` that follows it.
     So **tunnel messages go only to peers known to speak relay** (from the
     SDP attribute or from an earlier tunnel message).
   * New apps never reply to an `Answer` with sid 0.
   * A `Bye{sid:0}` from a peer marks it as legacy (only possible in races,
     and after the one blind probe of §3.3).
   * Review: sid 0 must stay reserved in both directions. Viewers pick
     sids, so a crafted `Watch{sid: 0}` would today make a new O create a
     sharer session 0 and later read the viewer's `Answer{sid: 0}` as a
     tunnel message. New apps reject `Watch{sid: 0}` / `RelayWatch{sid: 0}`
     (`Reject{Other}`) and never create a session with sid 0.
   * Review (verified in `mvid-plugin/src/core.rs` / `transport.rs`): the
     plugin forwards `Answer` from anyone, members or not, without looking
     at `sdp`, and ACKs before decoding. All membership checks for tunnel
     messages are the app's (§5.4). **No plugin change is needed.**

Both carriers sit behind one codec in `mvid-proto/src/relay.rs`. If the plugin
is ever rebuilt for another reason, the tunnel can become a first-class
variant without touching the app logic. Recommendation for that rebuild: add a
generic opaque `Signal::App { ch: String, body: bytes }` so future
app-to-app messages never need the plugin again.

## 3. Protocol

### 3.1 `RelayMsg` (in the tunnel, JSON, `#[serde(tag = "r")]`, version prefix `mvid-relay:1:`)

```rust
pub enum RelayMsg {
    /// Viewer → origin: request a stream, relay-aware. Replaces Signal::Watch
    /// once the origin is known to speak relay (and on every re-request).
    /// Answered like Watch: Offer{sid} (direct), Redirect, or Reject{sid}.
    #[serde(rename = "w")]
    Watch {
        sid: u64,
        kind: StreamKind,
        cap: u8,          // how many we could relay to (0 = relay off)
        serving: u8,      // downstream peers we serve for this stream now
        height: u8,       // depth of our subtree (0 = no children)
        avoid: Vec<u32>,  // relays that failed/refused us recently
    },
    /// Origin (or a full relay) → viewer: watch through `via`.
    #[serde(rename = "rd")]
    Redirect { sid: u64, kind: StreamKind, origin: u32, via: u32, depth: u8 },
    /// Viewer → relay: send me `origin`'s `kind`. Answered with a normal
    /// Signal::Offer{sid} or a RelayReject / Redirect.
    #[serde(rename = "rw")]
    RelayWatch {
        sid: u64, origin: u32, kind: StreamKind,
        depth: u8,        // depth we will have (relay depth + 1)
        cap: u8, serving: u8,
    },
    /// Relay → viewer: refused.
    #[serde(rename = "rr")]
    RelayReject { sid: u64, reason: RelayRefusal }, // Full | NotRelaying | NotReady | Loop | Depth
    /// Viewer/relay → origin and → its parent (if not the origin): where I am
    /// in the tree. Sent on connect, on changes, coalesced to <= 1 per 2 s per
    /// stream; `parent: None` = I stopped watching.
    #[serde(rename = "st")]
    Status {
        origin: u32, kind: StreamKind,
        parent: Option<u32>, depth: u8,
        children: u8,
        cap: u8,     // Review: *effective* free+used slots for this stream,
                     // i.e. min(setting, children + free global relay slots)
        height: u8,  // Review: added; depth of our subtree (max child height + 1)
        up: bool,    // upstream established and the hub has had a frame
    },
    /// Review: added. Parent → child: our ancestry for this stream, from the
    /// origin down to the parent itself (`path.len()` = the child's depth).
    /// Sent once the relay session is established and again whenever the
    /// parent's own ancestry changes (it re-parented), so depth and loop
    /// checks downstream never work on stale data. At most MAX_DEPTH entries.
    #[serde(rename = "pa")]
    Path { origin: u32, kind: StreamKind, path: Vec<u32> },
}
```

All of these are small (well under 300 B of JSON before deflate). They use
the default reliability of `Answer` (reliable), except `Redirect` and
`RelayReject`, which answer requests anyone in the channel can send. Those go
unreliably and are limited by the existing `ReplyLimiter` in a separate
bucket, so they cannot starve `Reject`/`Bye` replies.

Review: **`Status` is sent unreliably too.** Every reliable message costs
its *receiver* one `Ack`, and acks take tokens from the receiver's own pacer
(`Transport::poll_transmit` sends acks first, through `pacer.try_take`). A
reliable `Status` from every node of a 28-viewer tree would spend the
origin's 2 msg/s budget on acks exactly when it needs it for redirects
(after a relay fails, all affected nodes report at once). `Status` is soft
state: it is refreshed every 45 s (plus on change, coalesced to <= 1 per 2 s),
and the origin expires entries after 120 s, so a lost one only delays the
tree by one refresh. Relay-side capacity enforcement covers the gap.
`Path` stays reliable: it is rare (once per child connection and on
re-parenting) and goes from a relay to at most `cap` children.

Review: all `u8`/`Vec` fields are clamped on receipt (`avoid` and `path` to
at most 8 entries, `cap` to `P2P_RELAY_CAPACITY_LIMIT`, `depth`/`height` to
`MAX_DEPTH`); oversize messages are dropped.

The plain signals do not change: `Offer`, `Answer`, `Bye`, `Unwatch` and
`Reject` carry the relay sessions exactly as they do direct ones. A relay
session is an ordinary P2P session between the relay R (sharer role) and the
newcomer N (viewer role), with its own sid.

### 3.2 Discovery

* Origin O learns that viewer V speaks relay, and V's capacity, from V's
  Answer attribute. O also learns it from any tunnel message.
* V learns that O speaks relay from O's Offer attribute, or from a
  `Redirect`.
* Knowledge is cached per (session, certificate hash) and cleared when the
  peer leaves the channel or the server connection resets.
* Review: these two sources alone leave a hole in the most common case. A
  newcomer that has never received an `Offer` from O (O was already full
  when N arrived) never learns that O speaks relay, so the design as first
  written would never relay it. Fix: the **one blind probe** of §3.3 step 3.
  Also, a positive result is kept per certificate hash for the whole app
  run (not only while the session id lives), so a rejoin skips the probe.

### 3.3 Newcomer flow

1. N watches O. If O is known to speak relay, N sends `RelayMsg::Watch`.
   Otherwise N sends a plain `Signal::Watch`, exactly as today.
2. If O has a free direct slot, it serves N directly (no change).
3. If O is full:
   * Plain `Watch`: O replies `Reject{TooManyViewers}` as today. A new N then
     retries once at once with `RelayMsg::Watch`. This costs one round trip
     the first time; an old O ignores tunnel messages it never receives,
     because N only sends them after O proves it speaks relay. If O has not
     shown relay support, the reject stands and the message is shown as
     today.
   * Review (replaces the last two sentences above): after a
     `Reject{TooManyViewers}` from an O whose support is **unknown**, a new N
     with relaying available sends **one blind** `RelayMsg::Watch` probe (at
     most one per origin per 60 s), keeping the UI in "Requesting". If no
     `Offer`/`Redirect`/`Reject` for the probe's sid arrives within 8 s, or
     a `Bye{sid:0}` comes back, O is marked legacy and the original reject
     is shown. The probe is safe for an old O: it answers at most one
     `Bye{sid:0}` (usually swallowed by its own 2 s per-peer reply limit,
     since it just sent the `Reject`), and N has nothing else in flight to
     O that such a reply could crowd out.
   * Review: `Reject{TooManyViewers}` goes through O's `ReplyLimiter`
     (burst 4, 1/s overall). When a share starts and ten people click
     "watch", several rejects are dropped and those viewers would sit in
     "Requesting" for the full 45 s negotiation timeout. So N also sends
     the blind probe (or, for a known-relay O, repeats its
     `RelayMsg::Watch`) when its plain `Watch` has had no answer at all for
     8 s. New origins answer full-state `Watch`es from channel members via
     the relay bucket of the limiter (below), not the shared one.
   * `RelayMsg::Watch`: O picks a relay (§4). If one exists, O sends
     `Redirect{via: R, depth}`; otherwise `Reject{TooManyViewers}`. O also
     records a reservation: R gets +1 pending child for 20 s.
   * Review: reservations are keyed by requester: a new request from the
     same N replaces its old reservation instead of adding one, and N's
     first `Status` (or `retain_peers`) clears it. Otherwise one member
     repeating `RelayMsg::Watch` could book every relay slot for 20 s and
     make O reject everyone.
   * Review: duplicates. A retransmitted or repeated `RelayMsg::Watch`
     with a sid O has already answered within the last 30 s gets the same
     answer again (same `via`), never a second reservation. A
     `RelayMsg::Watch` that finds a free direct slot goes through the
     ordinary `on_watch` path (consent hold, `decline_quiet`, `NotSharing`),
     exactly like a plain `Watch` with that sid.
   * **Redirects happen before the consent hold.** A redirect reveals none of
     O's addresses, so a full O redirects even while its own consent prompt
     is open.
4. On `Redirect`, N keeps the UI state "Requesting / via R" and creates a new
   viewer session `{peer: R, sid2, Viewer}` with `origin = O`. It then sends
   `RelayWatch{sid2, origin: O, ...}` to R.
   * Review: N accepts a `Redirect` only (a) from O, for the sid of its
     outstanding request to O, while that session still waits for an
     offer, or (b) from the R it sent a `RelayWatch` to, for that sid2 (the
     redirect-to-child of step 6). `via` must be a current channel member,
     not N itself and not O. Anything else is dropped. Without this, any
     member could steer N to a relay of its choice.
   * Review: a relay session gets a shorter negotiation timeout (20 s, not
     45 s); expiry counts as a relay failure (step 7).
5. R checks, in order:
   * N is a channel member (core);
   * relaying is on and its capacity is greater than 0;
   * R's direct policy is `Allowed`;
   * R watches (O, kind) and its upstream is established and receiving;
   * N is not R's parent (otherwise `Loop`);
   * the depth limit holds;
   * R has a free child slot.

   Review: "receiving" means "upstream session established and the hub has
   had at least one frame", not "a frame in the last few seconds" (a
   paused or slow source must not make R refuse). "Not R's parent" is
   extended to **N is not in R's `path`** (`Loop`): the parent check alone
   only stops 2-cycles, and longer cycles become possible when O's tree is
   stale (a `Status` lost or not yet sent). The depth limit is checked with
   R's real depth, `path.len()`, which `Path` keeps current, plus the
   `height` N reported: `len(R.path) + 1 + N.height <= MAX_DEPTH`. Because
   a descendant of N at distance k has depth >= depth(N) + k and N has
   height >= k, this check also rejects every cycle on its own.

   If all pass, R serves N: `create_offer(key{N, sid2, Sharer}, Stream{origin: Remote(O), kind})`,
   then sends an ordinary `Offer`, gets an ordinary `Answer`, and the session
   is established.
6. If R is full (because O's view was stale), R redirects N to one of its own
   children that has a free slot (known from the children's `Status`). It does
   this only when N's `serving == 0`, i.e. a fresh viewer, which keeps
   cycles impossible on this path, and only within the depth limit. Otherwise
   R sends `RelayReject{Full}`.
7. On `RelayReject`, or a failed or timed-out relay session, N sends
   `RelayMsg::Watch{avoid: [R, ...]}` to O again. N gives up after 3 attempts
   within 60 s and shows "has too many direct viewers".
8. Once connected, N sends `Status` to O (and to R, if R is not O).
   Review: R sends `Path` to N once the relay session is established.

### 3.4 Recovery when a relay goes away

A relay R can go away in several ways:
* it leaves the channel (`retain_peers`);
* it stops watching (`Unwatch` → R sends `Bye` to its children);
* the app quits (`shutdown` → `Bye`);
* the connection dies (ICE `Failed`);
* it turns relaying off (`Bye` to its children);
* its upstream has delivered no frames for 20 s (stall watchdog → `Bye`).

Review: the stall watchdog as written contradicts the "children see a
freeze, not a disconnect" rule below and can cascade. Re-parenting over
rate-limited signalling (jitter, probe, redirect, `RelayWatch`, a 2–3 chunk
`Offer`, `Answer`, ICE) easily takes more than 20 s on a server limited to
1 msg/s, and a paused source (static screen, sharer's capture stalling)
also delivers no frames. A 20 s `Bye` would then tear down whole subtrees,
which all hit O at once. Changed:
* The watchdog (30 s without frames **while the upstream session is
  established**) makes R treat its upstream as failed and re-parent itself
  (as below). It never sends `Bye` to children.
* R ends its children with `Bye` only when: the origin stops sharing that
  kind or leaves the channel (roster), R stops watching, R turns relaying
  off or lowers its capacity, R quits, or R's own re-request budget
  (step 7: 3 attempts in 60 s) runs out. In the last case the children
  then re-request O themselves.
* Review: an app that crashes while Mumble stays connected sends no `Bye`,
  and libwebrtc only reports `Failed` after its ICE timeout. The plugin
  clears that user's `app` flag in the roster at once (`PeerInfo.app`), so
  a child whose parent's roster entry shows `app == false` re-parents
  immediately.

When a downstream viewer D loses its session with R:
* If the user still wants the stream, O is still in the channel and still
  shares that kind (roster `PeerInfo.screen` / `camera`), the manager **does
  not** report `Ended`/`Failed`. It reports `WatchState::Rerouting` and, after
  a random 0–1.5 s jitter (so siblings do not all hit O at once), sends
  `RelayMsg::Watch{avoid: [R], serving, height}` to O.
* D keeps its own downstream sessions and relay sources alive while it
  re-parents. Its children see a freeze, not a disconnect.
* O re-assigns D. It serves D directly if R's direct slot was freed, otherwise
  it redirects D. It never picks a descendant of D (§4).
* A relay whose own upstream fails does the same towards O.
* If O stops sharing, O sends `Bye` to its direct viewers. Every relay loses
  its upstream, sees that O no longer shares, and ends its downstream
  sessions with `Bye`. Nobody re-requests.
* Review: if O **leaves** the channel, `retain_peers` only ends sessions
  whose `peer` is gone, which for a relayed viewer is R, not O. The
  manager must also end (without re-request) every viewer session whose
  `origin` is no longer in the roster or no longer shares that kind, and
  every relay session for it (with `Bye`), on each roster update.
* Review: a relay re-parenting sends a fresh `Path` to all its children
  once it is connected again (their depth may have changed), and children
  forward the change to theirs.

## 4. Assignment logic (pure, unit-tested: `mvid-app/src/relay.rs`)

The origin keeps a `RelayTree` per stream kind. For each viewer session it
stores `{parent, depth, cap, children, pending, up, height, updated}`. The
entries come from four places:
* its own direct sessions (depth 1, parent = O);
* the `cap` in each Answer attribute;
* `Status` messages;
* its own redirects (pending reservations).

Entries go away when the viewer leaves the roster, sends `Status{parent: None}`,
or has not refreshed for 120 s while not a direct viewer.

`choose_parent(requester, height, avoid, now) -> Option<(via, depth)>`:

1. If a direct slot is free (`direct < max_viewers`), choose **direct**.
2. The candidates are the viewers that meet all of these:
   * `cap > 0` and `up`;
   * `children + pending < cap`;
   * `depth + 1 + height <= MAX_DEPTH`;
   * not in `avoid`, and not the requester;
   * **not a descendant of the requester**, walking `parent` links. This
     prevents cycles when a relay with children re-parents.
3. Order: lowest `depth` first (keeps the tree shallow, breadth-first), then
   most spare slots, then lowest session id (deterministic for tests).
4. If there is no candidate, return `None` (→ `Reject{TooManyViewers}`).

Review: a direct viewer's `up` comes from O's own session state (it is
established), not from its `Status`, so the first relay is usable as soon
as it connects. Review (minor): when direct slots are taken by viewers with
`cap = 0` (old apps, relay off), no tree can grow. So for a relay-speaking
requester with `cap = 0`, when at most one direct slot is left and a relay
candidate exists, O redirects it instead of spending the last direct slot;
plain `Watch` from old apps is served directly as today.

`MAX_DEPTH = 3`: direct viewers are depth 1, so at most 2 relay hops. Every
hop adds decode, re-encode and network latency (about 50–150 ms) and some
quality loss. Capacity with `max_viewers = 4` and `cap = 2` is
4 + 8 + 16 = 28 viewers; with `cap = 4` it is 4 + 16 + 64.

The same module holds the relay-side decision
`accept_relay_watch(...) -> Accept | RedirectToChild(u32) | Refuse(RelayRefusal)`,
and the downstream re-request policy (backoff, attempt budget).

## 5. App changes

### 5.1 `mvid-proto`
* New `src/relay.rs`: `RelayMsg`, `RelayRefusal`, `RELAY_SID = 0`,
  `TUNNEL_PREFIX`, `encode_tunnel(&RelayMsg) -> Signal`,
  `decode_tunnel(&Signal) -> Option<RelayMsg>`,
  `sdp_relay_attr(cap) -> String`, `parse_sdp_relay_attr(&str) -> Option<u8>`,
  `strip_sdp_relay_attr`.
* Unit tests: round trip; size under one chunk; an old-style decode of the
  tunnel is a plain `Answer`.
* Review: `RelayMsg` gains `Path`, and `Status` gains `height` (§3.1). The
  SDP attribute parser accepts an optional `;depth=<d>` and ignores unknown
  `;key=value` parts, so later versions can extend it.
* `Signal` itself **does not change**, so the plugin is not rebuilt.

### 5.2 `mvid-app/src/p2p.rs`
* `Session` gains `origin: u32` (equal to `peer` for direct sessions) and,
  for the sharer role, `stream: StreamRef { origin: Owner, kind }`.
  `find_viewer` and `is_watching` match on `origin`, not `peer`.
* `viewer_count()` counts only `Owner::Local` sharer sessions (still capped
  by `max_viewers`). A new `relay_count()` counts relay sessions, capped by
  `relay_capacity` across all streams together.
* Review: every place that today selects sharer sessions by `(peer, kind)`
  or by `kind` alone must select by `StreamRef` instead, or relaying breaks
  the user's own share and vice versa:
  * `serve()` replaces a stale session of the same `(peer, kind)`. If N
    watches R's own screen and R also relays O's screen to N, one would
    close the other. Key the replacement on `(peer, StreamRef)`.
  * `set_sharing(kind, false)` ends every sharer session of `kind`: R
    stopping its own screen share would drop its relay children. Only
    `Owner::Local` sessions end.
  * `hold()` counts all sharer sessions against `max_viewers`: count local
    ones only.
  * In `rtc.rs`, `set_send_params` (live encoder changes), `sender_limits`
    and `stats_sources(Owner::Local)` iterate all sharer peers of a kind;
    they must skip relay peers (the `Peer` gets the `StreamRef`).
* Review: on the viewer side, `unwatch(O, kind)` sends `Unwatch` to the
  session's `peer` (R for a relayed session), plus `Status{parent: None}`
  to O. `P2pEvent::Watch.peer` is always the **origin**, so `vm.watches`
  and every message stay keyed by `(origin, kind)`.
* New config fields: `relay_enabled`, `relay_capacity`, `max_depth`. New
  setters: `set_relay(enabled, capacity)`. Turning relaying off, or lowering
  the capacity, ends the surplus relay sessions with `Bye` and sends `Status`.
* New handlers:
  * `on_relay(from, RelayMsg, now)`;
  * the `Watch`-from-origin path uses `RelayTree::choose_parent`;
  * `Redirect` and `RelayWatch` handling;
  * re-request timers in `poll_timeout` / `handle_timeout`;
  * `Status` coalescing.
* `on_signal(Bye{sid:0})` marks the peer as legacy.
* New output and events:
  * `P2pEvent::Watch` gains `via: Option<u32>`;
  * new `WatchState::Rerouting`;
  * new `P2pEvent::Relaying { origin, kind, to: Vec<u32> }`;
  * new `P2pEvent::RelayedViewers { count }` (origin side, from the tree).
* Capability map: `peer → {speaks_relay, cap}`, filled from SDP and tunnel
  messages and cleared in `retain_peers` / `reset`.

### 5.3 `PeerBackend` / `mvid-app/src/rtc.rs`
* `create_offer(key, stream: StreamRef)`:
  * `Owner::Local` uses `self.tracks[kind]` and the local audio, as today.
  * `Owner::Remote(o)` uses the relay hub's video track (and its audio track
    for screens), with the relay user's own `send_params(kind)` and codec
    order. Version 1 uses the relay's Auto preset; matching the inbound
    bitrate can come later.
  * Review: these two sentences conflict with the code. `create_offer`'s
    task re-reads `current_send_params(&send, kind)`, which is the relay
    user's settings for **their own** share of that kind (possibly a low
    camera preset), and `set_send_params` later pushes those to every
    sharer peer. Relay peers need their own parameters: the Auto preset
    for `kind`, with `max_framerate` and resolution no higher than the
    upstream's, stored apart from `send` and not touched by
    `set_send_params`.
* `create_answer(key, origin, kind, sdp)`: the tile is
  `TileKey::remote(origin, kind)` (not `key.peer`), so a relayed stream lands
  on the origin's tile.
* SDP: the attribute is added to the local Offer and Answer in
  `finish_local_sdp` and stripped from the remote SDP before
  `SessionDescription::parse`. `BackendEvent::LocalSdp` is unchanged. The
  remote capability is parsed by the manager from the SDP string it already
  sees in `on_offer` / `on_answer`.
* **Relay hub** (new `media/relay.rs`): `RelayHub` keyed by
  `(origin, kind)` holds:
  * a `NativeVideoSource::new(res, is_screencast = kind == Screen)` and its
    track;
  * an optional `NativeAudioSource` and track (created when the origin's
    roster entry says `screen_audio`);
  * `last_frame: AtomicU64` for the stall watchdog and `Status.up`.
  * **Lifecycle:** a hub is created lazily on the first `create_offer` for
    `Owner::Remote(o)`, so non-relays pay nothing. It is dropped when the
    last relay session for it closes, or when we stop watching
    (origin, kind).
  * Review: "stop watching" means the user's watch intent ended, not "no
    viewer session exists". While re-parenting there is briefly no upstream
    session at all, and the hub (and the children's connections) must
    survive that. The manager tells the backend explicitly
    (`drop_relay_hub(origin, kind)`) instead of the backend inferring it
    from session closes. Note too that `close()` of the old upstream and the
    end of its `read_track` both call `sink.on_end(tile)`, so the relay's
    own tile blanks during a re-parent; that is accepted for version 1.
* **Tees:** `read_track(track, tile, sink, tap)` with
  `tap: Arc<RelayTap>` per tile (an `ArcSwapOption` / `Mutex<Option<NativeVideoSource>>`).
  The tap is shared with the hub, so a hub created after the stream started
  still gets frames, and a new upstream connection (re-parenting) feeds the
  same hub. For audio, the viewer `Peer` keeps its remote `RtcAudioTrack`;
  the hub spawns its audio tee reader from the current upstream peer, and
  `on_track` spawns it for later upstreams.
* **Relays always decode.** P2P has no pause-hidden logic today (only
  `sfu.rs` uses `FrameSink::wants`). If one is ever added, tiles with an
  active hub must be exempt. The design requires a relay to keep receiving
  while its own tile is hidden.
* `stats_sources(tile)`: for a remote tile, also return the relay sharer
  connections (labelled "→ name") so the overlay shows what we relay.

### 5.4 `mvid-app/src/core.rs`
* `on_signal`:
  * an `Answer` with sid 0 and the tunnel prefix is decoded and passed to
    `p2p.on_relay` (members only; garbage is ignored and never answered);
  * an `Answer` with sid 0 without the prefix is ignored.
  * Review: `Watch{sid: 0}` is rejected (`Reject{Other}`, via the limiter).
* `SentWhat::Relay { sid }`, so that a `SendRejected` for a `RelayWatch` fails
  that relay session.
* Keeps the user's watch intent across `Rerouting`: no "Watching X failed"
  message, and `vm.watches` stays.
* The manager gets the roster: `p2p.set_roster(...)`, which `retain_peers`
  already partly does. It provides the origin's sharing state, so a
  re-request happens only when the origin still shares, and `screen_audio`
  for the hubs.
* `UiCommand::SetRelay { enabled: bool, capacity: usize }` → config save →
  `p2p.set_relay`.
* `ViewModel`:
  * `watch_via: HashMap<(u32, StreamKind), u32>`;
  * `relaying: HashMap<(u32, StreamKind), Vec<u32>>`;
  * `relayed_viewers: usize` (origin side, "+N through relays").
* Stats label for a remote tile:
  * `"P2P"` when direct;
  * `"P2P via bob"` when relayed;
  * plus `" · relaying to carol, dave"` when we relay that tile.

  The stats label on the local tile stays `"P2P → alice"`.

### 5.5 `mvid-app/src/config.rs`
* `p2p_relay: bool`, default `false` (changed after review at the user's
  request: off until the user answers a one-time "Help others watch this
  stream?" question, shown the first time they watch a stream directly;
  `p2p_relay_asked` remembers the answer).
* `p2p_relay_capacity: usize`, default `2`, clamped to
  `0..=P2P_RELAY_CAPACITY_LIMIT (8)` in `sanitized()`.
* Both use `#[serde(default)]` (the struct already has it), so old config
  files load. Add tests next to the existing `p2p_max_viewers` clamp test.

### 5.6 `mvid-app/src/ui.rs` (basic settings, under "Most direct viewers")
* Checkbox **"Help relay streams to others"**. Hint: "Pass streams you watch
  on to other viewers so the person sharing does not have to send everyone
  their own copy. Uses your upload and some CPU. The viewers you relay to see
  your IP address, as with any direct connection."
* Slider **"Relay to at most"** `0..=8`, default 2, disabled while the box is
  off. It sends on drag stop, with the same draft pattern as
  `max_viewers_draft`.
* Tile/roster: "via bob" under a relayed tile's name, and "Rerouting…" while
  it is re-parenting. The sharer status shows "4 direct · 9 via relays".

### 5.7 Consent and privacy
* Relay connections are P2P connections, and every existing gate applies in
  both directions:
  * **R (relay side):** `serve` for a relay session requires
    `DirectPolicy::Allowed`, like today. A relay is always a P2P viewer that
    already consented, but if consent was reset since, it refuses with
    `NotRelaying`. **A relay never prompts:** relay requests are refused,
    never held.
  * **N (relayed viewer):** the watch only started under `p2p_allowed()`,
    `on_offer` keeps the `Allowed` check, and the UI names the peer we
    actually connect to ("via bob").
  * **O (origin):** a redirect reveals no address. It is allowed before
    consent and is not a hold.
* Only channel members can use the relay messages. Core drops
  `RelayWatch` / `Status` from non-members, like `Watch` today.
* A relay serves only streams it is watching itself, so anyone in the channel
  could have watched them anyway. Capacity limits apply. A member can skip
  the origin and ask a relay directly: that is harmless, because the relay
  still enforces its capacity. Tickets were considered and left out: they
  add origin→relay messages and protect nothing that membership does not.
* Old apps: as viewers they never get redirects; they get
  `Reject{TooManyViewers}`, as today. As origins they never get tunnel
  messages and never advertise relay, so their viewers behave as today. Old
  apps never relay.
  * Review: one exception: an old origin gets at most one blind
    `RelayMsg::Watch` probe per new viewer per 60 s (§3.3). It answers with
    at most one rate-limited `Bye{sid:0}` and nothing else changes for it.
* Review: **consent scope.** Today a viewer's IP address reaches only the
  sharers it chose to watch. With relaying on by default, a viewer that
  consented to direct connections also connects to whichever channel
  members get redirected to it. The consent is the same global
  `DirectPolicy` that already lets anyone in the channel watch the user's
  own share, so no new gate is needed. But the consent prompt (`P2P_RISK`
  in `ui.rs`) must say so while relaying is on, for example: "While you
  watch directly, mvid may pass the stream on to up to N others in this
  channel; they see your IP address too. You can turn this off in
  Settings."
* Review: **integrity.** A relay decodes and re-encodes, so it could show
  its children anything under the origin's name. The origin picks relays
  among viewers that advertise `cap > 0`, and anyone can advertise. This
  cannot be prevented without end-to-end signing, which re-encoding rules
  out. Mitigation: a relayed tile always shows "via bob" (not only in the
  stats overlay), and a user can turn relaying off to get only direct
  streams or a reject.

## 6. Signalling budget

Murmur's per-user limit is the scarce resource; the client pacer allows 2
messages per second with a burst of 8.

* Per newcomer, a full origin sends one unreliable `Redirect` instead of an
  `Offer`. An `Offer` is often 2–3 chunks, so the origin's signalling load
  drops along with its media load.
* Each relay pays for its own children's `Offer`s.
* `Status` messages are coalesced (at most 1 per 2 s per stream, only on
  change) and go to at most two peers.

Review: the first bullet overstates the saving. Acks cost the *receiver*
a pacer token, so the origin's outgoing messages per relayed newcomer are:

| | direct (today) | relayed (first time) | relayed (O known) |
|---|---|---|---|
| ack for `Watch` | 1 | 1 | – |
| `Reject{TooManyViewers}` | – | 1 | – |
| ack for `RelayMsg::Watch` | – | 1 | 1 |
| `Redirect` | – | 1 | 1 |
| `Offer` chunks | 2–3 | – | – |
| ack for `Answer` | 1 | – | – |
| **total** | **4–5** | **4** | **2** |

So the origin's signalling stays about the same and drops once
capability is known; the real saving is media (upload and encoders). The
earlier design would have added one ack per reliable `Status` from every
node in the tree; with `Status` unreliable (§3.1), incoming `Status`
costs O nothing, because Murmur limits only what a user sends. Each relay
pays per child about the same as a direct sharer does today, plus one
`Path`. At 2 msg/s a full origin can redirect about one newcomer per
second; a burst of 10 newcomers settles in about 5–10 s, longer on
servers limited to 1 msg/s, burst 1.

## 7. Tests plan

### Unit (`mvid-app/src/relay.rs`, pure)
* Direct slot first; full → lowest-depth relay with spare capacity; ties broken
  by spare slots, then session id.
* Pending reservations count, and expire after 20 s.
* `avoid` respected; requester and its descendants excluded (cycle test:
  A→B→C, A re-requests, B and C are not eligible); depth limit with subtree
  height.
* No relay-capable viewer → `None`; `cap = 0` / `up = false` viewers skipped.
* Review: reservations per requester (a repeated request does not add one);
  stale tree (a `Status` missing) cannot produce a cycle: relay side
  refuses `Loop` when the requester is in its `path`, and the depth
  inequality with `height` refuses it too.
* Relay side: accept; refuse `Full` / `NotRelaying` / `NotReady` / `Loop`;
  redirect to a child only when `serving == 0`.

### Unit (`p2p.rs`, fake backend, two to five managers wired together like `full_negotiation_between_two_managers`)
* O with `max_viewers = 1`: V1 direct; V2's plain `Watch` → `Reject` → V2
  retries with `RelayMsg::Watch` (O proved relay support in V1's case
  only, so seed V2's knowledge or exercise the reject-retry path) →
  `Redirect` → `RelayWatch` to V1 → V1 `create_offer(Stream{Remote(O)})` →
  connected; V2's tile owner is O.
* Relay counts are separate from `viewer_count`.
* R gets `Bye` / leaves the roster / fails → children emit `Rerouting` and
  re-request O with `avoid = [R]` after jitter; O serves one directly.
* Origin stops sharing → nobody re-requests.
* Legacy peers: no tunnel message is ever sent to a peer not known to speak
  relay; `Bye{sid:0}` marks legacy; a tunnel `Answer` is not answered with
  `Bye` by new apps.
* Consent: a relay with policy `Ask` refuses `RelayWatch` (`NotRelaying`)
  without prompting; a full origin redirects while its own consent is pending.
* Settings: relay off → existing children get `Bye`; capacity lowered → the
  surplus ends.
* Review: blind probe: unknown O, `Reject{TooManyViewers}` → one
  `RelayMsg::Watch`; `Bye{sid:0}` or 8 s silence → legacy, reject shown.
  Dropped reject (no answer in 8 s) → probe as well.
* Review: R stopping its own share keeps its relay children; N watching
  both R's own screen and O's screen via R keeps both sessions.
* Review: `Redirect` from anyone but O (or the asked R), or naming a
  non-member, is ignored; `Watch{sid: 0}` is rejected.
* Review: origin leaves the roster → relayed viewers end without
  re-request; parent's `app` flag goes false → child re-parents at once;
  stall watchdog re-parents the relay and never sends `Bye` to children.

### Proto
* Tunnel encode/decode round trip.
* SDP attribute add/parse/strip.
* `SessionDescription::parse` accepts an SDP with the attribute (in `rtc.rs`
  tests: it needs libwebrtc).

### E2E (`mvid-e2e/tests/p2p_relay.rs`, devserver + 4 `PluginNode`s + 4 real cores)
* Alice shares the test pattern with `p2p_max_viewers = 1`. Bob, carol and
  dave have relay on, capacity 2, and start with `--watch alice:screen`,
  staggered so bob connects first.
* Assert:
  * bob receives frames directly;
  * carol and dave receive frames on tile `remote(alice, screen)` through
    bob (`vm.watch_via == bob`);
  * alice's `vm.viewers == 1`;
  * bob's `vm.relaying` has carol and dave.
* **Recovery:** bob's core is shut down (it sends `Bye`). Within 30 s carol
  and dave both receive frames again: one direct, the other via that one.
  No failure message.
* Second variant: bob only unwatches.
* Optional third: bob relay capacity 1 → dave via carol (depth 3).
* Use the devserver's ephemeral port (as `p2p_media.rs` does), never 64738,
  and touch none of the running processes.

## 8. Risks

* **CPU and upload on relays:** one encoder per child plus the decode. The
  default capacity of 2 is conservative. Debug builds are about 10× slower;
  run the e2e test in release or with a low resolution and frame rate.
  Review: plus one `ToI420` per software encoder for native decoder
  buffers (§2.1). While the user shares their own screen or camera, the
  advertised `cap` is limited to 1, since their own encoders already run.
* **Quality and latency compound per hop** (re-encoding). This is why
  `MAX_DEPTH = 3`.
* **SDP attribute tolerance** in old libwebrtc builds: believed to be ignored
  (unknown `a=` lines). It must be proven by the parse test before shipping.
  Fallback if it fails: drop the attribute and discover capability with a
  tunnel `Hello` sent only after a `Reject{TooManyViewers}`, which is
  slower.
* **Stale tree at the origin** can cause cycles or overload. The defences
  are: descendant exclusion, `Loop` and depth checks at the relay,
  relay-side capacity enforcement, the stall watchdog and the retry budget.
* **A relay's upstream switch** gives children a freeze of a few seconds.
  Libwebrtc may first send a few black keepalive frames from a fresh
  `NativeVideoSource`, because the source starts with a raw keepalive until
  the first capture. Version 1 accepts this; if it is visible, create the hub
  only once upstream frames flow (we already refuse with `NotReady` before
  that).
  Review: checked in `libwebrtc 0.4.2` `video_source.rs`: the keepalive
  runs only while `captured_frames == 0`, i.e. before the hub's first
  frame. An upstream switch later produces no black frames, only a freeze.
  Because the hub is created only after the first upstream frame
  (`NotReady` before), children never see the keepalive at all.
* **Screen audio relaying:** an extra `NativeAudioStream` reader per relayed
  screen; the audio is decoded and re-encoded too. Audio added upstream after
  a hub exists is not renegotiated downstream; children pick it up on their
  next reconnect.
* **Tunnel through `Answer{sid: 0}`** is a protocol wart. It is contained in
  `mvid-proto/src/relay.rs` and goes away with the next plugin rebuild
  (`Signal::App`).
* **Rate limits** on servers with strict plugin-message limits (1/s,
  burst 1): redirect chains plus retries can take several seconds. The
  re-request jitter and coalesced `Status` keep it bounded.

## 9. Implementation notes (differences from the text above)

Code: `mvid-proto/src/relay.rs` (wire), `mvid-app/src/relay.rs` (pure
decisions), `mvid-app/src/p2p.rs` (watch intents, relay handlers, timers),
`mvid-app/src/media/relay.rs` + `rtc.rs` (hub/tap), `core.rs`, `config.rs`,
`ui.rs`. Tests: `p2p::tests::relay_net` (multi-manager), `relay::tests`,
`mvid-proto` relay tests, `mvid-app/tests/p2p_relay_loopback.rs` (real
libwebrtc, includes the SDP-attribute ship gate, which passed: libwebrtc
parses and answers an SDP with `a=x-mvid-relay:...;future=1`), and
`mvid-e2e/tests/p2p_relay.rs`. The plugin is unchanged.

* **`Path`** carries the *sender's* ancestry (origin … the sender's
  parent) and the child appends the sender, so a relay never needs to know
  its own session id. The child's depth is still `path.len()`.
* **`RelayWatch`** gained `height` (`#[serde(default)]`), which the relay's
  depth check (§3.3 step 5) needs.
* **Relay encoder settings:** the Auto preset of the kind; the hub's source
  is sized to the upstream frames, so the resolution is never above the
  upstream's. The frame rate is not capped to the upstream's (version 2).
* **Stats overlay:** a remote tile's label says "P2P via bob" and
  " · relaying to carol, dave"; the relay sharer connections are not added
  to the remote tile's stats sources (their numbers would mix outbound into
  the inbound summary).
* **Hub teardown is deferred 3 s.** Closing a peer connection releases its
  `RtpSender` asynchronously on libwebrtc's signalling thread; if the hub's
  track and source handles were already dropped, that release destroyed the
  track there after its source and crashed (SIGSEGV in
  `VideoTrackProxyWithInternal` destructor, found by the loopback test).
  `media::relay::retire` keeps them alive a moment longer.
* **Re-routing retries after `TooManyViewers`.** Siblings of a failed relay
  re-request at about the same time; the first takes the freed direct slot
  but is not `up` yet, so the second can be refused. While re-routing, such a
  reject re-schedules (within the 3-per-60 s budget) instead of ending the
  watch, and every further attempt waits 3 s more.
* **Relay reply bucket** (burst 8, 2/s) has no per-sender gap: a viewer gets
  `Reject{TooManyViewers}` and, for its probe, a `Redirect` within moments.
* **Apps that vanish:** sessions (both roles) with a peer whose roster `app`
  flag turns from true to false end at once (relayed viewers re-route).
* **Rerouting viewers that were direct** (a relay whose own upstream to the
  origin failed) re-request too; plain direct viewers without children keep
  today's behaviour (the failure is shown).
* `P2pConfig::relay` (off by default; the app turns it on) makes a manager
  behave exactly like an old app when off, which the unit tests use to model
  legacy peers.
