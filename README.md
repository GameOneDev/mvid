# mvid: video chat and screen sharing for Mumble

[![CI](https://github.com/GameOneDev/mvid/actions/workflows/ci.yml/badge.svg)](https://github.com/GameOneDev/mvid/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

mvid adds **camera video** and **screen sharing** to [Mumble](https://www.mumble.info/)
for the people in your channel. Voice stays in Mumble, untouched. Join a
channel, click **Share screen** or **Camera**, and everyone in that channel who
has mvid can watch.

<!--
  Screenshot placeholder: add docs/images/screenshot.png and uncomment.
  ![mvid app showing a shared screen and a camera tile next to Mumble](docs/images/screenshot.png)
-->

> **Status: alpha (0.1.0).** Tested on macOS with a real Mumble 1.5 client, in
> both direct (P2P) and server (SFU) mode. Windows and Linux builds are
> produced by CI but have not been tested by hand yet. Expect rough edges and breaking
> changes until 1.0. Bug reports are very welcome.

## How it works

mvid has two parts on each user's computer, plus an optional server part:

1. **The Mumble plugin** (`mvid-plugin`). It runs inside Mumble, sees who is
   in your channel, and exchanges small signalling messages with the other
   mvid users through Mumble's plugin-data channel. It contains no media code.
2. **The mvid app** (`mvid-app`). A small native window that captures your
   screen or camera, encodes and decodes video with WebRTC (libwebrtc), and
   shows the streams. It talks to the plugin over a private, token-protected
   local connection.
3. **Optional: mvid-bridge + LiveKit** (server admins). A Mumble bot that hands
   out access tokens for a [LiveKit](https://livekit.io/) SFU, scoped to the
   user's current Mumble channel.

**In [Swimble](https://github.com/GameOneDev/Swimble)** (a native macOS Mumble
client), the same plugin bundle runs mvid's video engine inside Swimble
instead: no companion app, with Swimble's own settings page, buttons, prompts
and video windows. Swimble and Mumble users watch each other as usual. See
[docs/USER.md](docs/USER.md#mvid-in-swimble-macos).

```
Mumble ─▶ mvid-plugin ⇄ (local IPC) ⇄ mvid-app ══ WebRTC ══▶ peers                (P2P)
                                          ╚═════ WebRTC ══▶ LiveKit ◀─ mvid-bridge (SFU)
```

- **Direct mode (P2P)** works on any Mumble server, with no server changes.
  The apps connect directly to each other; the WebRTC offer/answer travels as
  Mumble plugin messages.
- **Server mode (SFU)** is used automatically when the server admin runs
  mvid-bridge and LiveKit. Each sharer uploads once, any number of people can
  watch, and users do not see each other's IP addresses.

Why a separate app instead of a window inside Mumble? Mumble's plugin API has
no UI functions, official builds link Qt statically, and on macOS camera and
screen-recording permissions belong to the app that asks for them. See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#why-a-companion-app-instead-of-a-window-inside-mumble).

## Features

- Screen sharing and camera video, per Mumble channel. Video never crosses
  channel boundaries: leaving the channel stops everything. On macOS you pick
  a display or a window in the system picker; on Linux capture goes through
  X11 or the Wayland desktop portal; on Windows the primary screen is shared.
- Watch on demand: nothing is sent until someone clicks **Watch**. Several
  streams show as tiles; click one to enlarge it.
- The app's roster mirrors your Mumble channel and shows who has mvid and who
  is sharing. Mumble's chat log announces new screen shares.
- Direct P2P mode with no server setup, or an SFU bridge for larger channels,
  chosen automatically.
- Channel-scoped, short-lived LiveKit tokens, sealed to the requesting app so
  other plugins on the client cannot use them. The bridge removes users from
  a room when they leave the Mumble channel.
- Trust on first use for bridges, or zero-prompt trust when the admin
  publishes the bridge's certificate hash in the root channel description.
- Works within Mumble's plugin-message rate limits (pacing, chunking and
  retransmission).
- The app finds the plugin in your running Mumble on its own; optional
  autostart of the app from the plugin (`MVID_AUTOSTART=1`).
- Written in Rust. One `.mumble_plugin` bundle covers Windows x64, Linux x64
  and arm64, and macOS (Apple Silicon and Intel, including Intel Mumble under
  Rosetta).

## Install (users)

Everyone who wants to watch or share needs **both** the plugin and the app,
plus a **Mumble 1.5 or newer** client (the plugin uses Mumble's plugin API
1.2).
Download them from the [Releases page](https://github.com/GameOneDev/mvid/releases).

1. **Plugin:** download `mvid-<version>.mumble_plugin` and open it with Mumble
   (double-click it, or in Mumble use **Settings → Plugins → Install plugin…**).
2. **Enable it:** in **Settings → Plugins**, tick **Enable** next to **mvid**
   and click **OK**. Mumble disables newly installed plugins by default.
3. **App:**
   - **macOS 12.3+:** unzip `mvid-<version>-macos.zip` and move **mvid.app** to
     **Applications**. Early builds may not be notarized; if macOS refuses to
     open it, right-click the app and choose **Open**.
   - **Windows 10/11:** run `mvid-app-<version>-setup.exe` (no admin rights
     needed), or unzip the portable `mvid-app-<version>-windows-x64.zip`.
   - **Linux (x86_64):** unpack `mvid-app-<version>-linux-x86_64.tar.gz` and put
     `mvid-app` on your `PATH` (for example `~/.local/bin/mvid-app`). The
     prebuilt app is built on Ubuntu 24.04 and needs glibc 2.39 or newer
     (Ubuntu 24.04, Debian 13, Fedora 40 or later); on older systems build
     it from source.

Install the plugin and the app from the **same release**: the app refuses a
plugin with a different IPC version.

The full guide, including macOS permissions and troubleshooting, is
[docs/USER.md](docs/USER.md).

## Quick start

1. Start Mumble with the plugin enabled and connect to a server.
2. Start the mvid app (Dock, Start menu, application menu, or `mvid-app`). It
   connects to the plugin by itself; the status line shows
   "Plugin: connected".
3. Join a channel with someone else who has mvid. They appear in the app's
   roster as mvid-capable.
4. Click **Share screen** or **Camera**. The other person clicks
   **Watch screen** / **Watch camera** next to your name.
5. On macOS, allow mvid under **System Settings → Privacy & Security** (Screen
   & System Audio Recording, Camera) the first time.

## For server admins

mvid needs nothing on the Mumble server for direct mode. To offer server mode
(better for bigger channels, and no IP addresses shared between users), run
mvid-bridge and LiveKit next to your Murmur with the Docker Compose setup in
[`deploy/`](deploy/). The full guide, covering the bot certificate, the root
channel trust tag, ports, TURN on 443 and rate limits, is
[docs/ADMIN.md](docs/ADMIN.md).

## Privacy

- **Direct mode reveals IP addresses.** In P2P mode the people you exchange
  video with learn your IP address, and you learn theirs. The app asks for
  your consent before the first direct connection: **Connect this time**
  allows direct connections on that server until you close mvid, **Always
  allow** remembers it for every server (you can reset it in the settings).
  Without consent no direct connection is made. The
  app also uses a public STUN server (`stun.l.google.com` by default; change
  `ice_servers` in the config) to find its public address. A TURN relay can
  be configured instead.
- **Server mode hides users from each other.** With mvid-bridge, video goes
  through the LiveKit SFU; other users see only the SFU's address, not yours.
  The server admin's SFU does see your IP address and carries your video
  (it does not record it unless the admin sets that up separately).
- **Trusting a bridge.** If the admin published the bridge's certificate hash
  in the root channel description, mvid trusts that bridge automatically.
  Otherwise it asks once per server. Only say yes if you trust that server's
  admin.
- mvid only ever streams to people in your current Mumble channel who
  explicitly ask to watch.

## Known limitations

- **Alpha.** Only macOS has been tested by hand with real Mumble (1.5) in P2P
  and SFU mode. Windows and Linux builds are untested; so are Wayland screen
  capture on most compositors and the official notarized macOS Mumble's
  library validation with a third-party plugin.
- **Slow start on strict servers.** Mumble rate-limits plugin messages. With
  the strictest Murmur setting (1 message/s), negotiating a direct stream can
  take about 30 seconds. Server mode and normal limits are much faster.
- **No audio from the app.** mvid sends video only; talk through Mumble.
- **No window or monitor choice on Windows.** Screen sharing on Windows
  always captures the primary screen.
- **Direct mode scales poorly.** A sharer uploads one stream per viewer and
  serves at most 4 direct viewers by default (`p2p_max_viewers`).
- **Local IPC caveats.** When the plugin autostarts the app, the IPC token is
  passed on the command line, where other local processes can see it. On
  Linux the IPC uses an abstract socket that another local user could occupy
  (denial of service only); on Windows the named pipe has no same-user check.
- **No Linux arm64 app and no AppImage/deb yet** (the plugin supports arm64).

## Building from source

Requirements: Rust stable 1.92 or newer. Building `mvid-app` downloads a
prebuilt libwebrtc (115–280 MB per target) and, on Linux, needs clang 21+ and
the packages listed in [packaging/linux/README.md](packaging/linux/README.md).

```sh
git clone https://github.com/GameOneDev/mvid.git && cd mvid

# Plugin, bridge and libraries (no libwebrtc, fast)
cargo test -p mvid-proto -p mvid-mumble -p mvid-plugin -p mvid-engine-abi -p mvid-bridge -p mvid-devserver

# Plugin bundle for this platform -> dist/mvid-<version>.mumble_plugin
scripts/build-plugin.sh && scripts/package-plugin.sh

# Companion app
cargo build --release -p mvid-app

# Everything, including the end-to-end tests
cargo test --workspace
```

macOS app bundle: `scripts/bundle-macos-app.sh --build`. Swimble engine
(macOS, packaged into the plugin bundle): `scripts/build-engine.sh` before
`scripts/package-plugin.sh`. Windows installer:
[packaging/windows/README.md](packaging/windows/README.md). Development setup,
local multi-client testing with the bundled dev server, and packaging details
are in [docs/DEVELOPING.md](docs/DEVELOPING.md). Contributions are welcome, see
[CONTRIBUTING.md](CONTRIBUTING.md).

## Documentation

| Doc | For |
|---|---|
| [docs/USER.md](docs/USER.md) | Installing and using mvid |
| [docs/ADMIN.md](docs/ADMIN.md) | Deploying mvid-bridge + LiveKit next to Murmur |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Components, data flows, design decisions |
| [docs/PROTOCOL.md](docs/PROTOCOL.md) | Plugin-data signals, framing, reliability, IPC, tokens, trust model |
| [docs/DEVELOPING.md](docs/DEVELOPING.md) | Building, testing, local multi-client setup, packaging |

## License

mvid is licensed under the [MIT license](LICENSE).

Binary releases include third-party code under other licenses, notably
libwebrtc (BSD-3-Clause plus a patent grant, with its bundled components), the
LiveKit Rust SDK (Apache-2.0) and files from the Mumble project
(BSD-3-Clause). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

mvid is not affiliated with the Mumble project or with LiveKit, Inc. "Mumble"
and "LiveKit" are used only to describe compatibility.
