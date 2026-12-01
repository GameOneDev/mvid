//! Screen-share audio capture (docs/design/audio-streaming.md).
//!
//! Layers, bottom up:
//!
//! * **Backends** (`macos.rs`, `windows.rs`, `linux.rs`, `test_tone.rs`) open
//!   an OS capture for one [`AudioCaptureTarget`] and push interleaved stereo
//!   `f32` into a [`CaptureSink`] (a lock-free ring; safe to call from a
//!   real-time callback). Dropping the returned [`CaptureBackend`] stops it.
//! * **The pump** (one `mvid-screen-audio` thread per share, in this file)
//!   owns the backend, turns ring contents into 10 ms 48 kHz stereo `i16`
//!   frames (resampling when the device rate is not 48 kHz), fills silence when
//!   a backend goes quiet (WASAPI loopback stops delivering packets), keeps an
//!   [`AudioMeter`], and feeds the [`NativeAudioSource`].
//! * **[`ScreenAudio`]** is what `core.rs` uses: one per screen share. It
//!   creates the source + track up front (so they can be published at any time),
//!   learns what the user shares (macOS picker observer, mvid's own picker on
//!   Windows, "whole screen" on Linux), maps that to a target excluding Mumble and mvid-app, and
//!   reports [`AudioStatus`] changes.
//!
//! `util.rs` holds the pure helpers the backends share (channel layout to
//! stereo, mixing, process-tree walks, `/proc` parsing), unit-tested on every
//! platform. macOS can be checked for real with the ignored probes in
//! `macos.rs` (`cargo test -p mvid-app --lib probe_afplay -- --ignored
//! --nocapture`; they play a tone with `afplay`).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod test_tone;
mod util;
#[cfg(target_os = "windows")]
mod windows;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use livekit::rtc_engine::lk_runtime::LkRuntime;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::AudioSourceOptions;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_track::RtcAudioTrack;
use livekit::webrtc::native::audio_resampler::AudioResampler;
use livekit::webrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use parking_lot::Mutex;

use super::audio::{
    AudioMeter, CHANNELS, FRAME_SAMPLES, FRAME_SAMPLES_PER_CHANNEL, SAMPLE_RATE, f32_to_i16,
};

/// Why a share has no computer audio. The message is shown to the user once
/// (it must make sense on its own, e.g. "Sharing computer audio needs macOS
/// 14.2 or later").
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    /// This OS / OS version / setup cannot capture what was asked.
    #[error("{0}")]
    Unsupported(String),
    /// The OS refused (macOS System Audio Recording permission, ...).
    #[error("{0}")]
    PermissionDenied(String),
    /// Anything else (device error, API failure).
    #[error("{0}")]
    Other(String),
}

/// What to capture. Built by [`target_for`]; backends get it as is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioCaptureTarget {
    /// Everything the computer plays, except these processes and their
    /// descendants (Mumble and mvid-app).
    WholeSystemExcept { pids: Vec<u32> },
    /// Only these processes and their descendants (+ helper processes the
    /// backend can attribute to them, e.g. by bundle-ID prefix on macOS),
    /// never anything in the `exclude` trees (Mumble, mvid-app), even when a
    /// shared app is their ancestor (the terminal that started Mumble).
    AppTrees { pids: Vec<u32>, exclude: Vec<u32> },
    /// Synthetic tone (left 440 Hz, right 660 Hz); `--test-tone`.
    TestTone,
}

/// What the user picked to share (from the macOS picker observer, or mvid's
/// own picker on Windows; [`ShareSelection::Display`] on Linux, where mvid
/// shares whole screens only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareSelection {
    /// A whole display.
    Display,
    /// One or more applications, or a window, whose owning process IDs are
    /// known.
    Apps { pids: Vec<u32> },
    /// A window/application whose PID cannot be read (macOS 14.0-15.1).
    UnknownApp,
}

/// What a running capture covers (for the UI/logs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioScope {
    WholeSystem,
    Apps,
    TestTone,
}

/// State of a share's audio, reported through [`ScreenAudio::start`]'s
/// callback and [`ScreenAudio::status`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioStatus {
    /// Waiting for the selection (macOS picker) or for the backend to open.
    Starting,
    /// Audio is flowing into the source.
    Capturing {
        scope: AudioScope,
        /// `false` when mvid-app's own playback could not be excluded from a
        /// whole-system capture (Windows: mvid-app not in Mumble's process
        /// tree). Core then mutes local playback of other streams while this
        /// share runs, so their audio is not sent back (design doc §4.2).
        self_excluded: bool,
    },
    /// No audio for this share; video continues. Show the message once.
    /// Not necessarily final: a new picker selection or Mumble's PID
    /// ([`ScreenAudio::set_mumble_pid`]) can bring it back to `Capturing`.
    Unavailable(CaptureError),
    /// Capture keeps running but probably delivers nothing (macOS: only
    /// silence, permission maybe denied). Only passed to the callback, never
    /// stored as the status. Show the message once.
    Warning(CaptureError),
    /// [`ScreenAudio::stop`] was called.
    Stopped,
}

pub type AudioStatusFn = Arc<dyn Fn(AudioStatus) + Send + Sync>;

/// Options for [`ScreenAudio::start`].
#[derive(Clone, Debug, Default)]
pub struct ScreenAudioOptions {
    /// Mumble's PID as reported by the plugin (`PluginToApp::Welcome`).
    /// `None` (old plugin): only mvid-app is excluded, and the status says so
    /// in the log (Mumble voices would leak into a whole-screen share, so
    /// [`target_for`] refuses whole-system capture without it).
    pub mumble_pid: Option<u32>,
    /// Stream the synthetic tone instead of computer audio.
    pub test_tone: bool,
    /// What the user picked in mvid's own picker (Windows): a window's
    /// program gets app-only audio. `None`: the whole display (or, on macOS,
    /// what the system picker reports).
    pub selection: Option<ShareSelection>,
}

/// Whole-screen audio without Mumble's PID (it would carry the voice chat).
pub const NO_MUMBLE_PID: &str = "Computer audio is paused: mvid does not know which process \
     is Mumble yet (the mvid Mumble plugin is not connected, or needs an update). It starts \
     when the plugin connects.";

/// Maps a selection to a capture target. `exclude` is Mumble's PID (if
/// known) + `std::process::id()`. `Err` = share without audio, with this
/// user-facing reason.
pub fn target_for(
    selection: &ShareSelection,
    mumble_pid: Option<u32>,
    self_pid: u32,
) -> Result<AudioCaptureTarget, CaptureError> {
    match selection {
        ShareSelection::Display => {
            let Some(mumble) = mumble_pid else {
                return Err(CaptureError::Unsupported(NO_MUMBLE_PID.into()));
            };
            Ok(AudioCaptureTarget::WholeSystemExcept {
                pids: vec![mumble, self_pid],
            })
        }
        ShareSelection::Apps { pids } => {
            let pids: Vec<u32> = pids
                .iter()
                .copied()
                .filter(|p| *p != self_pid && Some(*p) != mumble_pid && *p != 0)
                .collect();
            if pids.is_empty() {
                Err(CaptureError::Unsupported(
                    "This window's audio is not shared (it belongs to Mumble or mvid).".into(),
                ))
            } else {
                let exclude = mumble_pid.into_iter().chain([self_pid]).collect();
                Ok(AudioCaptureTarget::AppTrees { pids, exclude })
            }
        }
        ShareSelection::UnknownApp => Err(CaptureError::Unsupported(
            "Sharing a single window's audio needs macOS 15.2 or later; \
             share a whole display to include computer audio."
                .into(),
        )),
    }
}

/// Producer side of a capture ring. Owned by exactly one backend thread or
/// real-time callback; [`CaptureSink::push`] never blocks or allocates.
pub struct CaptureSink {
    producer: rtrb::Producer<f32>,
    ctl: CaptureControl,
}

/// Non-real-time side channel of a [`CaptureSink`]: sample-rate changes and
/// asynchronous failures. Clone it before moving the sink into a callback.
#[derive(Clone)]
pub struct CaptureControl {
    rate: Arc<AtomicU32>,
    self_excluded: Arc<std::sync::atomic::AtomicBool>,
    events: mpsc::Sender<PumpCmd>,
    generation: u64,
}

impl CaptureSink {
    /// Pushes interleaved stereo `f32` at the current sample rate. Returns how
    /// many samples were accepted (the rest is dropped if the pump is behind).
    /// Real-time safe.
    #[inline]
    pub fn push(&mut self, interleaved_stereo: &[f32]) -> usize {
        // Whole frames only, so left/right can never swap.
        let n = interleaved_stereo.len().min(self.producer.slots()) & !1;
        let (done, _rest) = self.producer.push_partial_slice(&interleaved_stereo[..n]);
        done.len()
    }

    /// Pushes `frames` stereo frames of silence. Real-time safe.
    pub fn push_silence(&mut self, frames: usize) -> usize {
        let n = (frames * CHANNELS as usize).min(self.producer.slots()) & !1;
        if let Ok(chunk) = self.producer.write_chunk_uninit(n) {
            chunk.fill_from_iter(std::iter::repeat(0.0f32))
        } else {
            0
        }
    }

    pub fn control(&self) -> CaptureControl {
        self.ctl.clone()
    }
}

impl CaptureControl {
    /// Sets the rate of samples pushed from now on (default 48000). Call it
    /// before the first push if the device is not 48 kHz.
    pub fn set_sample_rate(&self, hz: u32) {
        self.rate.store(hz, Ordering::Relaxed);
    }

    pub fn sample_rate(&self) -> u32 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Whole-system captures: whether mvid-app's own playback is excluded
    /// (default `true`). Windows sets `false` when mvid-app is not inside
    /// Mumble's process tree.
    pub fn set_self_excluded(&self, yes: bool) {
        self.self_excluded.store(yes, Ordering::Relaxed);
    }

    /// Reports that the capture died or turned out to be denied after it
    /// started (e.g. macOS all-zero heuristic). The share continues without
    /// audio. Not real-time safe (allocates).
    pub fn fail(&self, err: CaptureError) {
        let _ = self.events.send(PumpCmd::Failed(self.generation, err));
    }

    /// Reports a problem the capture keeps running through (shown to the
    /// user once as [`AudioStatus::Warning`]). Not real-time safe.
    pub fn warn(&self, err: CaptureError) {
        let _ = self.events.send(PumpCmd::Warn(self.generation, err));
    }
}

/// A running OS capture. Dropping it must stop the capture and release OS
/// resources (join its threads, destroy taps, ...), within ~1 s.
pub trait CaptureBackend: Send {
    /// Short name for logs ("coreaudio-tap", "wasapi-process-loopback", ...).
    fn name(&self) -> &'static str;
}

/// Opens the OS backend for `target`. Synchronous; may block up to a few
/// seconds (WASAPI activation). Runs on the pump thread.
fn start_backend(
    target: &AudioCaptureTarget,
    sink: CaptureSink,
) -> Result<Box<dyn CaptureBackend>, CaptureError> {
    if *target == AudioCaptureTarget::TestTone {
        return test_tone::start(sink);
    }
    #[cfg(target_os = "macos")]
    return macos::start(target, sink);
    #[cfg(target_os = "windows")]
    return windows::start(target, sink);
    #[cfg(target_os = "linux")]
    return linux::start(target, sink);
    #[allow(unreachable_code)]
    {
        let _ = sink;
        Err(CaptureError::Unsupported(
            "Sharing computer audio is not supported on this system.".into(),
        ))
    }
}

/// Starts watching what the user picks in the screen-share picker, before the
/// video capture presents it. `None`: selection cannot be observed here
/// (Windows: known from mvid's picker, [`ScreenAudioOptions::selection`];
/// Linux: whole screens, [`ShareSelection::Display`]).
fn watch_selection(
    on_select: Arc<dyn Fn(ShareSelection) + Send + Sync>,
) -> Option<Result<Box<dyn SelectionWatch>, CaptureError>> {
    #[cfg(target_os = "macos")]
    return Some(macos::watch_picker(on_select));
    #[cfg(not(target_os = "macos"))]
    {
        let _ = on_select;
        None
    }
}

/// A registered picker observer; dropping it unregisters.
pub trait SelectionWatch: Send {}

enum PumpCmd {
    Select(ShareSelection),
    /// Mumble's PID changed (plugin reconnected after a Mumble restart, or
    /// its Welcome came after the share started).
    SetMumblePid(Option<u32>),
    Failed(u64, CaptureError),
    Warn(u64, CaptureError),
    Stop,
}

/// Screen-share audio for one screen share. See the module docs.
pub struct ScreenAudio {
    source: NativeAudioSource,
    track: RtcAudioTrack,
    meter: Arc<AudioMeter>,
    status: Arc<Mutex<AudioStatus>>,
    cmd: mpsc::Sender<PumpCmd>,
    thread: Option<JoinHandle<()>>,
    _watch: Option<Box<dyn SelectionWatch>>,
}

impl ScreenAudio {
    /// Creates the 48 kHz stereo source/track (no echo cancellation, noise
    /// suppression or gain control) and starts the pump. On macOS this
    /// registers the picker observer and returns before the user picks, so
    /// call it *before* starting the screen [`super::source::LocalVideo`].
    /// `on_status` is called from the pump thread on every change.
    pub fn start(opts: ScreenAudioOptions, on_status: AudioStatusFn) -> std::io::Result<Self> {
        let source =
            NativeAudioSource::new(AudioSourceOptions::default(), SAMPLE_RATE, CHANNELS, 0);
        let track = LkRuntime::instance()
            .pc_factory()
            .create_audio_track("mvid-screen-audio", source.clone());
        let meter = Arc::new(AudioMeter::new());
        let status = Arc::new(Mutex::new(AudioStatus::Starting));
        let (tx, rx) = mpsc::channel();

        let mut watch = None;
        if !opts.test_tone {
            let sel_tx = tx.clone();
            let on_select: Arc<dyn Fn(ShareSelection) + Send + Sync> = Arc::new(move |s| {
                let _ = sel_tx.send(PumpCmd::Select(s));
            });
            match watch_selection(on_select) {
                None => {
                    let sel = opts.selection.clone().unwrap_or(ShareSelection::Display);
                    let _ = tx.send(PumpCmd::Select(sel));
                }
                Some(Ok(w)) => watch = Some(w),
                Some(Err(e)) => {
                    let _ = tx.send(PumpCmd::Failed(0, e));
                }
            }
        }

        let pump = Pump {
            source: source.clone(),
            meter: meter.clone(),
            status: status.clone(),
            on_status,
            opts,
            self_pid: std::process::id(),
            tx: tx.clone(),
        };
        let thread = std::thread::Builder::new()
            .name("mvid-screen-audio".into())
            .spawn(move || pump.run(rx))?;
        Ok(Self {
            source,
            track,
            meter,
            status,
            cmd: tx,
            thread: Some(thread),
            _watch: watch,
        })
    }

    /// For SFU publishing (`RtcAudioSource::Native`).
    pub fn source(&self) -> NativeAudioSource {
        self.source.clone()
    }

    /// For P2P peer connections (`MediaStreamTrack::Audio`).
    pub fn track(&self) -> RtcAudioTrack {
        self.track.clone()
    }

    pub fn status(&self) -> AudioStatus {
        self.status.lock().clone()
    }

    /// Whether audio is flowing (announce `screen_audio = true` only then).
    pub fn is_capturing(&self) -> bool {
        matches!(*self.status.lock(), AudioStatus::Capturing { .. })
    }

    /// Mumble's PID as now known (see [`PumpCmd::SetMumblePid`]): a running
    /// capture is re-targeted so the new Mumble is excluded; `None` pauses
    /// whole-screen audio until it is known again.
    pub fn set_mumble_pid(&self, pid: Option<u32>) {
        let _ = self.cmd.send(PumpCmd::SetMumblePid(pid));
    }

    /// Level of what we send (stats overlay, tests).
    pub fn meter(&self) -> Arc<AudioMeter> {
        self.meter.clone()
    }

    /// Stops capture and joins the pump. Also done on drop.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self._watch = None;
        let _ = self.cmd.send(PumpCmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for ScreenAudio {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Ring capacity: 1 s of 48 kHz stereo (0.5 s at 96 kHz).
const RING_SAMPLES: usize = (SAMPLE_RATE * CHANNELS) as usize;
/// Drop backlog beyond this (ms) down to [`BACKLOG_KEEP_MS`].
const BACKLOG_MAX_MS: u32 = 200;
const BACKLOG_KEEP_MS: u32 = 40;
/// Fill silence when the backend is this far (in 10 ms frames) behind the
/// wall clock with an empty ring (generous: a device clock slightly slower
/// than the system clock must not get gaps inserted).
const SILENCE_AFTER_FRAMES: u64 = 10;

struct Pump {
    source: NativeAudioSource,
    meter: Arc<AudioMeter>,
    status: Arc<Mutex<AudioStatus>>,
    on_status: AudioStatusFn,
    opts: ScreenAudioOptions,
    self_pid: u32,
    tx: mpsc::Sender<PumpCmd>,
}

struct Active {
    /// Held to keep the capture running; dropping stops it.
    _backend: Box<dyn CaptureBackend>,
    consumer: rtrb::Consumer<f32>,
    rate: Arc<AtomicU32>,
    self_excluded: Arc<std::sync::atomic::AtomicBool>,
    scope: AudioScope,
    started: Instant,
    sent: u64,
    reported: bool,
    /// Rate the ring's samples were read at last (flush on change).
    last_rate: u32,
}

impl Pump {
    fn set_status(&self, s: AudioStatus) {
        {
            let mut cur = self.status.lock();
            if *cur == s {
                return;
            }
            *cur = s.clone();
        }
        match &s {
            AudioStatus::Unavailable(e) => tracing::warn!(error = %e, "screen audio unavailable"),
            other => tracing::info!(status = ?other, "screen audio"),
        }
        (self.on_status)(s);
    }

    fn open(&self, target: AudioCaptureTarget, generation: u64) -> Result<Active, CaptureError> {
        let (producer, consumer) = rtrb::RingBuffer::new(RING_SAMPLES);
        let rate = Arc::new(AtomicU32::new(SAMPLE_RATE));
        let self_excluded = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sink = CaptureSink {
            producer,
            ctl: CaptureControl {
                rate: rate.clone(),
                self_excluded: self_excluded.clone(),
                events: self.tx.clone(),
                generation,
            },
        };
        let scope = match &target {
            AudioCaptureTarget::WholeSystemExcept { .. } => AudioScope::WholeSystem,
            AudioCaptureTarget::AppTrees { .. } => AudioScope::Apps,
            AudioCaptureTarget::TestTone => AudioScope::TestTone,
        };
        tracing::info!(?target, "opening screen audio capture");
        let backend = start_backend(&target, sink)?;
        tracing::info!(backend = backend.name(), "screen audio capture running");
        Ok(Active {
            _backend: backend,
            consumer,
            rate,
            self_excluded,
            scope,
            started: Instant::now(),
            sent: 0,
            reported: false,
            last_rate: SAMPLE_RATE,
        })
    }

    fn run(self, rx: mpsc::Receiver<PumpCmd>) {
        let mut active: Option<Active> = None;
        let mut generation = 0u64;
        let mut resampler: Option<AudioResampler> = None;
        let mut buf_f32: Vec<f32> = Vec::with_capacity(RING_SAMPLES);
        let mut buf_i16: Vec<i16> = Vec::with_capacity(RING_SAMPLES);
        let silence = vec![0i16; FRAME_SAMPLES];

        let mut mumble_pid = self.opts.mumble_pid;
        let mut selection: Option<ShareSelection> = None;
        if self.opts.test_tone {
            let _ = self.tx.send(PumpCmd::Select(ShareSelection::Display));
        }

        loop {
            // Idle (no capture): wake up rarely, commands still arrive at once.
            let wait = if active.is_some() { 5 } else { 1000 };
            let retarget = match rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(PumpCmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(PumpCmd::Select(sel)) => {
                    selection = Some(sel);
                    true
                }
                Ok(PumpCmd::SetMumblePid(pid)) => {
                    let changed = pid != mumble_pid;
                    mumble_pid = pid;
                    changed && selection.is_some() && !self.opts.test_tone
                }
                Ok(PumpCmd::Failed(g, e)) => {
                    if g == 0 || g == generation {
                        active = None;
                        self.set_status(AudioStatus::Unavailable(e));
                    }
                    false
                }
                Ok(PumpCmd::Warn(g, e)) => {
                    if g == generation && active.is_some() {
                        tracing::warn!(error = %e, "screen audio warning");
                        (self.on_status)(AudioStatus::Warning(e));
                    }
                    false
                }
                Err(mpsc::RecvTimeoutError::Timeout) => false,
            };
            if retarget && let Some(sel) = &selection {
                // Re-target: drop the old backend first (macOS taps cannot be
                // edited live); the source/track stay the same.
                active = None;
                generation += 1;
                let target = if self.opts.test_tone {
                    Ok(AudioCaptureTarget::TestTone)
                } else {
                    target_for(sel, mumble_pid, self.self_pid)
                };
                match target.and_then(|t| self.open(t, generation)) {
                    Ok(a) => active = Some(a),
                    Err(e) => self.set_status(AudioStatus::Unavailable(e)),
                }
            }

            let Some(a) = active.as_mut() else { continue };
            if !a.reported {
                a.reported = true;
                self.set_status(AudioStatus::Capturing {
                    scope: a.scope.clone(),
                    self_excluded: a.self_excluded.load(Ordering::Relaxed),
                });
            }
            let rate = a.rate.load(Ordering::Relaxed).max(8000);
            if rate % 100 != 0 {
                // 10 ms chunks (what the resampler takes) need whole frames.
                active = None;
                self.set_status(AudioStatus::Unavailable(CaptureError::Unsupported(
                    format!(
                        "Computer audio is not shared: the output device runs at {rate} Hz, \
                     which mvid cannot capture (use 44.1 or 48 kHz)."
                    ),
                )));
                continue;
            }
            if rate != a.last_rate {
                // Samples still queued were captured at the old rate.
                a.last_rate = rate;
                let n = a.consumer.slots();
                if let Ok(c) = a.consumer.read_chunk(n) {
                    c.commit_all();
                }
                resampler = None;
            }
            let chunk = (rate / 100 * CHANNELS) as usize;

            // Drift/backlog: never let latency build up.
            let avail = a.consumer.slots();
            let max = (rate * CHANNELS * BACKLOG_MAX_MS / 1000) as usize;
            if avail > max {
                let keep = (rate * CHANNELS * BACKLOG_KEEP_MS / 1000) as usize;
                let drop_n = (avail - keep) / chunk * chunk;
                if let Ok(c) = a.consumer.read_chunk(drop_n) {
                    c.commit_all();
                }
                self.meter.add_dropped((drop_n / chunk) as u64);
            }

            let mut pushed_any = false;
            while a.consumer.slots() >= chunk {
                buf_f32.clear();
                buf_f32.resize(chunk, 0.0);
                if a.consumer.pop_entire_slice(&mut buf_f32).is_err() {
                    break;
                }
                buf_i16.clear();
                buf_i16.extend(buf_f32.iter().map(|s| f32_to_i16(*s)));
                let data: &[i16] = if rate == SAMPLE_RATE {
                    &buf_i16
                } else {
                    resampler
                        .get_or_insert_with(AudioResampler::default)
                        .remix_and_resample(
                            &buf_i16,
                            rate / 100,
                            CHANNELS,
                            rate,
                            CHANNELS,
                            SAMPLE_RATE,
                        )
                };
                if data.len() != FRAME_SAMPLES {
                    continue;
                }
                self.meter.record_i16(data);
                capture(&self.source, data);
                a.sent += 1;
                pushed_any = true;
            }

            // Silence fill: keep RTP timing continuous while the backend is
            // quiet (WASAPI loopback delivers nothing when nothing plays).
            if !pushed_any {
                let expected = (a.started.elapsed().as_millis() / 10) as u64;
                if expected > a.sent + SILENCE_AFTER_FRAMES {
                    let n = expected - a.sent - 1;
                    for _ in 0..n {
                        capture(&self.source, &silence);
                    }
                    self.meter.add_filled(n);
                    self.meter.record_i16(&silence);
                    a.sent += n;
                }
            }
        }
        drop(active);
        self.set_status(AudioStatus::Stopped);
    }
}

fn capture(source: &NativeAudioSource, data: &[i16]) {
    let frame = AudioFrame {
        data: data.into(),
        sample_rate: SAMPLE_RATE,
        num_channels: CHANNELS,
        samples_per_channel: FRAME_SAMPLES_PER_CHANNEL,
    };
    // queue_size_ms = 0: synchronous fast path, the future is ready at once.
    match source.capture_frame(&frame).now_or_never() {
        Some(Ok(())) => {}
        Some(Err(e)) => tracing::debug!(error = %e.message, "audio capture_frame failed"),
        None => tracing::debug!("audio capture_frame did not complete synchronously"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        assert_eq!(
            target_for(&ShareSelection::Display, Some(10), 20),
            Ok(AudioCaptureTarget::WholeSystemExcept { pids: vec![10, 20] })
        );
        assert!(target_for(&ShareSelection::Display, None, 20).is_err());
        assert_eq!(
            target_for(&ShareSelection::Apps { pids: vec![10, 30] }, Some(10), 20),
            Ok(AudioCaptureTarget::AppTrees {
                pids: vec![30],
                exclude: vec![10, 20]
            })
        );
        assert!(target_for(&ShareSelection::Apps { pids: vec![20] }, Some(10), 20).is_err());
        assert!(target_for(&ShareSelection::UnknownApp, Some(10), 20).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_tone_flows_into_the_source() {
        let statuses = Arc::new(Mutex::new(Vec::new()));
        let st = statuses.clone();
        let audio = ScreenAudio::start(
            ScreenAudioOptions {
                mumble_pid: None,
                test_tone: true,
                selection: None,
            },
            Arc::new(move |s| st.lock().push(s)),
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(audio.is_capturing(), "{:?}", audio.status());
        let m = audio.meter();
        assert!(m.frames() >= 30, "frames {}", m.frames());
        // Two sines of amplitude 0.25: RMS 0.25/sqrt(2).
        assert!((m.rms() - 0.1768).abs() < 0.01, "rms {}", m.rms());
        audio.stop();
        let st = statuses.lock().clone();
        assert_eq!(st.last(), Some(&AudioStatus::Stopped), "{st:?}");
    }
}
