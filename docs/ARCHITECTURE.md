# Architecture

mvid adds camera video and screen sharing to Mumble. Voice stays in Mumble;
a screen share can carry the computer's other sound (never Mumble's), see
[design/audio-streaming.md](design/audio-streaming.md).
mvid only carries video between people **in the same Mumble channel**.

```
 ┌──────────────────────── user's computer ────────────────────────┐
 │                                                                 │
 │  Mumble ──loads──▶ mvid-plugin  (Rust cdylib, signalling only)  │
 │    │                   │  ▲                                     │
 │    │ plugin data       │  │ local IPC: JSON lines over a        │
 │    │ (≤1000 B msgs,    │  │ Unix socket / named pipe,           │
 │    │  via Murmur)      ▼  │ token-authenticated                 │
 │    │               mvid-app  (Rust: egui + LiveKit/libwebrtc)   │
 │    │                   │   camera (nokhwa), screen (desktop     │
 │    │                   │   capturer / ScreenCaptureKit)         │
 └────┼───────────────────┼────────────────────────────────────────┘
      │                   │ WebRTC media (SRTP over UDP/TCP)
      ▼                   ├───────────────────────────┐
   Murmur ◀── TCP/TLS ──┐ │                           │
   (any server ≥ 1.4)   │ │ P2P: directly to other    │ SFU: to livekit-server
                        │ │ mvid-apps, SDP exchanged  │ with a JWT from the bridge
                        │ │ as Mumble plugin data     ▼
                        │ │                    ┌──────────────┐  webhooks
                        │ └──────────────────▶ │ livekit-     │──────────┐
                        │                      │ server (SFU) │◀─┐       │
                        │                      └──────────────┘  │ API   ▼
                        └──── Mumble bot ───────────────────── mvid-bridge
                              (optional, run by the server admin)
```

## Components

| Crate / dir | Kind | Responsibility |
|---|---|---|
| `crates/mvid-proto` | lib | The shared contract: `Signal` messages, plugin-data framing (CBOR + deflate + chunking), pacer, sans-IO reliable transport, plugin↔app IPC messages, launch args and `mvid://` URLs, the root-description trust tag, LiveKit room/identity naming, sealed boxes for tokens. No I/O. |
| `crates/mvid-mumble` | lib | Async Mumble TCP control protocol (codec, typed protobuf messages, TLS, persistent certificates, `getUserHash`-compatible hashing). Used by the bridge's bot and by the dev server. |
| `crates/mvid-plugin` | cdylib | Loaded by Mumble (plugin API 1.2.0). Talks to Murmur through plugin data, mirrors channel membership, reads the root-description trust tag, serves `mvid-app` over local IPC (forwarding app-bound signals with the sender's certificate hash), writes a private discovery file so an app started by hand can find it, and posts plain-text events to the chat log. It contains **no media code** and no libwebrtc. |
| `crates/mvid-app` | bin | The companion app: capture, encode, WebRTC (P2P or LiveKit SFU), decode and render. Decides bridge trust and the transport mode. The tile grid UI, source picker and roster mirror Mumble's channel. |
| `crates/mvid-engine-abi` | lib | The small C ABI between the plugin and the Swimble engine (`mvid_engine.h`: `mvid_engine_abi/start/on_host_event/stop`). No dependencies. |
| `crates/mvid-engine-swimble` | cdylib | The **Swimble engine**, `swimble/libmvid_engine.dylib`: mvid-app's controller and media stack (without its egui window and updater) running inside [Swimble](#swimble-mode), with Swimble's native UI, prompts, storage and video surfaces. See [Swimble mode](#swimble-mode). |
| `crates/mvid-bridge` | bin | Optional server component. A Mumble bot that announces itself to clients, mints LiveKit tokens for the requester's *current* channel, seals them to the requesting app, and keeps LiveKit rooms in sync with Mumble channels (RemoveParticipant, plus webhooks). |
| `crates/mvid-devserver` | bin | A minimal Mumble server for local tests (channels, users, plugin data, descriptions, rate limit). It lets the whole stack run without Docker or a real Murmur. |
| `crates/mvid-e2e` | tests | End-to-end harness: the real plugin worker driven over a real Mumble connection to `mvid-devserver`, fake or real app controllers, and the real bridge with a recording stand-in for LiveKit's API. See [DEVELOPING.md](DEVELOPING.md#end-to-end-tests-mvid-e2e). |
| `deploy/` | ops | docker-compose: livekit-server, mvid-bridge, Caddy (TLS), and an optional test Murmur. |
| `packaging/`, `scripts/` | ops | `.mumble_plugin` bundle, macOS `.app`, Windows installer, Linux desktop entry. |

### mvid-plugin

- **Threading.** Mumble calls the plugin on its main thread (data, user and
  channel callbacks) and on its network thread (connect and disconnect).
  - Callbacks only copy data into a channel and return.
  - A worker thread owns the IPC server, the timers and the `mvid_proto::transport::Transport`.
  - API calls from the worker are queued to Mumble's main thread and may time
    out (`MUMBLE_EC_API_REQUEST_TIMEOUT`, 800 ms). They are retried and never
    awaited from a callback.
- **Sync gating.** All connection APIs return `CONNECTION_UNSYNCHRONIZED` until
  ServerSync. Events before `onServerSynchronized` are ignored, and the state is
  queried again after sync.
- **Presence.** On sync and on every channel change, the plugin sends
  `mvid/hello` to the channel members, and re-probes members that do not
  answer a few times (3 s, 10 s, 30 s). Peers that answer are marked
  `capable`. Reliable messages only go to capable peers, because a peer
  without the plugin never ACKs. A session that sent a `bridge-hello` is
  remembered as a bridge (with its certificate hash) and not probed again
  while it stays the same user: bridges never answer `hello`.
- **Rate limits.** The plugin paces outbound plugin messages to stay under
  Murmur's silent per-user limit. See [PROTOCOL.md](PROTOCOL.md#pacing).
- **Bridge signals.** The plugin does not judge bridges. It forwards
  `bridge-hello`, `tok` and `terr` to the app like every other app-bound
  signal, together with `from_hash`, the sender's certificate hash as Mumble
  reports it when the message arrives. It also reads the root channel
  description and sends the tag it finds to the app (`root_tag`).
- **No app connected.** The plugin keeps the latest `bridge-hello` per sender
  (up to 16 senders, with the hash and name read at receipt) and replays them
  to the app right after `welcome` and the snapshot, and again on `refresh`,
  so an app that connects late does not wait for the next periodic
  announcement. Other app-bound signals that arrive while no app is connected
  are dropped; a `watch` is answered with an unreliable, rate-limited
  `reject{no_app}`.
- **Chat log.** Mumble HTML-escapes plugin log lines, so the plugin posts
  plain text only and never a link or the IPC token: a hint after each new
  server connection while no app is connected ("Start the mvid app ...", or
  "starting the mvid app" with autostart), and "<name> started sharing their
  screen." (at most once per sender per 30 s).
- **Finding the app, and the app finding the plugin.** The user starts the
  app by hand. While its IPC socket is bound, the plugin keeps a discovery
  file `<socket name>.url` holding `mvid://open?ipc=...&token=...` in a
  private per-user directory (`crates/mvid-plugin/src/discovery.rs`; see
  [PROTOCOL.md](PROTOCOL.md#6-launching-the-app)). The app, started without
  arguments, scans that directory and connects to the newest usable file. The
  plugin starts the app itself only when the user opted in (the app's
  settings write `<config dir>/mvid/autostart`, which the plugin checks at
  every server sync) or Mumble runs with `MVID_AUTOSTART=1` (`=0` forces it
  off). Where it looks: `MVID_APP`, else the location the app records in
  the same file (`app=<path>`: its `.app` bundle on macOS, else its
  executable; refreshed at each window start while the opt-in is on; used
  only if it still exists), else the standard install locations. The IPC
  token is generated once per plugin load.
- **Updates.** The plugin exports `mumble_hasUpdate` /
  `mumble_getUpdateDownloadURL` for Mumble's plugin updater (called only
  when the user turned on "Automatically download and install plugin
  updates", possibly without `mumble_init`). `update.rs` asks
  `api.github.com` for the latest release on one short-lived thread and
  waits at most 5 s (`https.rs`: a small blocking HTTPS client on
  `std::net` + `rustls` with compiled-in roots; no runtime, no persistent
  thread, no process-wide TLS provider). The answer is cached for 10
  minutes; the URL string is handed to Mumble with `needsReleasing` and
  freed in `mumble_releaseResource`. Neither export touches the worker or
  the plugin state. See [design/auto-update.md](design/auto-update.md).

### mvid-app

- **Connecting to the plugin.** Started with `--ipc`/`--token` (or an
  `mvid://` URL), the app connects to that endpoint and reconnects with
  backoff. Started without them, it scans the discovery directory every 2 s
  (`discovery.rs`; `MVID_DISCOVERY_DIR` overrides it for tests), checks that
  the directory and files are private to the user, and tries the newest file
  first. An endpoint that closes before `welcome` (stale file, wrong token)
  is skipped for 10 s; when a discovered connection ends, the app goes back
  to scanning ("waiting for Mumble"). A plugin with another `IPC_VERSION`
  stops all reconnects to that endpoint and shows "incompatible". A
  `shutdown` from the plugin (Mumble exiting, plugin disabled) stops capture
  and quits the app.
- **One engine for both modes.** The `livekit` crate drives SFU mode, and its
  re-exported `livekit::webrtc` (PeerConnectionFactory) drives raw P2P. That
  means a single libwebrtc in the process. Both modes sit behind one
  `Transport` trait.
- **Screen capture.** `livekit::webrtc::desktop_capturer`:
  - macOS: the ScreenCaptureKit picker. Needs macOS 12.3 or later.
  - Windows: screen and window sources.
  - Linux: X11, or the PipeWire portal on Wayland.
- **Camera.** `nokhwa`, behind a `Camera` trait. Cameras are listed with
  `nokhwa::query` (friendly name and stable id) for the settings window.
- **Video settings** (`settings.rs`, `[video]` in `config.toml`). Simple
  presets (Auto, Data saver, Balanced, Best) per stream expand to advanced
  values: max height, max fps, max bitrate, codec order, degradation
  preference, simulcast. They are applied live: capture is capped in
  `FrameOut::push` (scaled to the max height) and the capture loops pace by
  the max fps (`CaptureLimits`); P2P senders get `RtpSender::set_parameters`
  (max bitrate / framerate, degradation preference) and the codec order via
  `RtpTransceiver::set_codec_preferences` before the offer (new sessions);
  SFU publications are republished with new `TrackPublishOptions` (the SDK
  has no public access to the sender), debounced by 1.5 s. Screen content
  "text" uses libwebrtc's screencast source mode, "motion" a regular source;
  that is fixed when the source is created, and so is the declared source
  size (16:9 at the height cap) that LiveKit sizes simulcast layers from: a
  height change with simulcast on reaches the SFU's layer sizes only at the
  next start (the app says so; frames are scaled at once either way). The
  camera is opened at max(cap, 720p) and max(cap, 30 fps) so raising caps
  up to that applies live. P2P offer tasks read the current settings when
  the encodings exist, so a change during negotiation is not overwritten.
  Codec orders that come out the same on this machine (`order_codecs`)
  count as equal when detecting whether values match a preset. Without a
  usable config file nothing is saved and the settings window says so. These are ceilings: libwebrtc's
  congestion control adapts the bitrate below them. One source feeds every
  P2P viewer and the SFU, and libwebrtc combines the sinks' wishes, so one
  constrained P2P viewer can lower the resolution for all of them.
- **Video statistics** (`stats.rs`). Right-clicking a tile toggles an
  overlay; while one is shown the controller polls `PeerConnection::get_stats`
  (P2P) or the LiveKit track's `get_stats` (SFU) every second and summarizes
  inbound-rtp / outbound-rtp, remote-inbound-rtp, codec, media-source and
  the selected candidate pair. Counters that go down (a new connection to
  the same peer) restart the rate instead of showing 0. A local tile no
  connection carries shows why (`Shared::stats_idle`) instead of waiting;
  several connections are shown two lines each, cut to the tile height.
- **Bridge trust.** A `bridge-hello` (and later `tok` / `terr`) is used only
  if `from_hash` matches the root-description tag, a per-server pin the user
  accepted, or a hash from `trusted_bridges` (`trust.rs`). See
  [PROTOCOL.md](PROTOCOL.md#trust-model).
- **Codecs.** From the per-stream codec order of the video settings (presets:
  VP9 then VP8 for screens, VP8 for cameras). In SFU mode the first codec
  this machine can encode is published; in P2P mode the order is set as the
  transceiver's codec preference and the viewer's answer picks the first it
  can decode.
- **Watching on demand.** Nothing is sent until someone asks to watch. In P2P,
  a sharer serves at most `p2p_max_viewers` viewers (default 4) and refuses the
  rest with `too_many_viewers`. With a bridge, the SFU fans out instead.
- **Updates** (`update/`). The controller owns an `Updater` state machine:
  with `auto_update` on it checks GitHub 15 s after start and every 6 hours
  (wall clock, re-evaluated at least every 15 minutes), and "Check now" any
  time. Checks, downloads (streamed, SHA-256 checked against the release's
  `SHA256SUMS`) and installs run on tokio tasks and report `UpdateEvent`s to
  the core loop; the view model carries an `UpdateView`. Installing is per
  platform: `.app` bundle swap on macOS (`ditto`, `codesign` checks,
  `renamex_np(RENAME_SWAP)`), the Inno Setup installer on Windows, the
  binary from the tarball on Linux. After installing, the controller quits
  through its normal shutdown and `main.rs` starts the relaunch helper or the
  installer once the window and runtime are gone (`Shared::post_exit`).
  `install::detect()` (called only by `main.rs`) decides whether this copy
  can update itself or only gets a link to the release page. This is the
  only time the app talks to `api.github.com` / `github.com`; headless runs
  and tests (`CoreOptions::updates = None`) never do. See
  [design/auto-update.md](design/auto-update.md).

### mvid-bridge + LiveKit

- **Joins Murmur.** The bridge connects as an ordinary client with a
  **persistent** self-signed certificate. It mutes and deafens itself so no
  voice is tunnelled to it. It verifies Murmur's certificate against
  `server_cert_sha1` when set, otherwise against the public CA roots.
- **Mirrors state.** It keeps a mirror of UserState and ChannelState. Murmur
  stamps the sender session on each plugin message, so the bridge knows which
  channel a token request really comes from.
- **Sends best-effort only.** Everything it sends (announcements, `tok`,
  `terr`) is unreliable, and it clears the `NEED_ACK` flag on what it
  receives, so it never sends ACKs: anyone could otherwise use ACK traffic to
  starve its small outbound budget. Its pacer therefore never backs off, so
  `pacer_rate` / `pacer_burst` must not exceed Murmur's limits. When more
  than about 10 s of packets are queued it drops new token requests
  silently (`busy`; the app retries).
- **Mints tokens.**
  - Room `mvid-<server_key>-ch<channel_id>`.
  - Identity `s<session>-<cert hash>`, with the Mumble name as the display name.
  - Grants: publish `camera`, `screen_share` and `screen_share_audio` only
    (no microphone), no data.
  - TTL `token_ttl_secs`, default 120 s.
  - Users without a client certificate are refused (`require_cert`, default
    on); with it off they get identity `s<session>-nocert`.
  - Optional `allowed_channels` allow-list and a per-session rate limit.
  - The JWT is sealed to the app's ephemeral X25519 key, so other plugins on
    the client (which see all plugin data) cannot use it.
- **Keeps rooms in sync with channels.** When a user changes channel or
  disconnects, the bridge removes them from the old room. On every LiveKit
  `participant_joined` webhook, it kicks a participant whose current Mumble
  channel does not match the room. That stops reuse of an old token.

## Why a companion app instead of a window inside Mumble

This is the most visible design decision. It is forced by the platforms:

1. **No UI in the plugin API.** Mumble's plugin API (1.2.0) has no UI
   functions.
2. **No Qt access on official builds.** The official Windows and macOS builds
   link Qt **statically**, so a plugin cannot create Qt widgets in Mumble's
   window. That would only work on Linux distribution builds with a shared Qt,
   and Mumble master is Qt 6 only.
3. **Camera access needs our own Info.plist on macOS.** macOS kills a process
   that opens the camera without `NSCameraUsageDescription`, and Mumble.app's
   Info.plist does not have one. Screen-recording consent also attaches to the
   "responsible" process. Our own `.app`, launched through LaunchServices
   rather than forked from Mumble, gets its own consent prompts, its own
   entitlements (`com.apple.security.device.camera`) and its own signature.
4. **Crash isolation.** Video decoding, GPU drivers and capture APIs crash far
   more often than audio code. In a separate process, a crash never takes
   voice down.
5. **Plugin bundles cannot ship executables.** A `.mumble_plugin` extracts
   exactly one library per OS and architecture. That is why the app is
   installed separately and the plugin explains how when the app is missing.

The plugin stays small and safe: no media, no libwebrtc, no blocking in
callbacks.

## Swimble mode

[Swimble](https://github.com/GameOneDev/Swimble) is a native macOS Mumble
client. It loads stock Mumble plugins and offers an optional extension layer
(Swimble Extension ABI v1: native settings pages, windows, menus, HUD items,
prompts, video surfaces). The same `mvid-<v>.mumble_plugin` works in both
hosts. In Swimble, the video stack runs **inside** Swimble and no companion
app is needed; in stock Mumble nothing changes.

| Host | What runs | UI | Permission prompts name |
|---|---|---|---|
| Stock Mumble | plugin (IPC) + separate `mvid.app` | egui companion app | mvid.app |
| Swimble with engine | plugin + `swimble/libmvid_engine.dylib` in-process | native Swimble UI, no companion app | Swimble |
| Swimble, engine missing / failed / switched off | same as stock | companion app, plus a one-line settings page saying so | mvid.app |

```
 ┌───────────────────────────── Swimble process ─────────────────────────────┐
 │                                                                           │
 │  Swimble plugin host ──loads──▶ libmvid_plugin.dylib (unchanged Core,     │
 │    │  ▲   Mumble API 1.2 +        │  worker, IPC server)                  │
 │    │  │   swimble_plugin_attach   │ dlopen(RTLD_NOW|RTLD_LOCAL|           │
 │    │  │                           ▼         RTLD_NODELETE)                │
 │    │  │                  swimble/libmvid_engine.dylib                     │
 │    │  └── swimble.* ───── mvid-app controller + libwebrtc + capture       │
 │    │      services        (connects to the worker's IPC socket as         │
 │    │      (ui, video,      "the app": link v1, same messages)            │
 │    │       prompts, …)                                                    │
 └────┼──────────────────────────────────────────────────────────────────────┘
      ▼ plugin data via Murmur (unchanged)      WebRTC: P2P / SFU (unchanged)
```

**Detection.** Swimble calls `swimble_plugin_attach` after
`mumble_registerAPIFunctions` and **before** `mumble_init`; stock Mumble never
calls it (`crates/mvid-plugin/src/swimble.rs`). Attach only checks versions
and table sizes, stores the host table and requests its capabilities (`ui`,
`storage`, `secrets`, `video`, `notify`, `prompts`, `capture_screen`,
`capture_camera`, `capture_audio`; never `multi_connection`). `mumble_init`
then picks the mode (`exports.rs`):

- not attached: exactly today's worker configuration (discovery file,
  autostart, companion app);
- attached: the engine needs the `ui` and `video` grants (the live ones from
  `swimble.permissions` `query`, else `granted_caps`; the user can switch
  capabilities off), or it would start and show nothing. With both,
  `engine_loader.rs` finds the engine (`MVID_ENGINE=<path>` overrides, and
  `=0`/`off` disables, the lookup; otherwise
  `<bundle_dir>/swimble/libmvid_engine.dylib`, `bundle_dir` from
  `swimble.core`, then the plugin image's `../swimble/`), loads it with `RTLD_NOW|RTLD_LOCAL|RTLD_NODELETE`,
  checks every symbol and the ABI major, and on macOS refuses when another
  libwebrtc is already in the process (`objc_getClass("RTCPeerConnectionFactory")`).
  The worker starts without discovery file, app path or autostart, and its
  `launch_target()` URL (IPC endpoint and token) goes to
  `mvid_engine_start`, which returns at once.
- any failure: logged to our log and Swimble's plugin log, a small settings
  page ("Native video unavailable: <reason>; using the mvid companion app."),
  and the stock worker.
- the engine's own failures are asynchronous (no runtime, the IPC connection
  refused, a panic) and show as a missing app connection: a watchdog thread
  gives the engine 10 s (`MVID_ENGINE_CONNECT_GRACE_MS`) to authenticate, and
  as long again after losing the connection; then it stops the engine and
  switches to the stock worker with the same settings page, catching up on
  the server state like a plugin enabled while connected. An engine that
  panics withdraws its trees, chip and prompt and says so on the settings
  page until then.
- enabled while already connected: the same thread runs the
  already-synchronized catch-up once the engine has connected (at most 2 s,
  `ENGINE_CATCH_UP_WAIT`), so the Core's server-sync chat line says "ready"
  instead of asking the user to start the companion app.

`mumble_shutdown` stops the engine first (bounded wait), then the worker. The
images are never unloaded, so disable/enable reuses them and the engine can
start again after a stop.

**What stays the same.** The plugin Core, `mvid-proto` (IPC_VERSION 1) and
every wire message are untouched: the engine is "the app" to the worker
(`IpcClient` unchanged), so a Swimble user interoperates with stock mvid users
over P2P and through the SFU by construction. The plugin stays small and
libwebrtc-free (CI gates below).

**The engine** (`crates/mvid-engine-swimble`) runs mvid-app's controller
(`core::spawn_with`) built without its `gui`/`updater` features, on its own
tokio runtime, and maps it onto Swimble services:

- `ui_bridge.rs`: the view model, diffed per slot into `sui/1` trees: the
  plugin settings page (everything the egui settings offer except autostart
  and updates), a HUD (Share Screen / Camera / Stop, viewer count), the user
  menu (Watch screen / camera), user decorations, a status chip and a viewer
  window with one tile per stream (video surface, volume, Stop);
- `surface_sink.rs`: a `FrameSink` that pushes frames to `swimble.video`
  surfaces (CVPixelBuffer on macOS, else I420); surface visibility drives
  `wants()`, so a hidden tile pauses decode on the SFU path;
- `prompts.rs`: P2P consent, bridge trust (TOFU) and the relay question as
  native sheets;
- `store.rs`: the same `config.toml` text in `swimble.storage`; the TURN
  password as a `swimble.settings` secret;
- `capture.rs`: mvid's own capture code (ScreenCaptureKit, nokhwa, Core Audio
  tap) runs in-process and is declared with `declare_capture_active`, so
  Swimble shows its sharing chip and its [Stop] ends the share. The worker
  reports Swimble's PID, so Swimble's own voice is never in a shared screen's
  audio;
- the PeerConnectionFactory uses a synthetic audio device, never the platform
  ADM (it would clash with Swimble's VoiceProcessingIO).

**Only one libwebrtc per process.** Swimble never links libwebrtc; the engine
links it statically and exports only `mvid_engine_*`, and is opened
`RTLD_LOCAL`. The loader refuses to start when another copy is already
loaded.

**Packaging.** One bundle (`scripts/package-plugin.sh`):

```
mvid-<v>.mumble_plugin
  manifest.xml               <assets> (unchanged) + <swimble abi="1"> block
  macos/libmvid_plugin.dylib    linux/…, windows/…   (what Mumble extracts)
  swimble/libmvid_engine.dylib  Swimble only: macOS universal, sha256 in the manifest
  swimble/LICENSE-libwebrtc.md, swimble/NOTICE-webrtc-sys.md
```

Mumble extracts only the `<assets>` library, so the engine never reaches
stock Mumble. Swimble verifies the engine's SHA-256 at install and extracts
everything. The `<swimble>` block also lists the capabilities (shown on
Swimble's trust sheet before the first enable; a test keeps them equal to the
plugin's `REQUESTED_CAPS`) and the services used.
`MVID_PACKAGE_ENGINE=0` (or no engine built) makes a "lite" bundle that is
byte-for-byte the plain Mumble bundle, without the `<swimble>` block.

**CI gates** (`scripts/check-plugin-binary.sh`, `scripts/check-plugin-bundle.sh`,
run in `ci.yml` and `release.yml`): the plugin exports only `mumble_*` and
`swimble_plugin_*`; no webrtc/livekit library is linked (`otool -L` /
`readelf -d`) and no such symbol is inside (`nm`); a size budget (12 MiB
universal macOS, 6 MiB otherwise); on macOS no static initialisers
(`__mod_init_func` / `__init_offsets` empty). The engine is built alone
(`cargo build -p mvid-engine-swimble`: in a workspace build, feature
unification would link egui into it) and must export the four
`mvid_engine_*` symbols. The bundle checks re-hash the engine against the
manifest and check the lite bundle has no `<swimble>` traces.

### Swimble mode: sizes and on-demand download

Measured on Linux x86_64 (release, thin LTO, rustc 1.97, libwebrtc
`webrtc-a545de4`), December 2026:

| Library | Size | `strip -x` | Deflate (zip) |
|---|---|---|---|
| `libmvid_plugin.so` before Swimble support (`main`) | 4,369,920 B | 3,335,432 B | 1.69 MB |
| `libmvid_plugin.so` with Swimble support | 4,377,712 B (+7.8 KB) | 3,328,696 B | 1.69 MB |
| `libmvid_engine.so` | 44.3 MB | 33,797,088 B (32.2 MiB) | 13.9 MB |
| Linux bundle, lite (one library) | | | 1,693,541 B |
| Linux bundle + engine stand-in (the `.so` in the macOS slot) | | | 15,656,187 B |

The plugin grows by 0.2 %; its exports are the 23 `mumble_*` plus the two
`swimble_plugin_*` symbols, and it links only libc and libgcc_s.

macOS universal, estimated (not built here): CI artifacts of the current
release give a zipped universal plugin of 3.2 MB (Linux x64: 1.75 MB) and a
zipped universal `mvid.app` of 38.5 MB (Linux app tarball: 24.2 MB). With the
Linux engine at about 58 % of the Linux app (compressed), the universal engine
should be about **22 MB compressed, 50–55 MB uncompressed**, and the release
bundle about **30 MB instead of 8 MB**. The `Swimble engine (build +
package)` step of `ci.yml` (macOS) prints the real single-arch numbers and
uploads the test bundle.

**Recommendation: ship the engine inside the bundle (no `href`) for now.**

- Swimble does not download `href` components; the plugin would have to fetch
  the engine itself (its `https.rs` could), store it in `data_dir`, verify a
  hash it trusts, and deal with first-enable latency, offline machines,
  proxies and a second update channel. Inline, Swimble verifies the hash at
  install and the bundle stays one atomic, offline-installable file.
- The cost is download size for stock Mumble users: roughly +22 MB per
  install or plugin update. Swimble's limits (256 MiB uncompressed per
  bundle) are far away.
- Revisit when the measured universal engine exceeds about 40 MB compressed,
  or when Mumble users report the size: then publish the engine as its own
  release asset and declare it with `href=` plus `sha256` (the manifest
  syntax is already supported by Swimble), with the plugin downloading it on
  first enable in Swimble and falling back to the companion app meanwhile.

## Data flows

**P2P watch (no bridge):**

1. Bob's app sends `watch{sid, kind}` to Alice through the plugins, as
   reliable plugin data.
2. Alice's app creates a PeerConnection, waits up to 1.5 s for ICE gathering
   to finish (no trickle ICE), and sends `offer{sid, sdp}`. That is about 2–3
   chunks after compression.
3. Bob answers. Media flows directly between the two apps, using STUN or a
   configured TURN server.

**SFU watch (bridge trusted):**

1. The bridge announces itself with `bridge-hello{url}` right after it
   connects, to users when they connect, to plugins that probe it with
   `hello` (the plugin probes its channel members on sync and channel change),
   and every `announce_interval_secs` (default 60 s). Joiner and probe
   answers are batched into one message per `join_batch_window_ms` (default
   2 s), and a session gets at most one probe answer per 30 s. The plugin
   caches the latest announcement per sender and replays it when the app
   connects. The app uses it only if `from_hash` is trusted.
2. It sends `tok-req{pk}` and receives `tok{room, identity, sealed, exp}`,
   or `terr{reason}`. On `rate_limited` (or `busy`) the app stays in SFU mode
   and asks again after 5 s, 15 s and 30 s, then falls back to P2P. On
   `cert_required` it tells the user to create a Mumble certificate, falls
   back to P2P, and does not ask that bridge again until the server
   connection is reset. Other reasons fall back to P2P at once.
3. It opens the sealed token with its ephemeral key and joins the LiveKit
   room. Publishing and subscribing then happen in the SFU. The room is
   joined with auto-subscribe off: a remote stream is subscribed only while
   the user watches it (`sfu.rs`, `SfuCommand::Subscribe`), so unwatched
   streams cost neither server nor viewer bandwidth. Streams in the room are
   still listed (from `RoomEvent::Connected` and `TrackPublished`), and a
   watched stream that is republished (new settings, reconnect: new track
   sid) is subscribed again by itself.
4. On a channel change, the app requests a new token, and the bridge removes
   it from the old room.

**Channel boundary.** Membership comes only from Mumble. When a user leaves
the channel, each app ends its P2P sessions with them locally (no `bye` is
sent: both sides see the same membership change), and the bridge removes them
from the room.
