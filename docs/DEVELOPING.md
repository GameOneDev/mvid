# Developing mvid

## Workspace layout

```
Cargo.toml                 workspace (edition 2024, version shared by all crates)
crates/
  mvid-proto/              shared contract: signals, framing, pacer, transport,
                           IPC, launch URLs, trust tag, naming, sealing (no I/O)
  mvid-mumble/             async Mumble TCP protocol: codec, protobuf, TLS, certs
  mvid-plugin/             Mumble plugin (cdylib) - plugin API 1.2.0 via bindgen
  mvid-app/                companion app (egui + livekit/libwebrtc)
  mvid-engine-abi/         C ABI between the plugin and the Swimble engine
  mvid-engine-swimble/     Swimble engine (cdylib): mvid-app's media stack
                           inside Swimble, swimble/libmvid_engine.dylib
  mvid-bridge/             Mumble bot + LiveKit token service + webhooks
  mvid-devserver/          minimal Mumble server for local tests
  mvid-e2e/                end-to-end tests: plugin worker + devserver + bridge + app
vendor/mumble/             MumblePlugin.h, Mumble.proto, MumbleProtocol.h
                           (pinned from Mumble 1.5.857)
vendor/swimble/            swimble_plugin.h (Swimble Extension ABI v1, pinned)
packaging/                 plugin manifest template, macOS/Windows/Linux packaging
scripts/                   build, package, bundle, install helpers (bash)
deploy/                    docker compose for livekit + bridge + caddy
docs/                      this documentation
```

The dependency direction is strict:

- `mvid-proto` depends on nothing of ours.
- `mvid-mumble` depends on `mvid-proto`.
- The binaries and the plugin depend on those two.
- Only `mvid-app` depends on `livekit` / `webrtc-sys`. That keeps the plugin,
  bridge and dev server cheap to build. (`mvid-e2e` pulls in `mvid-app` as a
  dev-dependency, so its tests link libwebrtc too, and `mvid-engine-swimble`
  links it as the Swimble engine.)
- `mvid-plugin` depends on `mvid-engine-abi` (no dependencies), never on the
  engine: it `dlopen`s the engine at run time in Swimble only.

## Toolchain

- Rust stable (1.92 or newer; edition 2024).
- **Plugin:** nothing extra. The `bindgen` output for the plugin API is
  committed (`crates/mvid-plugin/src/ffi_generated.rs`); only regenerating it
  with `crates/mvid-plugin/scripts/regen-bindings.sh` needs libclang (Xcode
  command line tools on macOS, `libclang-dev` on Linux, LLVM with
  `LIBCLANG_PATH` on Windows).
- **Bridge and dev server:** nothing extra. `prost-build` uses
  `protoc-bin-vendored`.
- **App:** the first build downloads a prebuilt libwebrtc, about 115–280 MB per
  target, into cargo's target directory (`target/*/build/scratch-*/out`), and
  again for every new target directory. To download it once, run
  `export LK_CUSTOM_WEBRTC="$(scripts/fetch-libwebrtc.sh)"` (cached under
  `~/.cache/mvid/libwebrtc`; CI does the same). On Linux, also install
  clang 21+ (plus `libclang-dev`, for `bindgen` in nokhwa's V4L2 bindings)
  and the packages in
  [packaging/linux/README.md](../packaging/linux/README.md#build-dependencies-debianubuntu).

## Building and testing each crate

```sh
cargo test   -p mvid-proto              # framing, chunking, pacer, transport, IPC, URLs
cargo test   -p mvid-proto --features crypto   # + sealed boxes
cargo test   -p mvid-mumble             # codec, certs, client/server handshake
cargo test   -p mvid-plugin             # plugin logic against a mock Mumble API,
                                        # Swimble handshake with a fake host + fake engine
cargo test   -p mvid-engine-abi         # engine C ABI layout
cargo test   -p mvid-bridge             # token claims, seal/open, webhook kick logic
cargo test   -p mvid-devserver
cargo build  -p mvid-app                # slow the first time (libwebrtc download)
cargo test   -p mvid-app
cargo test   -p mvid-app --no-default-features   # without gui/updater (engine build)
cargo test   -p mvid-engine-swimble     # engine against a fake Swimble host; links libwebrtc
cargo test   -p mvid-e2e                # end-to-end (see below); links libwebrtc
cargo test   --workspace                # everything, and builds the mvid-app binary

cargo fmt --all -- --check
cargo clippy -p mvid-proto -p mvid-mumble -p mvid-plugin -p mvid-engine-abi -p mvid-bridge \
    -p mvid-devserver --all-targets -- -D warnings

scripts/check-deploy-config.sh          # deploy/ templates vs. mvid-bridge's real schema
```

`check-deploy-config.sh` runs `mvid-bridge check-config` on both bridge config
templates (`deploy/mvid-bridge.example.toml` and
`crates/mvid-bridge/mvid-bridge.example.toml`) and checks that every `MVID_*`
variable in `deploy/docker-compose.yml` is one the bridge reads. CI runs it.
Run it after changing `crates/mvid-bridge/src/config.rs` or anything in
`deploy/`.

When working on several crates in parallel, use separate target directories to
avoid lock contention, for example
`CARGO_TARGET_DIR=target-plugin cargo test -p mvid-plugin`. `target-*` is
gitignored.

The repository may live on an exFAT volume. macOS then creates `._*`
AppleDouble files, which are gitignored. If a tool trips over them, run
`find . -name '._*' -delete`.

## The plugin on macOS: universal binary

Official Mumble builds for macOS up to 1.5 are **x86_64-only** and run under
Rosetta on Apple Silicon. Native arm64 builds are planned for a later
release (expected from 1.6). A process can only load a dylib of its own
architecture, so the plugin is always built universal and works with both:

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
scripts/build-plugin.sh          # -> dist/plugin/macos-universal/libmvid_plugin.dylib
lipo -info dist/plugin/macos-universal/libmvid_plugin.dylib
scripts/package-plugin.sh        # -> dist/mvid-<version>.mumble_plugin
```

- `build-plugin.sh` builds both targets, runs `lipo -create`, and signs the
  result: with `MVID_SIGN_IDENTITY` if it is set, ad hoc otherwise.
- `package-plugin.sh` takes whatever libraries are in `dist/plugin/*/` and
  writes the manifest entries. The universal dylib is listed for
  `macos/arm64`, `macos/x86_64`, `macos/x64` and `macos/universal`. Mumble
  compares its compile-time `MUMBLE_TARGET_ARCH` against these verbatim, and
  that value depends on how the Mumble build was configured.

To check which architecture your Mumble runs as, use Activity Monitor's "Kind"
column, or run `file /Applications/Mumble.app/Contents/MacOS/Mumble`.

To build the macOS app:

```sh
scripts/bundle-macos-app.sh --build              # universal (two libwebrtc downloads)
scripts/bundle-macos-app.sh --build --host-only  # faster, this Mac's arch only
scripts/install-dev-macos.sh                     # asks before copying anything
```

`--build` makes an optimized (`--release`) build, which is what users must
get: a debug `mvid-app` spends several times the CPU while showing video
(per-pixel work and rendering run unoptimized), and the script warns when
`--binary` points into a `debug/` directory. The release build reuses an
already extracted libwebrtc instead of downloading it again when it finds
one: `LK_CUSTOM_WEBRTC` if set, else `scripts/fetch-libwebrtc.sh`'s cache,
else the copy an earlier build (e.g. `cargo build -p mvid-app`) left in the
cargo target directory.

Debug builds optimize the UI and rendering dependencies (egui, epaint, wgpu;
`[profile.dev.package.*]` in the root `Cargo.toml`), so `cargo run -p
mvid-app` stays usable for testing video.

An ad-hoc signed app gets new TCC identities on every rebuild, so macOS asks
for camera and screen permission again. Reset the prompts with
`tccutil reset Camera io.github.gameonedev.mvid` and `tccutil reset ScreenCapture io.github.gameonedev.mvid`.

## The Swimble engine

In [Swimble](ARCHITECTURE.md#swimble-mode) the plugin loads
`swimble/libmvid_engine.dylib` from its bundle and runs the video stack in
Swimble's process. Build and package it on macOS:

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
scripts/build-plugin.sh          # -> dist/plugin/macos-universal/libmvid_plugin.dylib
scripts/build-engine.sh          # -> dist/plugin/macos-universal/libmvid_engine.dylib
scripts/package-plugin.sh        # -> dist/mvid-<version>.mumble_plugin (with swimble/)
scripts/check-plugin-binary.sh   # plugin exports / no webrtc / size / no initialisers
scripts/check-plugin-bundle.sh --engine dist/mvid-<version>.mumble_plugin
```

- `build-engine.sh` builds `cargo build -p mvid-engine-swimble --release`
  for both Apple targets, **on its own**: in a `--workspace` build, Cargo's
  feature unification would switch on mvid-app's `gui` and `updater` and
  link egui, wgpu and reqwest into the engine (the script fails if it finds
  them). It then `lipo`s the slices, runs `strip -x`, signs the result
  (`MVID_SIGN_IDENTITY`, else ad hoc; sign before packaging, because the
  bundle carries the engine's SHA-256) and copies the linked libwebrtc's
  `LICENSE.md` next to it. `MACOSX_DEPLOYMENT_TARGET` defaults to 12.3, as
  for the app.
- libwebrtc is needed once per target. The script uses an already extracted
  copy (`scripts/fetch-libwebrtc.sh`'s cache, or an earlier build's download
  in the target dir) and otherwise runs `scripts/fetch-libwebrtc.sh --target
  <triple>`, which keeps the zips in `~/.cache/mvid/libwebrtc`. With
  `--host-only` it builds only this Mac's architecture (then
  `LK_CUSTOM_WEBRTC` may name the one libwebrtc to use).
- On Linux, `scripts/build-engine.sh` builds
  `dist/engine/linux-<arch>/libmvid_engine.so` for tests and size
  measurements only; Swimble is a Mac app and `package-plugin.sh` never
  packages it.
- `package-plugin.sh` adds the engine when
  `dist/plugin/macos-universal/libmvid_engine.dylib` exists and fills its
  SHA-256 into the `<swimble>` block of `packaging/plugin/manifest.xml.in`.
  `MVID_PACKAGE_ENGINE=0` makes a lite bundle (exactly the plain Mumble
  bundle, no `<swimble>` block); `MVID_PACKAGE_ENGINE=1` fails when the
  engine is missing (the release workflow sets it).
- Try it in Swimble: install the bundle (Plugins ▸ Install Plugin…) and enable
  mvid. Swimble's plugin log (standard error of the Swimble process) shows
  the attach before `mumble_init` and the engine start; `mvid-plugin.log` in
  `$TMPDIR` shows the mode. To test the fallback, start Swimble with
  `MVID_ENGINE=0` in its environment (or point `MVID_ENGINE` at another
  build of the engine); the plugin then shows its "using the mvid companion
  app" page and behaves as in Mumble. Without a Mac, `cargo test -p
  mvid-plugin` (fake host, fake engine in C) and `cargo test -p
  mvid-engine-swimble` (fake host and fake plugin worker) cover the
  handshake, the fallback and the engine's UI and media paths.
- Sizes and the reasoning for shipping the engine inside the bundle (rather
  than as an on-demand `href` download) are in
  [ARCHITECTURE.md](ARCHITECTURE.md#swimble-mode-sizes-and-on-demand-download).
  Update the numbers there when the engine grows noticeably.

## Local end-to-end setup

### Option A: mvid-devserver (no Docker)

`mvid-devserver` is a minimal Mumble server written for these tests. It
supports channels, users, plugin data with a configurable rate limit, and
channel descriptions.

```sh
cargo run -p mvid-devserver -- --help      # listen address, rate limits, root description, ...
cargo run -p mvid-devserver                 # default: 127.0.0.1:64738
```

Then start **two** Mumble clients on the same machine:

```sh
# macOS
/Applications/Mumble.app/Contents/MacOS/Mumble --multiple &
/Applications/Mumble.app/Contents/MacOS/Mumble --multiple &
# Linux / Windows
mumble --multiple &
mumble --multiple &
```

In each client:

1. Install the bundle from `dist/`, or copy the library into the plugin
   directory.
2. Enable **mvid** in Settings → Plugins.
3. Connect to `127.0.0.1` with different user names. Each instance needs its
   own certificate, which the certificate wizard can create.
4. Start one app per Mumble instance. An app started without arguments
   connects to the *newest* discovery file, so two hand-started apps would
   both pick the same plugin (and the second connection replaces the first).
   With two instances, pass each app its target explicitly,
   `mvid-app --ipc <socket> --token <token>` (or the `mvid://open?...` line
   from that instance's discovery file), or start Mumble with
   `MVID_AUTOSTART=1` (see below) so each plugin starts its own app.
5. Join the same channel.

The plugin names its IPC socket per user and instance
(`mvid-plugin-<user>.sock`, `mvid-plugin-<user>-1.sock`, ...), so two
instances do not collide, and each writes its own discovery file
`<socket name>.url` (macOS: `~/Library/Caches/mvid/run/`, Linux:
`$XDG_RUNTIME_DIR/mvid/` or `~/.cache/mvid/run/`, Windows:
`%LOCALAPPDATA%\mvid\run\`).

To add the bridge, point a bridge config at the dev server and pin its
certificate (`--print-cert-hash` prints it). LiveKit itself is not needed for
discovery and token tests; token joins then fail at the SFU and the app falls
back to P2P.

```sh
cargo run -p mvid-devserver -- --print-cert-hash        # -> server_cert_sha1
cp crates/mvid-bridge/mvid-bridge.example.toml mvid-bridge.toml
# host = "127.0.0.1", server_cert_sha1 = "<hash>", public_url = "ws://127.0.0.1:7880"
MVID_LIVEKIT_API_SECRET=devsecret cargo run -p mvid-bridge -- -c mvid-bridge.toml gen-cert
cargo run -p mvid-devserver -- --root-description 'mvid:v1;h=<bridge hash>'
MVID_LIVEKIT_API_SECRET=devsecret cargo run -p mvid-bridge -- -c mvid-bridge.toml
```

### Plugin environment variables

Read from Mumble's environment when the plugin loads:

| Variable | Effect |
|---|---|
| `MVID_AUTOSTART=1` / `=0` | Launch `mvid-app` after connecting to a server if no app is connected (`1`), or never (`0`). Unset: the app's "Start mvid automatically when Mumble connects" setting decides, i.e. whether `<config dir>/mvid/autostart` exists (checked at every connect; `crates/mvid-plugin/src/config.rs`). Default: off; users start the app by hand and it finds the plugin through the discovery file |
| `MVID_APP=<path>` | App location: an executable, or a `.app` bundle on macOS |
| `MVID_LOG=<level>` | Level for `mvid-plugin.log`: `error` … `trace`, default `info` |
| `MVID_LOG_FILE=<path>` | Log file path. Default on Linux: `$XDG_STATE_HOME/mvid/mvid-plugin.log`, or `~/.local/state/mvid/mvid-plugin.log` (never the shared `/tmp`); on macOS and Windows: `<temp dir>/mvid-plugin.log` (`$TMPDIR` / `%TEMP%`, per user there) |
| `MVID_INSTALL_URL=<url>` | Where the "app not installed" chat-log hint points (default: the value set at build time, else none) |
| `MVID_ENGINE=<path>` / `=0` | Swimble only: load the engine from `<path>` instead of the bundle's `swimble/libmvid_engine.dylib`, or (`0`/`off`) do not load it and use the companion app (see [The Swimble engine](#the-swimble-engine)) |
| `MVID_ENGINE_CONNECT_GRACE_MS=<ms>` | Swimble only: how long a started engine may go without an authenticated IPC connection before the plugin stops it and falls back to the companion app (default 10000; tests) |

The app reads `MVID_DISCOVERY_DIR` (look for discovery files there instead of
the per-user default; for tests and debugging) and `RUST_LOG`.

The IPC socket is named `mvid-plugin-<user>.sock` (`-<n>` for further
instances), where `<user>` comes from `USER`, `USERNAME` or `LOGNAME`.

### Option B: real Murmur + LiveKit via Docker

```sh
cd deploy
cp .env.example .env && cp mvid-bridge.example.toml mvid-bridge.toml
# in mvid-bridge.toml: host = "mumble-server", and either
#   server_cert_sha1 = "<test Murmur's cert SHA-1>" or accept_invalid_cert = true
#   (the test Murmur's certificate is self-signed);
#   public_url = "wss://<LIVEKIT_DOMAIN>" (or ws://<LAN IP>:7880, see below)
# for a LAN-only test set rtc.use_external_ip: false and
# rtc.node_ip: <LAN IP> in livekit.yaml
docker compose build mvid-bridge
docker compose run --rm --no-deps mvid-bridge check-config
docker compose --profile test up -d --build
```

For a local test without public DNS, skip Caddy and point the bridge's
`public_url` at `ws://<LAN IP>:7880`. That also requires publishing 7880 for
the test.

### Rate-limit torture test

Set `pluginmessagelimit=1` and `pluginmessageburst=1`. That means the
`MUMBLE_CONFIG_PLUGINMESSAGELIMIT` and `...BURST` variables in compose, or
`mvid-devserver --plugin-message-limit 1 --plugin-message-burst 1`. P2P
negotiation must still complete, just slower (about 30 s). The automated
version is `cargo test -p mvid-e2e --test rate_limit`. Watch the plugin's log
(`MVID_LOG=debug`) for retransmits and pacer back-off. If a bridge is
running, lower its `[bridge] pacer_rate` / `pacer_burst` to 1 as well; it
does not back off by itself.

## Self-tests

- **Synthetic video.** `mvid-app --test-pattern` uses a moving test pattern
  as the screen source and starts sharing it right away, so no capture
  permission is needed. Combine with `--headless` (no window, runs until
  Ctrl-C) for automation.
- **Synthetic audio.** `mvid-app --test-tone` sends a stereo tone (440 Hz
  left, 660 Hz right, amplitude 0.25) as the screen share's computer audio
  instead of capturing the computer (no permission, no Mumble PID needed).
  `--test-pattern` alone shares no audio. The demo peer
  (`cargo run -p mvid-e2e --example demo_peer`) streams the tone with its
  test pattern (`--no-tone` turns it off) and prints the level of the audio
  it receives (muted, so it never plays your share back).
- **App without Mumble.** There is no fake-plugin flag in the binary. The
  integration tests play the plugin instead: they listen on an IPC socket,
  speak the plugin side of the protocol and relay signals between app
  controllers.
  - `cargo test -p mvid-app --test core_fake_plugin`: two controllers (as
    `mvid-app --headless` runs them) behind a fake plugin; A shares the test
    pattern, B is launched with `--watch` and must decode frames over P2P.
  - `cargo test -p mvid-app --test core_bridge`: bridge discovery, the trust
    prompt, root-tag trust and the sealed-token flow.
  - `cargo test -p mvid-app --test core_lifecycle`: send refusals, plugin
    shutdown, forwarded launch targets, unsolicited replies, the trust prompt
    queue, discovery files (stale file skipped, waiting for Mumble, new token
    picked up; through a temporary discovery directory), IPC version
    mismatch, and token refusals (`rate_limited` retries, `cert_required`
    fallback).
  - `cargo test -p mvid-app --test p2p_loopback`: two libwebrtc peers wired
    directly, no IPC; also the screen audio (the test tone must arrive as
    stereo: 440 Hz only on the left, 660 Hz only on the right, checked with
    a Goertzel filter, sender capped at 128 kbps).

  All of them use host candidates only and need no network or permission
  prompts.
- **Plugin without Mumble.** The plugin's tests run its logic against a mock of
  the Mumble API (`crates/mvid-plugin/src/mock.rs`), including sync gating and
  API timeouts.
- **Bridge integration.** `cargo test -p mvid-bridge --test loopback` runs
  `mvid_bridge::run` against an in-process TLS Mumble server built from
  `mvid-mumble`'s server parts. A client receives `bridge-hello`, sends
  `tok-req`, opens the sealed JWT and checks the claims. `--test webhook`
  covers the webhook endpoint.
- **Dev server.** `cargo test -p mvid-devserver` drives a real `DevServer`
  with `mvid-mumble`'s client.

The exact flags are listed by each binary's `--help`.

### End-to-end tests (mvid-e2e)

`crates/mvid-e2e` runs the real code paths minus the Mumble GUI. Its library
provides `mumble_api::ClientApi` (the plugin's `MumbleApi` over a real Mumble
connection, with `pump` turning connection events into the callbacks Mumble
would call), `node::PluginNode` (the production plugin `Worker` with its IPC
socket, transport and timers, loaded as `mumble_init` does) and
`fake_app::FakeApp` (a scripted app on the real IPC socket). The tests combine
these with `mvid-devserver` (Murmur's plugin-message rate limit), the real
`mvid-bridge` with a recording stand-in for LiveKit's RoomService, and the
real `mvid-app` controller:

| Test | What it covers |
|---|---|
| `presence_bridge` | Presence, signalling and the bridge without WebRTC: snapshots, probes and `hello`, `send_rejected` (`plugin_owned_signal`), bridge announcements, root-tag trust, sealed token and JWT claims, room removals on channel change; `late_app_gets_cached_bridge_hello` (an app connecting after the announcement gets the cached `bridge-hello`); `long_root_description_reports_unsynchronized_tag` |
| `rate_limit` | Devserver at 1 msg/s, burst 1: a large multi-chunk reliable signal (SDP-sized) still arrives intact through retransmits and pacer back-off (allowed up to 60 s) |
| `p2p_media` | Two real app controllers (what `mvid-app --headless` runs) behind two plugin workers; one shares the test pattern with the test tone, the other is started with `--watch` and must decode frames and the stereo tone over a direct WebRTC connection (host candidates only), and see `screen_audio` in its roster |
| `sfu_audio` | Two `SfuSession`s in a room of a real `livekit-server`: the test tone published as `ScreenshareAudio` must arrive as stereo only after subscribing (subscribe on watch), with Opus 2ch in the stats. Skipped unless `MVID_SFU_TEST_API_KEY` / `MVID_SFU_TEST_API_SECRET` (and `MVID_SFU_TEST_URL`, default `ws://127.0.0.1:7880`) point at a reachable server |
| `headless_binary` | The same with the built `mvid-app` executable in `--headless` mode (argument parsing, config, runtime, frame-stats log), two processes |

```sh
cargo test -p mvid-e2e --test presence_bridge
cargo test -p mvid-e2e --test rate_limit
cargo test -p mvid-e2e --test p2p_media
MVID_SFU_TEST_API_KEY=devkey MVID_SFU_TEST_API_SECRET=devsecret \
    cargo test -p mvid-e2e --test sfu_audio   # needs a livekit-server
cargo build -p mvid-app && cargo test -p mvid-e2e --test headless_binary
```

- **`headless_binary` needs the `mvid-app` binary** at
  `target/<profile>/mvid-app` in the same target directory. `cargo test
  --workspace` builds it (cargo builds a package's binaries for its
  integration tests). With `cargo test -p mvid-e2e` on a fresh target
  directory the binary is missing; the test then prints a note and passes
  without checking anything, so run `cargo build -p mvid-app` first. With
  `MVID_E2E_REQUIRE_APP_BINARY=1` (set in CI) a missing binary fails the
  test instead.
- **`-ObjC` on macOS.** Test binaries that link libwebrtc through the
  `mvid-app` library (in `mvid-e2e`: `p2p_media`; `headless_binary` only
  spawns the executable) need the `-ObjC` linker flag, or the process aborts
  with "unrecognized selector" when the codec factory is created.
  `cargo:rustc-link-arg` only applies to the package that emits it, so
  `crates/mvid-e2e/build.rs` repeats what `crates/mvid-app/build.rs` does.
  Any new crate whose tests link `mvid-app` needs the same build script.
- Everything runs on localhost with host candidates only: no network access,
  no STUN, no permission prompts. Tests that receive screen audio mute it
  (`StreamGain { muted: true }`) so nothing plays out loud; the output device
  still opens.

### Screen-share audio: manual checks

The design is in [design/audio-streaming.md](design/audio-streaming.md).
What automated tests cannot cover:

- **macOS picker.** Share with real clicks once: a display (all sound but
  Mumble and mvid), a window and an application (macOS 15.2+: only that
  app's sound), and switch the shared content from the menu-bar picker
  while sharing (the audio follows). Play something in Mumble (e.g. its
  audio wizard) and in mvid (watch a stream with sound): neither may reach
  the viewers.
- **macOS permission.** An ad-hoc signed dev build can lose the System
  Audio Recording grant on every rebuild (`tccutil reset All` for the
  bundle id resets it). A blocked tap delivers silence; mvid then says
  "macOS blocked system audio recording…" once and shares video only.
- **Windows.** Process loopback excludes only Mumble's process tree. With
  mvid started by the plugin (a child of `mumble.exe`) check that the
  streams you watch are not sent back; with mvid started by hand, check
  that their playback is muted while you share with audio and that the
  notice appears once.
- **Linux.** PulseAudio and PipeWire (pipewire-pulse), and Mumble from
  Flatpak (excluded by name, its PID is inside the sandbox).
- **Old plugin.** An app with a plugin that does not send `mumble_pid` shares
  a whole screen without sound and says computer audio is paused until the
  plugin connects or is updated.
- **Mumble restart while sharing.** Quit and restart Mumble during a
  whole-screen share: audio pauses when the plugin disconnects and resumes
  (excluding the new Mumble process) after its Welcome; viewers never hear
  the voice chat.
- **First share, permission prompt.** `tccutil reset AudioCapture`, then share
  a display while music plays and wait >5 s before clicking Allow: a single
  "receives only silence" notice, then audio starts within ~5-10 s without
  re-sharing (the tap is rebuilt with back-off while it reads only zeros).

## Packaging and release

| Artifact | Command |
|---|---|
| `.mumble_plugin` | `scripts/build-plugin.sh` on each OS (plus `scripts/build-engine.sh` on macOS for Swimble), collect into `dist/plugin/<os>-<arch>/`, then `scripts/package-plugin.sh` (`MVID_PACKAGE_ENGINE=0` for a lite bundle without the Swimble engine) |
| macOS app | `scripts/bundle-macos-app.sh --build`. Set `MVID_SIGN_IDENTITY` and `MVID_NOTARY_*` for signed, notarized builds. |
| Windows installer | `scripts/stage-notices.sh --app dist/notices`, then `packaging/windows/mvid-app.iss` (Inno Setup) |
| Linux | `packaging/linux/README.md` (AppImage / deb); releases ship a tarball |
| Bridge image | `docker build -f deploy/bridge.Dockerfile .` |
| License files | `scripts/stage-notices.sh [--app] [--strict] <dir>`: `LICENSE`, `THIRD_PARTY_NOTICES.md`, the cargo-about report `THIRD_PARTY_LICENSES.html` (if generated; `--strict` or `MVID_STRICT_NOTICES=1` requires it) and, for the app, libwebrtc's `LICENSE.md` as `LICENSE-libwebrtc.md` and `packaging/notices/webrtc-sys-NOTICE.md` as `NOTICE-webrtc-sys.md`. The plugin bundle and macOS app scripts call it themselves. Generate the report with `cargo about generate --locked --workspace -o THIRD_PARTY_LICENSES.html about.hbs`. When `webrtc-sys` is upgraded, refresh `packaging/notices/webrtc-sys-NOTICE.md` from the new crate's `NOTICE.md`. |

`scripts/build-plugin.sh` compiles `MVID_INSTALL_URL` into the plugin
(default `https://github.com/GameOneDev/mvid/releases/latest`; set it to an
empty string for no link).

CI (`.github/workflows/ci.yml`) runs rustfmt, shellcheck and config syntax
checks, clippy and tests of the core crates on macOS, Linux and Windows, the
plugin binary gates (`scripts/check-plugin-binary.sh`: exports only
`mumble_*`/`swimble_plugin_*`, no libwebrtc linked or inside, size budget,
no static initialisers on macOS) on macOS and Linux, the lite and engine
bundle checks on Linux (with a stand-in engine), the whole workspace (app and
end-to-end tests) on all three, a release build of the Swimble engine
packaged into a test bundle on macOS, and cargo-deny.
`.github/workflows/release.yml` runs on `v*` tags, or manually from the
Actions tab (check "create release" to have it create the `v<v>` tag on the
built commit and the draft once every build succeeds): it builds the plugin for
every platform and the Swimble engine (macOS universal) and packages one
`.mumble_plugin` with the engine in `swimble/`, the macOS app (signed and
notarized when the secrets exist), the Windows installer and zip, a Linux app
tarball, Linux bridge binaries (x86_64, aarch64), the cargo-about crate
license report, optionally the bridge container image for ghcr.io (release
runs only), and `SHA256SUMS`, and creates a draft GitHub release. Secrets are
passed only to the certificate import, signing and notarization steps, never
to steps that run cargo. Artifact file names carry the full version
(`0.2.0-rc.1`); only X.Y.Z-suffix versions are marked as prereleases,
because the plugin's install link (`/releases/latest`) skips prereleases.

### Release assets are a contract (updaters)

Installed copies update themselves from these release assets
([design/auto-update.md](design/auto-update.md)), so their names and layout
must not change:

| Asset | Used by |
|---|---|
| `mvid-<v>.mumble_plugin` | the plugin (Mumble's plugin updater downloads it) |
| `mvid-<v>-macos.zip`, one top-level `mvid.app` (`ditto -c -k --keepParent`) | the app on macOS |
| `mvid-app-<v>-setup.exe` | the app on Windows (run with `/SILENT … /MVIDRELAUNCH=1`) |
| `mvid-app-<v>-linux-x86_64.tar.gz`, one top-level `mvid-app-<v>-linux-x86_64/` with `mvid-app` | the app on Linux |
| `SHA256SUMS` (`sha256sum -- *` over all assets) | the app: no install without a matching entry |

The tag is `v<v>` and `<v>` is the version inside every artifact (`mvid-app
--version` prints `mvid-app <v>`, which the updater checks before
replacing anything; the macOS bundle's `CFBundleShortVersionString` is the
numeric `X.Y.Z`). Download URLs must be
`https://github.com/GameOneDev/mvid/releases/download/v<v>/<name>`. Drafts
are invisible to the updaters; publish a release only when all assets are
there. Renaming an asset or changing the zip/tarball layout breaks the
updater of every installed copy: ship both names for at least one release
first. The names live in `crates/mvid-proto/src/release.rs`.

Testing the updaters without GitHub: `cargo test -p mvid-proto -p
mvid-plugin -p mvid-app` covers both against local servers
(`crates/mvid-app/tests/update_flow.rs`, the plugin's `https.rs` tests).
For a manual run, a debug build of the app takes `MVID_UPDATE_API=<url of a
release JSON>` (and `MVID_UPDATE_DOWNLOAD_BASE=<url>` for the asset URLs in
it) and then allows `http://127.0.0.1` / `localhost`; release builds ignore
both. Only the window app checks for updates; `--headless` never does.

## Conventions

- **No panics across FFI.** Every `extern "C"` entry point catches unwinds and
  returns an error code.
- **No blocking in Mumble callbacks.**
- **Logging** with `tracing`. The plugin also mirrors important events to
  Mumble's log through `log()`.
- **Pin LiveKit crates exactly.** They break APIs between minor versions.
  Commit `Cargo.lock`.
- **Licensing.** Keep the dependency licenses inside `deny.toml`
  (`cargo deny check`).
