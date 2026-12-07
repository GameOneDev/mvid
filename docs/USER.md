# User guide

mvid lets people in the same Mumble channel share their **screen** or
**camera** with each other. A screen share can carry the sound your computer
plays, never your Mumble voice chat. Voice stays in Mumble
exactly as before.

It has two parts. Install both:

1. **The Mumble plugin** (`mvid-<version>.mumble_plugin`). It runs inside
   Mumble and coordinates with the other people in your channel.
2. **The mvid app.** A small window that shows the video and does the capture.
   You start it yourself, like any other program, and it connects to the
   plugin in your running Mumble automatically (see [Use](#use)). It is a
   separate program.

Everyone who wants to watch or share needs both, with Mumble 1.5 or newer
(plugin API 1.2). The Mumble server needs nothing special; it must be
version 1.4 or newer.

**Using Swimble on a Mac?** Then you only need the plugin: the same
`mvid-<version>.mumble_plugin` brings its video engine along, and everything
appears inside Swimble's own windows. See [mvid in Swimble](#mvid-in-swimble-macos).

## Install

### 1. The plugin

1. Download `mvid-<version>.mumble_plugin`.
2. Double-click it, or in Mumble go to **Settings → Plugins → Install plugin…**
   and choose the file. Confirm the installation.
3. **Enable it:** open **Settings → Plugins**, tick **Enable** next to
   **mvid**, and click **OK**. Mumble disables new plugins by default. A
   disabled plugin cannot send or receive anything, so others will not see you
   as mvid-capable.

One bundle covers Windows (x64), Linux (x64 and arm64) and macOS (Apple
Silicon and Intel, including the Intel build of Mumble running under Rosetta).

### mvid in Swimble (macOS)

[Swimble](https://github.com/GameOneDev/Swimble) is a native macOS Mumble
client that can run plugins like mvid natively. In Swimble you install only
the plugin; **no mvid app is needed**, and Swimble users and Mumble users
watch each other as usual (direct and server mode).

1. Install `mvid-<version>.mumble_plugin`: **Plugins ▸ Install Plugin…** in
   the menu bar, the **Install Plugin…** button in **Settings ▸ Plugins**, or
   drag the file onto a server window. Swimble checks the video engine inside
   the bundle against its checksum.
2. Enable **mvid** in **Settings ▸ Plugins**. The first time, Swimble shows a
   trust sheet with the file's path, SHA-256, signature and what mvid asks
   for: UI, storage, secrets (your TURN password), video, notifications,
   prompts, and screen, camera and computer-audio capture. You can untick
   items; mvid then does without that feature.

How it looks:

- **Share and watch** from the server window's voice HUD: **Share Screen** /
  **Stop Screen**, **Camera** / **Stop Camera**, a viewer count while you
  share, and **Viewer**. Right-click a user for **Watch screen**, **Watch
  camera** or **Stop watching**; an icon next to a name shows who is
  sharing.
- **Video** opens in a Swimble window, one tile per stream (and your own
  preview), each with **Stop** and, for screens with computer audio, a
  volume slider and mute. A hidden tile stops decoding until you show it
  again.
- **Settings** are on mvid's page in **Settings ▸ Plugins**: the same choices
  as the app's ⚙ Settings (quality, camera, direct connections, relay,
  TURN, advanced video settings, log level), except autostart and updates,
  which do not apply. They are stored by Swimble, separately from the mvid
  app's `config.toml`.
- **Questions** (allow direct connections, trust a video bridge, help relay)
  appear as Swimble sheets titled "mvid asks".
- **macOS permissions** (screen recording, camera, system audio) are asked
  for **Swimble**, not mvid, because mvid runs inside Swimble. While you
  share, Swimble shows its sharing indicator; its **Stop** ends the share.
- A status chip in the window shows "mvid" and how many streams are live.

If mvid cannot start its engine in Swimble (for example a damaged
bundle, a bundle without the engine, or another plugin that already loaded
its own copy of WebRTC), its page in
**Settings ▸ Plugins** says *"Native video unavailable: … ; using the mvid
companion app."* mvid then works exactly as in Mumble: install and start the
mvid app (below). After updating the plugin, restart Swimble.

### 2. The app

| OS | Install |
|---|---|
| macOS 12.3+ | Open `mvid-<version>-macos.zip` and move **mvid.app** to **Applications** (or `~/Applications`). |
| Windows 10/11 | Run `mvid-app-<version>-setup.exe` (no admin rights needed), or unpack the portable zip. **Share screen** opens mvid's picker: any screen or one window, with previews. |
| Linux | Unpack `mvid-app-<version>-linux-x86_64.tar.gz` and put `mvid-app` on your `PATH`, e.g. `~/.local/bin/mvid-app` (that is where "start with Mumble" looks). Needs glibc 2.39+ (Ubuntu 24.04, Debian 13, Fedora 40 or later); otherwise build from source. |

**How the app finds Mumble.** While Mumble runs with the plugin enabled, the
plugin keeps a small private file with its connection details (one file per
Mumble instance, readable only by you):

| OS | Directory |
|---|---|
| macOS | `~/Library/Caches/mvid/run/` |
| Linux | `$XDG_RUNTIME_DIR/mvid/`, or `~/.cache/mvid/run/` without `XDG_RUNTIME_DIR` |
| Windows | `%LOCALAPPDATA%\mvid\run\` |

The app reads the newest usable file there when it starts, and keeps looking
every 2 seconds while Mumble is not running yet. On macOS and Linux it ignores
the directory and files if other users could read or change them (they must
be yours, `0700` / `0600`); on Windows `%LOCALAPPDATA%` is private by default.

**Optional: start the app automatically.** In the app, open **⚙ Settings**
and tick **Start mvid automatically when Mumble connects**. From then on the
plugin starts the app itself each time Mumble connects to a server (if no app
is connected yet). The setting is a small file the app writes and the plugin
checks at every connect: `~/Library/Application Support/mvid/autostart`
(macOS), `$XDG_CONFIG_HOME/mvid/autostart` or `~/.config/mvid/autostart`
(Linux), `%APPDATA%\mvid\autostart` (Windows); delete it to turn autostart
off without the app. The environment variable `MVID_AUTOSTART` in Mumble's
environment overrides the setting: `MVID_AUTOSTART=1` always starts the app,
`MVID_AUTOSTART=0` never does. The plugin looks for the app in
`/Applications` and `~/Applications` on macOS (otherwise it asks macOS to
find **mvid**), `%LOCALAPPDATA%\Programs\mvid` and `%ProgramFiles%\mvid` on
Windows, and on `PATH` and in `~/.local/bin` on Linux; `MVID_APP=<path>`
points it elsewhere. While the setting is on, the app also writes its own
location into the file (`app=…`, refreshed each time you open it), and the
plugin starts that copy if it still exists. So an app you run from a
download or build folder (for example `dist/mvid.app`) works too, as long as
you have opened that copy once with the box ticked; open it again after
moving it. `MVID_APP` still wins. If it cannot start the app, it says so once in Mumble's
chat log (with a download address if the build or `MVID_INSTALL_URL`
provides one).

### macOS permissions

The first time you share, macOS asks for permission:

- **Screen sharing:** System Settings → Privacy & Security → **Screen & System
  Audio Recording** → allow **mvid**. macOS may ask you to quit and reopen
  mvid.
- **Computer audio** (when you share your screen with audio): the same
  **Screen & System Audio Recording** entry covers it ("System Audio
  Recording Only" is enough for the sound). If macOS blocks it, mvid shares
  the picture without sound and says so once. A self-built (ad-hoc signed)
  mvid can lose this permission after every rebuild; allow it again.
- **Camera:** System Settings → Privacy & Security → **Camera** → allow
  **mvid**.

These permissions belong to **mvid**, not to Mumble. Mumble itself never gets
access to your camera or screen.

On Linux with Wayland, the desktop shows its own screen picker every time you
share. That is normal.

## Use

- **Start the app.** Start mvid from the Dock, Applications, the Start menu
  or your application menu, before or after Mumble. It connects to the
  plugin by itself (status line "Plugin: connected"). Until Mumble runs with
  the plugin enabled it shows "Plugin: waiting for Mumble". When you connect
  to a server while the app is not running, the plugin reminds you in
  Mumble's chat log: "video and screen sharing is available. Start the mvid
  app (it connects to this plugin automatically). To have Mumble start it for
  you, tick "Start mvid automatically when Mumble connects" in the app's
  settings." Plugin lines in the chat log are plain text; there is nothing to
  click.
- **See who has mvid.** When you join a channel, the plugin finds the other
  mvid users. The app's roster mirrors your Mumble channel and marks who has
  mvid and who is sharing.
- **Share.** In the app, click **Share screen** (choose a screen or window) or
  **Camera**. When you share your screen, the people in your channel see
  "Alice started sharing their screen." in Mumble's chat log (with "Start the
  mvid app to watch" added for people whose app is not running).
  While the mvid window is in the background, your own preview pauses (the
  tile says you are streaming; stats stay visible); the stream itself and
  other people's videos go on.
- **Computer audio.** A screen share includes the sound your computer plays,
  (turn it off with **⚙ Settings → Share computer audio when
  sharing my screen**):
  - sharing a **whole screen**: everything your computer plays, **except
    Mumble** (nobody hears their own voice back) **and mvid itself** (the
    streams you watch are not sent back);
  - sharing **one window or app** (macOS 15.2 or later, or Windows with
    mvid's picker): only that app's sound (on Windows: the window's program
    and the processes it started);
  - a **camera** never carries computer audio.
  The roster and the video tile show 🔊 next to a screen share that has
  audio. If sound cannot be shared (older system, permission blocked, an
  old mvid plugin, a window whose app cannot be identified), the picture is
  shared without it and mvid tells you once.
- **Watch someone.** In the roster, click **Watch screen** or **Watch camera**
  next to their name, in both modes. Video is sent (and in server mode,
  received from the server) only while you actually watch. Click a tile to
  enlarge it. The sound of a screen share plays through mvid while you
  watch it and stops when you stop watching; right-click the video for
  **Mute stream audio** and **Volume** (0–200 %, kept until you close mvid;
  the slider follows loudness: 50 % is about -18 dB, 5 % nearly silent,
  above 100 % it amplifies up to 2x).
- **Video stats.** Right-click a video (yours or someone else's) and choose
  **Show video stats**: a small overlay shows resolution and frame rate,
  bitrate, codec, packet loss, jitter, ping (round trip to the server in SFU mode, to the other person in P2P; "<1 ms" on a local network), dropped frames, the
  network path (direct `host`/`srflx`/`relay`, or the server), for a screen
  share with sound an audio line ("audio opus 2ch · 128 kbps · -18 dB") and, for your
  own video, what limits the encoder (bandwidth or CPU) and which encoder is
  used. Your own preview lists every connection that carries it (the
  server, and each direct viewer; with several, two lines each, and
  "… more lines (enlarge the video)" when the tile is too small). If nobody
  receives your video yet, it says "not sent to anyone yet". The numbers
  refresh every second. **⚙ Settings → Advanced → Show video stats on all
  videos** (also in the **☰** menu) turns it on everywhere.
- **Stop.** Click **Stop** (or **Stop all**). Leaving the channel also stops
  everything: video never crosses channel boundaries.
- **Quit.** Close the app window. Closing Mumble (or disabling the plugin)
  also stops sharing and closes the app. If Mumble crashes instead, an app
  you started yourself goes back to "waiting for Mumble" and reconnects when
  Mumble is running again.

## Settings

Click **⚙ Settings** in the top bar (also in the **☰** menu, and in the
right-click menu of a video). Changes apply at once and are saved.

- **Video quality**, separately for screen sharing and the camera:
  **Auto (recommended)**, **Data saver**, **Balanced** or **Best quality**.
- **Screen sharing is optimised for** **Text & slides (sharp)** or **Video &
  motion (smooth)**. The full effect (libwebrtc's screen-content mode)
  applies the next time you start sharing; the frame rate and what to give up
  first change at once.
- **Share computer audio when sharing my screen** (on by default): see
  [Computer audio](#use). Turning it off stops the sound of a running share
  at once (the picture goes on); turning it on applies the next time you
  share.
- **Encode my screen on the graphics card** (Windows, on by default): screen
  shares are captured, converted and encoded as H.264 on the GPU (NVIDIA,
  AMD or Intel hardware encoder) instead of the processor, which allows high
  frame rates at large sizes. Without a usable hardware encoder mvid encodes
  on the processor as before. Applies the next time you share.
  It uses **AV1** when the GPU has an AV1 encoder (NVIDIA RTX 40, AMD RX
  7000, Intel Arc or newer; sharper at the same bitrate), otherwise
  **H.264**. Put H.264 above AV1 in the screen's codec list (**Advanced**,
  marked **GPU**) to prefer it; viewers decode AV1 on the processor, which
  costs them more at very high frame rates.
  When short of bandwidth (and that setting is not **Keep resolution**) it
  lowers the picture size only while the connection holds the bitrate well
  under your maximum, and returns to full size once it recovers; at your
  maximum bitrate your size and frame rate settings are kept.
  `MVID_GPU_ENCODE=0` in mvid's environment turns it off;
  `MVID_SCREEN_CAPTURE=webrtc` forces the older screen capture.
- **Which camera** to use (by name; **↻** looks again after plugging one in).
- **Extra buffering** (while watching; off by default): holds received
  video and sound 100 ms to 1 s longer before showing it, so short network
  hiccups do not show as stutter, at the cost of that much more delay.
  Applies at once, to direct and video-bridge streams.
- **Keep screen awake while watching** (on by default): while somebody
  else's video is on screen, the display does not dim, sleep, start the
  screensaver or lock for inactivity, like in other video players. Your own
  preview does not count; a few seconds after no remote video is visible
  (stopped watching, window minimized or covered) the screen may sleep
  again. macOS: a power assertion (`pmset -g assertions` lists it as
  "mvid: watching video"); Windows: a display power request
  (`powercfg /requests`); Linux: the desktop's screensaver inhibit over
  D-Bus (or the desktop portal).
- **Start mvid automatically when Mumble connects** (see above). Greyed out
  when mvid cannot save settings; the window then says so at the top
  (changes still apply until you close mvid).
- **Check for mvid updates automatically** (on by default) and **Check now**:
  see [Updates](#updates). When on, mvid asks GitHub for the latest release
  about 15 seconds after it starts and then every 6 hours. When off, mvid
  never contacts GitHub by itself; **Check now** still works. The line below
  says what was found (up to date, a new version, or what went wrong).
- **Direct connections:** shows whether mvid asks before connecting directly,
  and **Ask me again** forgets an earlier "Always allow" or "Connect this
  time".
  - **Most direct viewers** (1–16, default 4): how many people can watch each
    of your streams directly at once.
  - **Help relay streams to others** (off until you agree) and **Relay to at most**
    (0–8, default 2): pass streams you watch directly on to other viewers, so
    the sharer does not have to send everyone their own copy. See
    [Relaying](#relaying-in-larger-channels-direct-mode).

What the presets mean:

| | Max size | Frame rate (text / motion) | Max bitrate |
|---|---|---|---|
| Screen · Auto | 1080p | 15 / 30 fps | 2.5 Mbit/s |
| Screen · Data saver | 720p | 10 / 15 fps | 0.8 Mbit/s |
| Screen · Balanced | 1080p | 15 / 24 fps | 1.5 Mbit/s |
| Screen · Best quality | 1440p | 30 fps | 5 Mbit/s |
| Camera · Auto | 720p | 30 fps | 1.5 Mbit/s |
| Camera · Data saver | 360p | 15 fps | 0.35 Mbit/s |
| Camera · Balanced | 540p | 24 fps | 0.8 Mbit/s |
| Camera · Best quality | 720p | 30 fps | 2.5 Mbit/s |

Screen shares prefer VP9 (sharper text for the same data), falling back to
VP8; cameras use VP8. Text keeps the resolution and drops frames when the
network is short; motion and the camera keep the frame rate and lower the
resolution instead.

**Advanced** (collapsed): per stream the maximum resolution, frame rate (up
to 360 fps) and
bitrate, the codec order (only codecs this computer can encode are listed),
what to give up first when short of bandwidth, and simulcast (server mode
only: several sizes at once, so the server can give each viewer what their
connection handles). Changing any of them shows the quality as **Custom**
(putting the values back, the codec order included, shows the preset
again); **Reset quality settings to defaults** puts both streams back to
Auto and keeps the text/motion choice, the stats switch and "keep screen
awake". Also there: stats on
all videos, the STUN/TURN servers for direct connections, and the log level
(`RUST_LOG`, if set, wins). The app writes its log to the terminal it was started from;
on Windows it opens no console window of its own, so to read the log start
`mvid-app.exe` from Command Prompt or PowerShell.

These are upper limits, not fixed values: WebRTC adapts the bitrate to your
connection all the time (variable bitrate) and lowers resolution or frame
rate when the network or the CPU cannot keep up.

Notes:

- In **direct mode**, bitrate, frame rate and size limits change the running
  video at once; a new codec order applies to viewers who start watching
  after the change. All direct viewers of one share get the same picture:
  if one viewer's connection forces a smaller size, the others get it too.
- In **server mode**, a change to bitrate, frame rate, codec, simulcast or
  what to give up first briefly restarts your stream on the server (viewers
  stay connected and pick it up again); size limits apply at once. With
  simulcast on, the sizes of the extra layers the server is told about
  follow a new size limit only the next time you start sharing (the app
  says so).
- The camera is opened at 720p and 30 fps at least (more if the limits ask
  for more) and scaled or slowed down to your limits, so raising them up to
  that applies without restarting it.
- The server's own LiveKit client lowers the VP9 bitrate ceiling to 85 % of
  the set value, so Screen · Auto sends at most about 2.1 Mbit/s there.

## Updates

The plugin and the app are installed separately, so they update
separately. Their versions may differ for a while; that is fine.

**The plugin** updates through Mumble. In Mumble open **Settings →
Plugins** and tick **Automatically download and install plugin updates**
(off by default). Mumble then asks every plugin for updates when it starts;
when there is a newer mvid release it shows the plugins it can update, and
after you confirm it downloads `mvid-<version>.mumble_plugin` from GitHub and
reinstalls the plugin. With the option off, the plugin never contacts GitHub;
install the new `.mumble_plugin` by hand as in [Install](#1-the-plugin).
Mumble checks only that the download works (HTTPS), not a checksum.

**The app** shows a bar at the top of its window when a new version is
available: **mvid X.Y.Z is available.** with **Update**, **Release notes**
(the release page on GitHub) and **✖** (hide the bar until the next
version; Settings still shows it). **Update** downloads the new version,
checks it against the release's `SHA256SUMS` file (it refuses to install if
the file is missing or the checksum does not match), installs it and
restarts mvid. Updating stops your share and the videos you watch; if one
is running, mvid asks first (**Update anyway** / **Later**). If you start
sharing or watching while the update downloads, mvid installs it but does
not restart: the bar then says **mvid X.Y.Z is installed.** with **Restart
now**. If you quit mvid instead, the update is finished as mvid closes
(Windows runs the installer then; on macOS and Linux the new version is
already in place) and the next start runs the new version. Nothing is
installed without your click.

| OS | What **Update** does |
|---|---|
| macOS | Replaces `mvid.app` where it is (e.g. in Applications) and opens the new one. |
| Windows | Runs the new `mvid-app-<version>-setup.exe` silently in the same folder and starts mvid again. An install for all users asks for administrator rights (UAC); if you decline, the old version stays and you start mvid again yourself. |
| Linux | Replaces the `mvid-app` file from the tarball and starts it again. |

Instead of **Update** you get a **Download mvid X.Y.Z** link to the release
page (with the reason) when mvid cannot replace itself safely: the Windows
portable zip, an AppImage, Flatpak, Snap or distribution package, a folder
you cannot write to (e.g. `/usr/local/bin` or an Applications folder owned
by an administrator), a Mac app that is not in a folder (run from the
download or a disk image; move it to Applications first), or a release
without a download for your computer.

What is sent: an anonymous request to `api.github.com` (and the downloads
from `github.com`), with the User-Agent `mvid-app/<version>`; no account,
cookie or identifier. GitHub sees your IP address, as with any download.
GitHub allows 60 such requests an hour per IP address; on a shared network
**Check now** may say to try again later.

**macOS permissions after an update:** builds signed with an Apple
Developer ID keep the Screen Recording, Camera and audio permissions.
Ad-hoc signed builds (releases made without Apple signing) count as a new
app for macOS after each update: macOS asks again, or the old entry in
**System Settings → Privacy & Security** looks on but no longer applies;
remove mvid there (**−**) and add it again.

## Two modes: direct (P2P) and server (SFU)

- **Server mode (SFU).** Used automatically if your Mumble server's admin runs
  the mvid bridge. Your video goes once to the video server, which forwards it
  to everyone watching. It scales to large channels, and others do not learn
  your IP address.
  - **Trusting the bridge.** If the admin published the bridge in the root
    channel description, you are not asked anything. Otherwise mvid asks once
    per server whether to trust the bridge bot (`mvid-bridge`, with its
    certificate hash). Say yes only if you trust that server's admin.
- **Direct mode (P2P).** Used when there is no trusted bridge. Video goes
  straight from the sharer to each viewer.
  - **Privacy:** in direct mode, the people you exchange video with can see
    your **IP address**, and you can see theirs. That is how direct
    connections work, so mvid asks before the first direct connection
    ("Connect this time" or "Always allow"; **⚙ Settings → Direct
    connections → Ask me again** undoes it). To avoid it, ask your admin to
    run the bridge, or configure a TURN relay (**⚙ Settings → Advanced**, or
    `turn` in the config file).
  - A sharer serves at most **4** direct viewers by default
    (`p2p_max_viewers`, **⚙ Settings → Most direct viewers**). Further
    viewers watch through viewers who relay (below); only when nobody can
    take them are they told the sharer is full.

### Relaying in larger channels (direct mode)

Without a bridge, every direct viewer costs the sharer one more copy of the
stream (upload and CPU). With relaying, viewers who already watch a stream
pass it on to further viewers, like a small tree rooted at the sharer:

- The sharer serves up to **Most direct viewers** people itself. Each of them
  can pass the stream on to up to **Relay to at most** others (default 2),
  and those to further ones, at most three steps away from the sharer.
  With the defaults that is 4 + 8 + 16 = 28 viewers, while the sharer still
  sends only 4 copies.
- Relaying is **off** until you agree. The first time you watch a stream
  directly, mvid asks **Help others watch this stream?** once; your answer is
  remembered and can be changed in Settings › Direct connections.
- It happens by itself: when the sharer is full, mvid asks it who has room
  and connects you to that viewer. The video then says **via bob** under the
  sharer's name, and the roster says **watching via bob**.
- If the viewer you watch through stops watching, turns relaying off or
  leaves, you see **rerouting…** for a few seconds and are connected another
  way (directly, or through someone else). Viewers further down only see the
  picture freeze briefly.
- **Cost for a relay:** each viewer you relay to adds one copy of the stream
  to your upload (about 1.5–3 Mbit/s for a 1080p screen) and one video
  encoder to your CPU. While you share a stream of your own, you relay to at
  most one viewer.
- **Privacy:** the viewers you relay to see your IP address, as with any
  direct connection, and you see theirs; the consent question says so while
  relaying is on. Turn **Help relay streams to others** off to only ever
  connect to the people you watch (others then cannot be placed under you).
- **Trust:** a relay decodes and re-encodes the video, so it could show you
  something else under the sharer's name. That is why a relayed video always
  names the relay ("via bob"). Turn relaying off, or ask the sharer to raise
  **Most direct viewers**, if that matters.
- Older mvid versions keep working: they never relay and are never sent
  through a relay; a full sharer running an older version still says it is
  full.
- Server mode (SFU) does not use relaying: the server already sends each
  viewer their own copy.

## Limits

- Only people in **your current channel** can watch you, and only if they have
  the plugin enabled and the app installed.
- **Starting can be slow.** Mumble limits how fast plugins may send messages.
  Starting to watch someone usually takes about a second. In direct mode on a
  server that allows only 1 plugin message per second, it can take around
  30 seconds. Once video is flowing, Mumble is no longer involved.
- **Bandwidth.** In direct mode, a sharer uploads one stream per direct
  viewer; relays upload one per viewer they relay to. A 1080p screen share
  uses roughly 1.5–3 Mbit/s per copy. Each relay step adds a little delay
  (about 0.1 s) and some quality loss (the video is encoded again).
- **Corporate networks.** Networks that block UDP may prevent direct mode.
  Server mode can fall back to TCP or TURN if the admin set that up.
- **Computer audio** needs macOS 14.2 or later (one window's or app's sound:
  macOS 15.2 or later), Windows 11 or Windows 10 build 20348 or later, or on
  Linux PulseAudio or PipeWire (with pipewire-pulse). On Linux mvid always
  shares a whole screen, so the whole computer's sound (minus Mumble and
  mvid) goes with it. On Windows, sharing one window shares only its
  program's sound; closing that window ends the share.
- **Safari windows (macOS):** Safari plays its sound from a separate system
  process, so sharing only a Safari window shares no sound. Share the whole
  screen instead.
- **Windows:** when mvid was not started by Mumble (autostart, or you started
  it yourself), Windows cannot leave mvid's own playback out of a whole
  screen's sound. While you share with audio, the sound of streams you
  watch is then muted on your computer (mvid says so once), so it is not
  sent back.
- **Start sharing after mvid is connected to Mumble** ("Plugin: connected"):
  the plugin tells mvid which program is Mumble, and without that a whole
  screen is shared without sound.
- Sound is sent as high-quality stereo (Opus, 128 kbit/s, no voice
  processing). It adds that much upload per direct viewer.

## Configuration

The app stores its settings in `config.toml`:

| OS | Location |
|---|---|
| macOS | `~/Library/Application Support/mvid/config.toml` |
| Linux | `~/.config/mvid/config.toml` |
| Windows | `%APPDATA%\mvid\config.toml` |

Useful keys:

- `ice_servers`: STUN servers for direct mode.
- `turn = { urls = [...], username = "...", credential = "..." }`: a TURN
  relay for direct mode.
- `p2p_max_viewers`: most direct viewers per stream (1–16, default 4).
- `p2p_relay` (default `false`) and `p2p_relay_capacity` (0–8, default 2):
  relaying streams you watch to other viewers (see
  [Relaying](#relaying-in-larger-channels-direct-mode)). `p2p_relay_asked`
  records that the "Help others watch this stream?" question was answered.
- `[video]`: what the settings window edits (`screen_content`,
  `show_stats_all`, `keep_screen_awake` (default `true`), `share_audio`
  (default `true`), `gpu_encode` (default `true`, Windows), `watch_buffer_ms` (default `0` =
  off, up to `2000`), and per stream `[video.screen]` / `[video.camera]` with
  `quality = "auto" | "data_saver" | "balanced" | "best" | "custom"` and the
  `custom` values `max_height` (0 = as captured), `max_fps`,
  `max_bitrate_kbps`, `codecs`, `degradation`, `simulcast`). Older files with
  `screen_fps`, `camera_fps` or `prefer_codec` are converted on load (values
  other than the old defaults become Custom settings).
- `camera_device`, `camera_id`: the chosen camera (index, and its stable id).
- `log_level`: `error`, `warn`, `info`, `debug` or `trace` (empty = default).
- `auto_update` (default `true`): check GitHub for new versions at start and
  every 6 hours (see [Updates](#updates)). `update_dismissed`: the version
  whose update bar you hid.
- `trusted_bridges`
- `pinned_bridges`: your trust-on-first-use answers. Delete an entry to be
  asked again.

## Troubleshooting

| Problem | Try |
|---|---|
| Others do not see me as mvid-capable | Is the plugin **enabled** in Settings → Plugins? Is the other person's enabled too? |
| The app stays at "Plugin: waiting for Mumble" | Is Mumble running, and is the plugin **enabled**? The plugin writes its discovery file when it loads (see [How the app finds Mumble](#2-the-app)); check that the file exists. Mumble and the app must run as the same user. |
| The app does not start with Mumble | Tick **Start mvid automatically when Mumble connects** in the app's settings (or check that the `autostart` file exists, see [Optional: start the app automatically](#2-the-app)). `MVID_AUTOSTART=0` in Mumble's environment turns it off. It takes effect at the next server connection. |
| "the mvid companion app is not installed" in the chat log | Only with autostart on: the plugin could not start the app. Install it in the default location, or open the copy you use once with **Start mvid automatically** ticked (it records its location), or set `MVID_APP` to its path. On Linux, check that `mvid-app` is on your `PATH` or at `~/.local/bin/mvid-app`. You can always start the app yourself instead. |
| Autostart does nothing with Mumble from Flatpak or Snap (Linux) | A sandboxed Mumble has its own config folder (`~/.var/app/info.mumble.Mumble/config` for Flatpak), so it does not see the file the app writes, and it cannot start programs outside the sandbox. Start the app yourself, or use a Mumble from your distribution's packages. |
| "plugin active, but the mvid app cannot connect to it" in the chat log | The plugin could not open its local connection for the app. Details are in `mvid-plugin.log` (`$TMPDIR` on macOS, `%TEMP%` on Windows, `~/.local/state/mvid/` on Linux). |
| The app shows "Plugin: not configured" | The app found no place to look for the discovery file (for example `HOME` / `%LOCALAPPDATA%` is not set). |
| The app shows "Plugin: incompatible (plugin IPC vX, app vY)" | The plugin and the app are from different releases. Install the same version of both. |
| Black or empty screen share on macOS | Allow mvid under Screen & System Audio Recording, then quit and reopen mvid. |
| My screen share has no sound | Is **Share computer audio when sharing my screen** on? Read the message mvid showed when you started sharing: it names the reason (system too old, permission, old plugin). On macOS allow mvid under Screen & System Audio Recording and share again. |
| I cannot hear a stream | Right-click the video: is **Mute stream audio** ticked or the volume at 0 %? Does the tile show 🔊 (the sharer shares sound)? mvid plays through your system's default output. |
| The camera does not start | Allow mvid under Privacy → Camera. Close other apps that are using the camera. |
| "The video bridge requires a Mumble certificate" | The server's bridge only serves users with a Mumble certificate. Create one with Mumble's **Configure → Certificate Wizard**, then reconnect to the server. Until then mvid uses direct (P2P) connections. |
| "Video bridge is busy (rate_limited); asking again in 5 s" | You (or the app) asked the bridge for access too often. The app asks again after 5, 15 and 30 seconds and then falls back to direct (P2P) connections. |
| Watching never starts in direct mode | One side may be behind a strict NAT or firewall. Configure a TURN server, or ask the server admin to run the bridge. |
| The video is blurry or choppy | Right-click it and **Show video stats**. "limited by bandwidth" or packet loss: the connection is the limit (try **Data saver** or **Balanced**). "limited by cpu": the sharer's computer is the limit (try a lower frame rate or resolution). For text, choose **Text & slides**. |
| Swimble: mvid's settings page says "Native video unavailable" | The engine did not start; the reason follows. mvid now uses the companion app: install and start it as for Mumble. If the reason is a permission Swimble has not granted, turn mvid's **ui** and **video** permissions back on in Swimble's Plugins settings and re-enable the plugin. Reinstall the bundle from the release if the file was damaged, restart Swimble after an update, and check Swimble's plugin log. |
| Mumble's plugin installer says "Unable to find plugin for the current OS and architecture" | The bundle has no library for your platform. Report it with your Mumble version and the OS/architecture shown in Mumble's About dialog. |
