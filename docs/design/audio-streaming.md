# Screen-share audio

Status: core implemented (signalling, P2P + SFU transport, playback,
settings/UI, stats, tests: `p2p_loopback`, `p2p_media`, `sfu_audio` verify
the stereo test tone end to end). OS capture backends: CAPTURE implementer
(§12). Deviations from the text below are listed in §15.

## 1. What we build

Screen-share audio works like this:

* **Whole display shared**: everything the computer plays, **except Mumble**
  (viewers would hear themselves) **and mvid-app** (it plays other people's
  stream audio; capturing that would send it back to them).
* **One app or window shared** (macOS picker): only that application's audio,
  meaning its process tree plus helper processes we can attribute to it.
* **Camera shares never carry computer audio.** Voice stays in Mumble.
* **Global switch** "Share computer audio when sharing my screen", in the simple
  settings, default **on**. When it is off we capture nothing and publish
  nothing.
* **Viewers** hear a stream only while they watch it, through mvid-app's own
  output. Each remote screen tile has its own volume (0-200 %) and mute, kept
  for the rest of the run.
* **Quality**: Opus, 48 kHz, stereo, 128 kbps, music mode. No echo
  cancellation, noise suppression or gain control. DTX off.
* **P2P and SFU** both carry it. Signalling says whether a screen share has
  audio, and the roster and tiles show 🔊.
* **Graceful degradation**: whenever audio is not possible (unsupported OS
  version, permission denied, old plugin, a window whose app cannot be
  identified), the video share goes on without audio and the user sees one
  clear message.

## 2. Architecture

```
SHARER                                                       VIEWER
OS capture backend ──f32 ring (rtrb, RT-safe)──▶ pump thread         NativeAudioStream (tokio task per watched stream)
 (CoreAudio tap / WASAPI          │  10 ms frames, 48k stereo i16      │ 10 ms i16 48k stereo
  process loopback / libpulse     │  resample if device ≠ 48k          ▼
  / test tone)                    │  silence fill, backlog drop     per-stream ring ─▶ mvid-audio-mix thread
                                  ▼                                     (gain/mute, sum, clamp, drift ctl)
                     NativeAudioSource (AEC/NS/AGC off, queue 0)          │ f32 ring
                         │                         │                      ▼
             P2P: RtcAudioTrack          SFU: LocalAudioTrack      OS output device (AudioQueue /
             (add_track per session)     (ScreenshareAudio,        WASAPI render / libpulse-simple)
                                          stereo, 128k, no DTX/RED)
```

libwebrtc keeps its default synthetic audio device, so mvid never calls
`acquire_platform_adm`. That device does no OS audio I/O at all: we feed sources
by hand and read decoded audio from `NativeAudioStream` sinks. This keeps the
microphone untouched (no permission prompts) and lets us set volume per tile.
The platform device cannot do either.

Threads per share: one pump (`mvid-screen-audio`), plus whatever the OS backend
needs (a Core Audio IOProc queue, a WASAPI capture thread, or the pulse
mainloop). Viewers have one reader task per watched stream, one mixer thread and
one device thread or callback. Audio never triggers UI repaints (§10).

## 3. Capture, per OS (CAPTURE implementer)

The API is in `crates/mvid-app/src/media/audio_capture/mod.rs` (§13). A backend
gets an `AudioCaptureTarget` and a `CaptureSink` and pushes interleaved stereo
`f32`. Dropping the backend stops the capture.

Exclusion set: `{mumble_pid, std::process::id()}`. The plugin reports Mumble's
PID (§7). Without that PID (an old plugin, or the plugin disconnected), a
whole-display share gets no audio, with a message that computer audio is
paused until the plugin connects (or is updated). Sharing whole-system audio
without being able to exclude Mumble would leak voices. The PID follows the
plugin during a share (`ScreenAudio::set_mumble_pid`): cleared on IPC
disconnect, set again by `Welcome`, and the running capture is re-targeted
each time (a restarted Mumble has a new PID). App shares exclude the
Mumble and mvid trees too (`AppTrees.exclude`), in case the shared app is
their ancestor.

### 3.1 macOS: Core Audio process taps (macOS 14.2+)

This was verified on macOS 27 (Apple M4) with small test programs. Mumble runs under Rosetta and still maps to a Core Audio process
object.

* **Runtime gate.** Check `dlsym(RTLD_DEFAULT, "AudioHardwareCreateProcessTap")`.
  If it is null: `Unsupported("Sharing computer audio needs macOS 14.2 or later.")`.
* **Process objects.** List `kAudioHardwarePropertyProcessObjectList` and read
  `kAudioProcessPropertyPID` and `kAudioProcessPropertyBundleID` for each.
  Descent is decided with `proc_pidinfo(PROC_PIDTBSDINFO).pbi_ppid` walks.
  * `WholeSystemExcept`: `CATapDescription initStereoGlobalTapButExcludeProcesses:`
    with every process object whose PID is one of the excluded PIDs or descends
    from one. Exclude by PID, never by bundle ID: Mumble's audio bundle ID is
    `mumble-client`.
  * `AppTrees`: `initStereoMixdownOfProcesses:` with every object whose PID
    descends from a target PID, or whose bundle ID starts with the target app's
    bundle ID followed by `.`. The second rule catches browser and Electron
    helpers.
  * An empty include list does not fail. The capture goes on producing silence
    (the pump fills it) and waits for the process list to change.
* **Tap.** Set `privateTap = YES` and `muteBehavior = CATapUnmuted`, so the
  sharer still hears their own audio. Create a private aggregate device
  `{name, uid: new UUID, private: 1, stacked: 0, tapautostart: 1,
  taps: [{uid: tap UUID, drift: 1}]}`. Attach
  `AudioDeviceCreateIOProcIDWithBlock` on a serial dispatch queue, then
  `AudioDeviceStart`. The IOProc block only copies into `CaptureSink::push`
  inside `catch_unwind`: no locks, no allocation.
* **Format.** Read `kAudioTapPropertyFormat`, which is float32 interleaved
  stereo at the output device's rate, and call `CaptureControl::set_sample_rate`
  with that rate before the first push. The pump resamples to 48 kHz. Listen
  for format changes on the tap (the default output changed) and update the
  rate.
* **Changing the process list.** Running taps cannot be edited: setting
  `tdsc` returns `'!hog'`. A listener on `ProcessObjectList` rebuilds the tap
  and aggregate device, debounced to 500 ms, when the matching set changes.
  The rebuild happens inside the same backend, so the `CaptureSink` and the
  ring stay.
* **Permission denied.** There is no public API to check it. A denied tap
  delivers exact zeros, but so does a tap while the first-use permission
  prompt is open, or an app that keeps an output stream running with digital
  silence. So the heuristic is never fatal: if every sample is `0.0` for 5 s
  while at least one relevant process object reports
  `kAudioProcessPropertyIsRunningOutput = 1`, the backend calls
  `CaptureControl::warn(PermissionDenied(...))` once (shown as
  `AudioStatus::Warning`, the status stays `Capturing`) and rebuilds the tap
  after 5 s, 10 s, 20 s ... up to 60 s while it stays silent, so audio starts
  once permission is granted. `'!hog'` from tap creation/start maps to
  `PermissionDenied` directly. We do not use the private TCC SPI.
* **Teardown order.** `AudioDeviceStop`, `AudioDeviceDestroyIOProcID`,
  `AudioHardwareDestroyAggregateDevice`, `AudioHardwareDestroyProcessTap`.
* **Bindings.** objc2 0.6 `msg_send!` and `AnyClass::get`, block2 0.6, and
  hand-written `extern "C"` declarations plus `#[repr(C)]` structs for
  CoreAudio. No new crates.

**What the user picked.** Today `screen.rs` uses libwebrtc's ScreenCaptureKit
system picker, which tells our Rust code nothing about the choice.
`audio_capture::macos::watch_picker` registers our own
`SCContentSharingPickerObserver` (an objc2 `define_class!`) on
`SCContentSharingPicker.sharedPicker`. `ScreenAudio::start` does this before
the video capture shows the picker. In
`contentSharingPicker:didUpdateWithFilter:forStream:` it maps
`SCContentFilter.style` as follows:

* display → `ShareSelection::Display`
* window or application on macOS 15.2+ → `Apps { pids }`, from
  `includedApplications[*].processID` or
  `includedWindows[*].owningApplication.processID`
* window or application on macOS 14.0-15.1 → `UnknownApp`, which means no
  audio and a message. We do **not** fall back to whole-system audio, because
  that would leak other apps' sound.

Later callbacks (the user changes the shared content from the menu-bar picker)
re-target the capture: the pump drops the backend and opens a new one, while
the source and track stay the same. If the observer never fires, there is no
audio.

**Picker modes.** `DesktopCaptureSourceType::Screen` builds
`CreateScreenCapturerSck`, which offers displays only. The capture implementer
switches `media/screen.rs` on macOS to `DesktopCaptureSourceType::Generic`
(`CreateGenericCapturerSck`, with picker modes for display, window and
application). This is the only change in `screen.rs`. The capture implementer
owns `screen.rs` (§12). It needs a person to click through the picker once to
confirm; the implementer reports whether that was done.

**ScreenCaptureKit audio** (`SCStream.capturesAudio`) is not used. In testing it
returned no audio buffers, and it can only filter by application, not by PID.

### 3.2 Windows: WASAPI process loopback (Windows 10 build 20348+ / Windows 11)

* `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, IAudioClient,
  AUDIOCLIENT_ACTIVATION_PARAMS{PROCESS_LOOPBACK, {pid, mode}})`, with an
  `#[implement]` completion handler that sets an event.
* Shared-mode `Initialize(LOOPBACK | EVENTCALLBACK | AUTOCONVERTPCM)` at 48 kHz
  float stereo, 20 ms. A capture thread (`CoInitializeEx` MTA) waits on the
  event with a 10 ms timeout and drains packets. `AUDCLNT_BUFFERFLAGS_SILENT`
  is turned into `push_silence`. When the targets are silent no packets arrive;
  the pump's silence fill covers that.
* Any activation or initialisation failure gives `Unsupported("Sharing
  computer audio needs Windows 11 (or Windows 10 build 20348 or later).")`.
  We never fall back to endpoint loopback, because it would capture Mumble.
* Windows always shares a whole screen today (first source), so only
  `WholeSystemExcept` occurs. `AppTrees` returns `Unsupported`.

**The single-exclusion limit.** Process loopback excludes one process tree. We
exclude **Mumble's tree** (`pids[0]`). A plugin-launched mvid-app is a child of
`mumble.exe` (`launcher.rs` uses `CreateProcess` with `DETACHED_PROCESS`, which
keeps the parent), so its playback is excluded too. The backend checks this at
start: it walks Toolhelp32 parents from our PID, requiring each parent to have
been created before its child (protection against PID reuse), and looks for
`mumble_pid`.

When mvid-app is **not** in Mumble's tree (started by autostart, by the user,
or as a running instance that took over through the single-instance handoff),
the backend calls `CaptureControl::set_self_excluded(false)`. The status then
becomes `Capturing { self_excluded: false }`. Core reacts by calling
`AudioPlayback::set_suppressed(true)`, which mutes mvid's playback of other
streams while this share runs, and shows one notice: "While you share your
screen with audio, other streams' audio is muted on this PC (Windows can only
leave out Mumble)." Nothing echoes and nothing breaks. A later version can move
playback into a helper process parented to Mumble with
`PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`.

**Unverified on real Windows:** that process loopback trees follow the kernel
parent PID. If they do not, the suppression path still prevents echo as long
as the parent walk says "not in tree". Note this in docs/DEVELOPING.md as a
manual test.

### 3.3 Linux: libpulse loaded at runtime (PulseAudio, and PipeWire through pipewire-pulse)

* `libloading` opens `libpulse.so.0`. If it is missing:
  `Unsupported("Sharing computer audio needs PulseAudio or PipeWire (pipewire-pulse).")`.
* A threaded mainloop and a context subscribed to sink-input events. For each
  sink input that passes the filter, open one record stream:
  `pa_stream_set_monitor_stream(s, input.index)` and then
  `pa_stream_connect_record` on the monitor source of that input's sink, as
  float32 48 kHz stereo with a 10 ms fragsize and
  `DONT_MOVE | ADJUST_LATENCY`. A mixer on the backend side sums these streams
  into the `CaptureSink`. Streams are added and removed live as events arrive.
  The user's routing is never changed (no null sinks or loopback modules).
* Filter for `WholeSystemExcept`: drop inputs whose `application.process.id`
  (or `pipewire.sec.pid`) is an excluded PID or descends from one
  (`/proc/<pid>/stat` ppid walk). Also drop inputs whose
  `application.process.binary`, `application.name`, `application.id` or
  `pipewire.access.portal.app_id` names Mumble (`mumble`, `Mumble`,
  `info.mumble.Mumble`) or mvid (`mvid-app`). The name match is needed because
  under Flatpak the plugin sees a PID inside the sandbox.
* Linux always shares a whole screen (X11 first screen, or the portal picker),
  so `AppTrees` returns `Unsupported`.
* Callbacks from the mainloop run inside `catch_unwind` and follow the lock
  discipline of the threaded mainloop.

### 3.4 Test tone (all OSes; done in the scaffold)

`AudioCaptureTarget::TestTone`: a sine of 440 Hz on the left and 660 Hz on the
right, amplitude 0.25, paced by the wall clock. It is enabled by
`ScreenAudioOptions.test_tone` (`--test-tone`, `CoreOptions.test_tone`). It
replaces computer audio and needs no Mumble PID. The different frequency on each
channel lets tests check that stereo arrives as stereo.

## 4. Share lifecycle (CORE, in core.rs)

1. `start_screen(kind == Screen)`: if `settings.video.share_audio` (or
   `test_tone`), create `ScreenAudio::start(ScreenAudioOptions{mumble_pid,
   test_tone}, on_status)` **before** `LocalVideo::start_with`. On macOS the
   picker observer must be registered before the picker opens. `on_status`
   forwards into the controller's command channel.
2. The audio **track exists from the start** (silent until capture runs). Each
   new P2P session for `Screen` adds it, and SFU `Publish` for `Screen`
   publishes it next to the video. The track is therefore present even when
   capture starts after the share was announced, for example after a re-pick
   from a window to a display.
3. `local_live` (first video frame) announces `screen_audio =
   screen_audio.is_capturing()`.
4. `on_status` changes:
   * `Capturing` → `screen_audio = true` and `send_state` if it changed. If
     `self_excluded == false`, call `playback.set_suppressed(true)` and show
     the notice once per run.
   * `Unavailable(e)` → `screen_audio = false`, `send_state`, and show `e` once
     per share, as one message, never repeated in a loop. The track stays and
     carries nothing.
5. `stop_local(Screen)`: unpublish or remove the audio track, then
   `ScreenAudio::stop()`, then `set_suppressed(false)`.
6. Changing the setting while sharing takes effect at the next share.

## 5. Playback (CORE)

The API is in `media/audio_playback/mod.rs` (§13). One `Arc<AudioPlayback>` lives
in `Shared` (field `audio`), so the stats overlay and e2e tests can read
meters.

* **Reader.** `add(tile, track)` spawns a tokio task with
  `NativeAudioStream::with_options(track, 48000, 2, {queue_size_frames: Some(10)})`.
  Each 10 ms `i16` frame is converted to `f32`, recorded in the stream's
  `AudioMeter` (before gain), and pushed into a per-stream `rtrb` ring holding
  200 ms. `remove(tile)` aborts the task and drops the ring.
* **Mixer.** A `mvid-audio-mix` std thread runs only while at least one stream
  exists. It keeps the device ring at about 40 ms. For each 10 ms output frame
  it adds up, per stream, `sample × volume` (0 when muted or when
  `suppressed`), then clamps to [-1, 1].
* **Drift and jitter.** If a stream's ring holds more than 120 ms, one frame is
  dropped. If it is empty, that stream contributes silence for the frame. This
  absorbs the clock difference between the synthetic device's 10 ms pump and
  the hardware.
* **Output device**, opened when the first stream is added and closed 2 s after
  the last one leaves:
  * macOS (`audio_playback/macos.rs`): AudioToolbox `AudioQueueNewOutput` with
    48 kHz float32 interleaved stereo, three 10 ms buffers, and a callback on
    an internal AudioQueue thread that pulls from the ring and zero-fills when
    empty. AudioQueue on the default output follows default-device changes on
    its own. Bound by hand with `extern "C"` and `#[link(name = "AudioToolbox",
    kind = "framework")]`.
  * Windows (`audio_playback/windows.rs`): `IMMDeviceEnumerator::
    GetDefaultAudioEndpoint(eRender, eConsole)`. We use `eConsole`, not
    `eCommunications`, so Windows does not duck other audio. The client is a
    shared, event-driven `IAudioClient` with `AUTOCONVERTPCM |
    SRC_DEFAULT_QUALITY`, 48 kHz float stereo and a 40 ms buffer. On
    `AUDCLNT_E_DEVICE_INVALIDATED` we re-open on the new default device.
  * Linux (`audio_playback/linux.rs`): `libpulse-simple.so.0` through
    libloading, `pa_simple_new(PLAYBACK, FLOAT32LE 48k 2ch, tlength 40 ms)` and
    a blocking `pa_simple_write` thread. If the library is missing, log once
    and stay silent.
* **Watch lifecycle.** Audio is received and decoded only while the user
  watches. P2P runs one session per watch. SFU subscribes the audio publication
  together with the video on watch (§6.2). When a session closes or the track is
  unsubscribed, call `remove(tile)`. A hidden window does **not** pause audio:
  `sync_enabled` pauses video only.
* **Volume.** `set_gain(tile, StreamGain{volume 0..=2, muted})` is remembered per
  `TileKey` for the run. It is optional, and not written to disk.

## 6. Transport

### 6.1 P2P (rtc.rs, p2p.rs, sdp.rs)

* **Sharer, `create_offer`.** Add the video track **first**, then
  `add_track(MediaStreamTrack::Audio(screen_audio.track()))` when the session
  kind is `Screen` and a `ScreenAudio` exists. `RtcBackend` gets
  `audio_track: Option<RtcAudioTrack>` next to `tracks`. In
  `set_codec_preferences`, pick the transceiver whose media type is video;
  today it takes the first one. `offer_to_receive_audio` stays `false`.
* **Opus parameters.**
  `sdp::munge_opus_fmtp(sdp, "stereo=1;sprop-stereo=1;maxaveragebitrate=128000;usedtx=0")`
  adds or replaces these keys on the `a=fmtp` line of the opus payload type
  only.
  * The viewer applies it to its **local answer** before
    `set_local_description`. That is the receiver telling the sender it wants
    stereo, and the decoder needs it to decode stereo.
  * The sharer applies it to the **remote answer** in `set_answer`, so an old
    viewer still gets a stereo, 128 kbps music-mode encode.
  * Stereo makes libwebrtc's Opus encoder use music mode (`kAudio`). Leaving
    `usedtx` absent or 0 keeps DTX off.
* **Sharer, after `set_answer`.** Set the audio `RtpSender` parameters to
  `encodings[0].max_bitrate = 128_000`.
* **Viewer, `on_track`.** Add a `MediaStreamTrack::Audio` arm that calls
  `playback.add(TileKey::remote(session, Screen), track)` and registers the
  reader so `close` removes it.
* **Old viewers.** They answer the audio m-line as recvonly or inactive and
  ignore it. Old sharers never offer audio.

### 6.2 SFU (sfu.rs)

* The `vendor/livekit-0.12.1` patch (done by the architect, see
  `vendor/livekit-0.12.1/MVID-PATCH.md`) adds `TrackPublishOptions::stereo`.
  It sets `AddTrackRequest.stereo` and `TF_STEREO`, so LiveKit 1.13 keeps
  `stereo=1`. livekit's own offer munging already adds `stereo=1`.
* **Publish.** `SfuCommand::Publish` for `Screen` gets
  `audio: Option<NativeAudioSource>`. Publish
  `LocalAudioTrack::create_audio_track("screen-audio",
  RtcAudioSource::Native(src))` with `TrackPublishOptions{source:
  TrackSource::ScreenshareAudio, stream: "screen", dtx: false, red: false,
  stereo: true, audio_encoding: Some(AudioEncoding{max_bitrate: 128_000}),
  ..Default::default()}`. Unpublish it together with the video.
  `LocalTrackRepublished` also matches `LocalTrack::Audio`.
* **Receive.** `key_of` maps audio publications with source
  `ScreenshareAudio` to `(session, Screen)`. `SubState` keeps an audio
  publication next to the video one, and subscribe-on-watch calls
  `set_subscribed` on both. `TrackSubscribed(RemoteTrack::Audio)` calls
  `playback.add(tile, track.rtc_track())`. `TrackUnsubscribed` and
  participant-left call `playback.remove(tile)`.

## 7. Signalling and IPC (mvid-proto, mvid-plugin)

Every new field is `#[serde(default)]`. CBOR (plugin data) and JSON (IPC) both
ignore unknown fields, so old and new versions interoperate both ways.
`IPC_VERSION` stays 1.

| Message | New field | Meaning |
|---|---|---|
| `Signal::State` | `screen_audio: bool` | the screen share carries computer audio now |
| `ipc::PeerInfo` | `screen_audio: bool` | from the peer's latest `State` |
| `AppToPlugin::SetState` | `screen_audio: bool` | our state, which the plugin broadcasts |
| `PluginToApp::Welcome` | `mumble_pid: Option<u32>` | `std::process::id()` of the Mumble process, which the plugin runs inside |

Plugin changes:

* `Config::default` gets `mumble_pid: std::process::id()`. Both `Welcome` sites
  (core.rs and the version-mismatch path in ipc.rs) send it.
* `set_state` compares `screen_audio` in its equality check.
* `State` handling stores the flag in the peer meta and includes it in
  `changed`.

`Watch` is unchanged: the viewer always gets the audio when the share has it,
and volume and mute are local.

## 8. Settings and UI (CORE)

* **Setting.** `VideoSettings.share_audio: bool`, default `true`. Add it to
  `VideoSettings`, `RawVideoSettings` (`#[serde(default = "yes")]`), `From`,
  `Default`, and the config test fixture.
* **Settings panel (simple).** A "Share computer audio when sharing my screen"
  checkbox under the screen-sharing quality block. Hover text: "Everything your
  computer plays except Mumble and mvid (or only the app you pick on macOS).
  Camera shares never include audio."
* **Roster.** Show 🔊 after 🖥 when `peer.screen_audio`.
* **Tile.** Show a 🔊 badge on remote screen tiles that have audio and
  🔇 when muted. The context menu (`tile_menu`) of a remote screen tile with
  audio gets a "Mute stream audio" checkbox and a "Volume" slider (0-200 %),
  sent as `TileAction::SetGain` → `UiCommand::SetStreamGain{tile, gain}` →
  `playback.set_gain`. The local screen tile shows 🔊 while capturing (and
  never plays itself back).
* **Messages.** `Unavailable` and suppression notices go through the existing
  user-notice path (`core.rs`, "user notice"), once per share.
* **CLI.** `--test-tone` (args.rs, main.rs → `CoreOptions.test_tone`).
  `--test-pattern` does not turn it on. demo_peer gets `--tone`.

## 9. Permissions and degradation

| Situation | Behaviour |
|---|---|
| Setting off / camera share | no `ScreenAudio`, no track, `screen_audio = false`, no message |
| macOS < 14.2 | `Unsupported("…needs macOS 14.2 or later.")` |
| macOS 14.2-15.1, window/app share | `Unsupported("…single window's audio needs macOS 15.2…")` |
| macOS permission denied | zeros heuristic → `PermissionDenied(...)`, video continues |
| Windows < 20348 | `Unsupported("…needs Windows 11…")` |
| Windows, mvid not in Mumble's tree | capture runs; local playback of others suppressed + notice |
| Linux without libpulse | `Unsupported(...)` |
| Old plugin (no `mumble_pid`) | whole-display share: `Unsupported("…update the mvid Mumble plugin…")` |
| Picked Mumble/mvid window | `Unsupported("This window's audio is not shared…")` |

Packaging (CAPTURE): `packaging/macos/Info.plist.in` gets
`NSAudioCaptureUsageDescription` = "mvid shares your computer's sound (never
Mumble) with the people watching your screen share, only while you share with
audio on." Update the comment that says audio stays in Mumble. No new
entitlement: the app is not sandboxed, and hardened runtime is fine. An ad-hoc
signed dev build can lose the grant on every rebuild; docs/USER.md and
DEVELOPING.md (CORE) mention this.

## 10. Stats and CPU budget

* **Stats.** `stats.rs` adds an `AudioStats { codec, channels, kbps,
  level_dbfs }` line ("opus 2ch · 128 kbps · −18 dB") for screen tiles, built
  from the same RTC reports: outbound or inbound RTP of kind `audio`, codec
  `channels`, and `audio_level`. The level falls back to the `AudioMeter`.
  `summarize` already ignores audio for video. Stats are read only while the
  overlay is open, at its existing rate.
* **CPU.** Pump: 200 wake-ups/s (5 ms timeout), conversion of 960 samples per
  10 ms, much less than 0.5 % of a core. Opus stereo 128 kbps encode is about
  1-2 % of a core, and decoding about 0.5 % per watched stream. The mixer
  wakes 100 times per second. No allocation on audio paths after start. **No
  `request_repaint` from any audio code.**

## 11. Tests

* Unit tests (done): `media::audio` (Goertzel, meter), `media::audio_capture`
  (`target_for` and an end-to-end tone into `NativeAudioSource`, checking RMS).
* `crates/mvid-app/tests/p2p_loopback.rs` (CORE): a sharer `RtcBackend` with
  `ScreenAudio{test_tone}` sends to a viewer. A `NativeAudioStream` on the
  viewer's audio track must show RMS > 0.1, Goertzel energy at 440 Hz on the
  left and 660 Hz on the right (each at least 10× the other channel's), and
  sender stats with `channels == 2`.
* `crates/mvid-e2e/tests/p2p_media.rs` (CORE): with `CoreOptions.test_tone`,
  `app_b.shared.audio.meter(tile)` must reach more than 100 frames with RMS
  > 0.1.
* `crates/mvid-e2e/tests/sfu_audio.rs` (CORE): the same test against the local
  livekit-server 1.13.11 and mvid-bridge, skipped when they are not reachable.
  It also checks that the inbound codec reports 2 channels (proof that the
  stereo patch works).
* demo_peer `--tone` lets a real Mumble user hear the bot's tone.
* CAPTURE: on macOS, a manual or `#[ignore]` test that taps `afplay` playing a
  tone, for both the include and the exclude target. Windows and Linux are
  checked by inspection, plus clippy on a verbatim copy in a throwaway crate.

## 12. File ownership

Neither implementer edits a `Cargo.toml`, `Cargo.lock` or
`vendor/livekit-0.12.1`. All dependencies are already added (§13). If one is
truly needed, say so in the report; do not add it.

**CAPTURE implementer** owns:
* `crates/mvid-app/src/media/audio_capture/**`. The public API in `mod.rs`
  (§13) is frozen: you may add to it but must not change or remove these
  signatures. The pump internals and `test_tone.rs` may be tuned.
* `crates/mvid-app/src/media/screen.rs` (macOS `Generic` picker switch only).
* `packaging/macos/Info.plist.in`, `packaging/macos/entitlements.plist`,
  `scripts/bundle-macos-app.sh`.

**CORE implementer** owns everything else, including:
* `crates/mvid-proto/**` and `crates/mvid-plugin/**` (fields from §7, Mumble
  PID).
* `crates/mvid-app/src/{core,rtc,p2p,sfu,sdp,stats,settings,config,ui,args,main}.rs`
  and the other app files.
* `crates/mvid-app/src/media/audio_playback/**`, including the three output
  devices.
* `crates/mvid-app/src/media/audio.rs` (shared and frozen: additions only,
  because CAPTURE uses it).
* `crates/mvid-app/src/media/{mod,source,camera,test_pattern}.rs`.
* `crates/mvid-app/tests/**`, `crates/mvid-e2e/**` (including
  `examples/demo_peer.rs`), and the other crates.
* `docs/**` (USER.md, DEVELOPING.md, PROTOCOL.md, ARCHITECTURE.md, and this
  file).

The only interface between the two is the `audio_capture` API in §13. CORE can
build and test the whole pipeline with `--test-tone` before any OS backend
exists.

## 13. Scaffold API (compiles today)

Dependencies already added: `rtrb 0.3.6` (all targets). On macOS: `block2
0.6.2`, plus objc2-foundation features `NSArray NSValue NSUUID NSDictionary
NSError NSObject NSProcessInfo NSEnumerator`. On Windows: `windows 0.62.2`
with `Win32_Foundation, Win32_Security, Win32_Media_Audio,
Win32_Media_KernelStreaming, Win32_System_Com,
Win32_System_Com_StructuredStorage, Win32_System_Variant,
Win32_System_Threading, Win32_System_Diagnostics_ToolHelp,
Win32_UI_WindowsAndMessaging`. On Linux: `libloading 0.8.9`. In the
workspace: `[patch.crates-io] livekit = vendor/livekit-0.12.1`, which is
excluded from the members.

Inside `audio_capture/windows.rs` and `audio_playback/windows.rs`, write
`::windows::Win32::…` (with the leading `::`): the module itself is called
`windows`.

```rust
// media/audio.rs
pub const SAMPLE_RATE: u32 = 48_000; pub const CHANNELS: u32 = 2;
pub const FRAME_SAMPLES_PER_CHANNEL: u32 = 480; pub const FRAME_SAMPLES: usize = 960;
pub const OPUS_MAX_BITRATE: u64 = 128_000;
pub struct AudioMeter;  // record_f32/record_i16, add_filled/add_dropped, rms/peak/rms_dbfs/frames/filled/dropped
pub fn goertzel_power(interleaved: &[f32], channels: usize, channel: usize, sample_rate: u32, freq_hz: f32) -> f32;
pub fn rms_peak_f32(&[f32]) -> (f32, f32); pub fn rms_peak_i16(&[i16]) -> (f32, f32);
pub fn f32_to_i16(f32) -> i16; pub fn i16_to_f32(i16) -> f32; pub fn to_dbfs(f32) -> f32;

// media/audio_capture/mod.rs: used by core
pub struct ScreenAudioOptions { pub mumble_pid: Option<u32>, pub test_tone: bool }
pub enum AudioStatus { Starting, Capturing { scope: AudioScope, self_excluded: bool },
                       Unavailable(CaptureError), Stopped }
pub enum AudioScope { WholeSystem, Apps, TestTone }
pub type AudioStatusFn = Arc<dyn Fn(AudioStatus) + Send + Sync>;
impl ScreenAudio {
    pub fn start(opts: ScreenAudioOptions, on_status: AudioStatusFn) -> std::io::Result<Self>;
    pub fn source(&self) -> NativeAudioSource;   // SFU
    pub fn track(&self) -> RtcAudioTrack;        // P2P
    pub fn status(&self) -> AudioStatus;
    pub fn is_capturing(&self) -> bool;
    pub fn meter(&self) -> Arc<AudioMeter>;
    pub fn stop(self);                           // also on Drop
}
// media/audio_capture/mod.rs: used by the OS backends
pub enum CaptureError { Unsupported(String), PermissionDenied(String), Other(String) }
pub enum AudioCaptureTarget { WholeSystemExcept { pids: Vec<u32> }, AppTrees { pids: Vec<u32> }, TestTone }
pub enum ShareSelection { Display, Apps { pids: Vec<u32> }, UnknownApp }
pub fn target_for(sel: &ShareSelection, mumble_pid: Option<u32>, self_pid: u32) -> Result<AudioCaptureTarget, CaptureError>;
pub struct CaptureSink;   // push(&mut self, &[f32]) -> usize (RT-safe), push_silence(frames), control()
pub struct CaptureControl; // set_sample_rate(hz), sample_rate(), set_self_excluded(bool), fail(CaptureError)
pub trait CaptureBackend: Send { fn name(&self) -> &'static str; }  // Drop = stop
pub trait SelectionWatch: Send {}                                   // Drop = unregister
// per-OS (each returns Unsupported until implemented):
// macos.rs:   pub(super) fn start(&AudioCaptureTarget, CaptureSink) -> Result<Box<dyn CaptureBackend>, CaptureError>;
//             pub(super) fn watch_picker(Arc<dyn Fn(ShareSelection)+Send+Sync>) -> Result<Box<dyn SelectionWatch>, CaptureError>;
// windows.rs / linux.rs: pub(super) fn start(&AudioCaptureTarget, CaptureSink) -> Result<Box<dyn CaptureBackend>, CaptureError>;

// media/audio_playback/mod.rs: CORE implements the bodies
pub struct StreamGain { pub volume: f32, pub muted: bool }  // Default 1.0 / false
impl AudioPlayback {
    pub fn new() -> Arc<Self>;
    pub fn add(&self, tile: TileKey, track: RtcAudioTrack);  // within tokio runtime
    pub fn remove(&self, tile: TileKey);
    pub fn set_gain(&self, tile: TileKey, gain: StreamGain);
    pub fn gain(&self, tile: TileKey) -> StreamGain;
    pub fn set_suppressed(&self, yes: bool);
    pub fn is_playing(&self, tile: TileKey) -> bool;
    pub fn meter(&self, tile: TileKey) -> Option<Arc<AudioMeter>>;
}
pub(crate) trait OutputDevice: Send { fn name(&self) -> &'static str; }  // Drop = close
pub(crate) fn open_output(ring: rtrb::Consumer<f32>) -> Result<Box<dyn OutputDevice>, OutputError>;
```

## 14. Known risks

* Whether a second observer on `SCContentSharingPicker.sharedPicker` gets
  callbacks next to libwebrtc's own, and whether the `Generic` picker behaves,
  needs one manual run with real clicks.
* macOS per-app attribution is heuristic: PID tree plus bundle-ID prefix.
  Safari plays from `com.apple.WebKit.GPU`, which neither rule catches, so a
  Safari window share gets silence. This is documented in USER.md.
* The Windows tree semantics and all Windows/Linux code are verified by
  inspection only.
* The vendored livekit is a fork to re-apply on every upgrade (a 10-line
  patch).

## 15. Implementation notes (core)

* **Setting, live.** Switching "Share computer audio" **off** while sharing
  stops the capture at once (`ScreenAudio::stop`, SFU `UnpublishAudio`,
  `screen_audio = false`, one message); the video goes on. Switching it **on**
  applies from the next share (a message says so): on macOS the picker choice
  it needs was already made.
* **Test pattern.** `--test-pattern` alone shares no audio (it is no real
  screen); `--test-tone` adds the tone (also with a real screen).
* **Playback ids.** `AudioPlayback::add` returns an id and
  `remove_if(tile, id)` only removes that track, so a closing P2P session
  does not stop a newer one (or the SFU copy) of the same tile.
* **Recording tap.** `AudioPlayback::set_recording(n)` keeps the last `n`
  received samples per stream (`recorded(tile)`), used by the tests for the
  Goertzel check. Off by default.
* **Stats.** `VideoStats.audio: Option<AudioStats>`; SFU stats requests merge
  the audio track's report into the video one. Opus always reports 2
  channels in the codec stats (the rtpmap), so stereo is proven by the
  per-channel frequency check in the tests, not by that number.
* **Mumble PID timing.** A share started before the plugin's `Welcome`
  (e.g. `--share-screen` at launch) starts without whole-screen audio and
  picks it up when `Welcome` brings the PID (`PumpCmd::SetMumblePid`).
* **Published only while capturing.** SFU audio is published with the video
  only if the capture is `Capturing`; a later `Capturing` sends
  `SfuCommand::PublishAudio`, `Unavailable` sends `UnpublishAudio` (the
  `ScreenAudio` stays, so a new picker selection or PID can bring it back).
  Remote tiles show 🔊 from the owner's `screen_audio` flag only.
* **Shared state.** `Shared.audio: Arc<AudioPlayback>`,
  `Shared.screen_audio_meter` (the sent level, for the overlay),
  `ViewModel.screen_audio` (our share has audio now).

