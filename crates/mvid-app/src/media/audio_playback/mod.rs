//! Playback of watched streams' screen-share audio (docs/design/audio-streaming.md §5).
//!
//! Design:
//! * libwebrtc keeps its default *synthetic* audio device (never
//!   `acquire_platform_adm`): received tracks are decoded but not played.
//! * per watched stream: a tokio task reads `NativeAudioStream::with_options(
//!   track, 48000, 2, queue_size_frames: Some(10))` (10 ms `i16` frames) into
//!   a per-stream `rtrb` ring (200 ms) and updates that stream's
//!   [`AudioMeter`];
//! * one `mvid-audio-mix` thread keeps the device ring at ~40 ms: every 10 ms
//!   frame it sums all streams × gain (0 if muted / suppressed), clamps, and
//!   pushes; per-stream drift control drops one frame when a stream ring holds
//!   more than 120 ms and inserts silence when it is empty (a stream that ran dry
//!   waits for 30 ms of audio again before it plays, so jitter does not turn
//!   into crackle);
//! * one OS output device (`macos.rs` AudioQueue, `windows.rs` WASAPI shared
//!   render on the default console endpoint, `linux.rs` libpulse-simple
//!   playback) pulls `f32` from the device ring in its own callback/thread and
//!   zero-fills on underrun. Opened when the first stream is added, closed
//!   2 s after the last one is removed (the mixer thread ends with it).
//!   Default-device changes: macOS follows them (AudioQueue on the system
//!   default output); Windows re-opens only on `AUDCLNT_E_DEVICE_INVALIDATED`
//!   (device removed or its format changed; a mere default-device switch
//!   would need an `IMMNotificationClient`, so playback stays on the old
//!   device until the next stream); Linux: the server moves the stream.
//!
//! Nothing here asks the UI to repaint.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::webrtc::audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions};
use livekit::webrtc::audio_track::RtcAudioTrack;
use parking_lot::Mutex;
use tokio::task::JoinHandle;

use super::TileKey;
use super::audio::{AudioMeter, CHANNELS, FRAME_SAMPLES, SAMPLE_RATE, i16_to_f32};

/// Interleaved samples per millisecond (48 kHz stereo).
const SAMPLES_PER_MS: usize = (SAMPLE_RATE * CHANNELS / 1000) as usize;
/// Per-stream ring: 200 ms.
const STREAM_RING: usize = 200 * SAMPLES_PER_MS;
/// A stream holding more than this is behind: drop one frame.
const STREAM_MAX: usize = 120 * SAMPLES_PER_MS;
/// A stream (re)starts playing once this much is buffered.
const STREAM_PRIME: usize = 30 * SAMPLES_PER_MS;
/// Device ring capacity and the fill level the mixer keeps.
const DEVICE_RING: usize = 200 * SAMPLES_PER_MS;
const DEVICE_TARGET: usize = 40 * SAMPLES_PER_MS;
/// The device stays open this long after the last stream left.
const CLOSE_AFTER: Duration = Duration::from_secs(2);
/// Mixer wake-up interval.
const MIX_TICK: Duration = Duration::from_millis(10);
/// Highest volume (200 %).
pub const MAX_VOLUME: f32 = 2.0;

/// Per-stream volume (slider position 0.0..=2.0, 1.0 = as sent; see
/// [`StreamGain::factor`] for the loudness curve) and mute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamGain {
    pub volume: f32,
    pub muted: bool,
}

impl Default for StreamGain {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
        }
    }
}

impl StreamGain {
    /// The factor applied to samples.
    ///
    /// Loudness is heard roughly logarithmically, so a linear factor left
    /// the middle of the slider sounding almost the same and 5 % still
    /// loud. Up to 100 % the factor is cubic (an even spread in dB: 70 % is
    /// about -9 dB, 50 % -18 dB, 20 % -42 dB, 5 % -78 dB, 0 % silent);
    /// above it, it rises linearly to 2x (+6 dB) at 200 %.
    pub fn factor(&self) -> f32 {
        if self.muted || !self.volume.is_finite() {
            return 0.0;
        }
        let v = self.volume.clamp(0.0, MAX_VOLUME);
        if v <= 1.0 { v * v * v } else { v }
    }
}

/// Why the output device could not be opened (logged; shown once).
#[derive(Clone, Debug, thiserror::Error)]
#[error("{0}")]
pub struct OutputError(pub String);

/// An open OS output device pulling interleaved stereo `f32` at 48 kHz from
/// the ring given to [`open_output`]. Dropping it stops and closes the device.
pub(crate) trait OutputDevice: Send {
    fn name(&self) -> &'static str;
}

/// Opens the default output device (48 kHz stereo `f32`, ~10 ms buffers).
pub(crate) fn open_output(ring: rtrb::Consumer<f32>) -> Result<Box<dyn OutputDevice>, OutputError> {
    #[cfg(target_os = "macos")]
    return macos::open_output(ring);
    #[cfg(target_os = "windows")]
    return windows::open_output(ring);
    #[cfg(target_os = "linux")]
    return linux::open_output(ring);
    #[allow(unreachable_code)]
    {
        let _ = ring;
        Err(OutputError(
            "audio output is not supported on this system".into(),
        ))
    }
}

/// Gain readable from the mixer without locks.
#[derive(Debug, Default)]
struct GainCell {
    /// Linear factor (volume, 0 when muted) as `f32` bits.
    factor: AtomicU32,
}

impl GainCell {
    fn new(g: StreamGain) -> Self {
        let c = Self::default();
        c.set(g);
        c
    }
    fn set(&self, g: StreamGain) {
        self.factor.store(g.factor().to_bits(), Ordering::Relaxed);
    }
    fn get(&self) -> f32 {
        f32::from_bits(self.factor.load(Ordering::Relaxed))
    }
}

/// One stream as the mixer sees it.
struct MixInput {
    id: u64,
    ring: rtrb::Consumer<f32>,
    gain: Arc<GainCell>,
    meter: Arc<AudioMeter>,
    primed: bool,
}

#[derive(Default)]
struct MixState {
    inputs: Vec<MixInput>,
    /// A mixer thread is running (it clears this, under the lock, when it
    /// decides to end).
    running: bool,
}

struct MixShared {
    state: Mutex<MixState>,
    suppressed: AtomicBool,
}

/// The last received samples of a stream (tests and diagnostics; only
/// kept while [`AudioPlayback::set_recording`] is on).
type Recording = Arc<Mutex<VecDeque<f32>>>;

struct Stream {
    id: u64,
    gain: Arc<GainCell>,
    meter: Arc<AudioMeter>,
    reader: JoinHandle<()>,
    recording: Recording,
}

/// All screen-share audio playback of this app. One instance, shared by P2P
/// and SFU (`Arc`).
pub struct AudioPlayback {
    streams: Mutex<HashMap<TileKey, Stream>>,
    /// Remembered gains (survive stop/start of watching within a run).
    gains: Mutex<HashMap<TileKey, StreamGain>>,
    mix: Arc<MixShared>,
    next_id: std::sync::atomic::AtomicU64,
    /// Samples to keep per stream for [`Self::recorded`] (0 = none).
    record: AtomicUsize,
}

impl AudioPlayback {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            streams: Mutex::new(HashMap::new()),
            gains: Mutex::new(HashMap::new()),
            mix: Arc::new(MixShared {
                state: Mutex::new(MixState::default()),
                suppressed: AtomicBool::new(false),
            }),
            next_id: std::sync::atomic::AtomicU64::new(1),
            record: AtomicUsize::new(0),
        })
    }

    /// Starts playing `track` for `tile` (replacing an earlier track for the
    /// same tile). Call from within the tokio runtime. Returns an id for
    /// [`Self::remove_if`].
    pub fn add(&self, tile: TileKey, track: RtcAudioTrack) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let gain = Arc::new(GainCell::new(self.gain(tile)));
        let meter = Arc::new(AudioMeter::new());
        let (producer, consumer) = rtrb::RingBuffer::new(STREAM_RING);
        let recording: Recording = Arc::default();
        let keep = self.record.load(Ordering::Relaxed);
        let reader = tokio::spawn(read_stream(
            track,
            tile,
            meter.clone(),
            producer,
            (keep > 0).then(|| (recording.clone(), keep)),
        ));
        let old = self.streams.lock().insert(
            tile,
            Stream {
                id,
                gain: gain.clone(),
                meter: meter.clone(),
                reader,
                recording,
            },
        );
        let spawn = {
            let mut st = self.mix.state.lock();
            if let Some(old) = &old {
                st.inputs.retain(|i| i.id != old.id);
            }
            st.inputs.push(MixInput {
                id,
                ring: consumer,
                gain,
                meter,
                primed: false,
            });
            !std::mem::replace(&mut st.running, true)
        };
        if let Some(old) = old {
            old.reader.abort();
        }
        tracing::info!(?tile, "stream audio: playing");
        if spawn {
            let mix = self.mix.clone();
            if let Err(e) = std::thread::Builder::new()
                .name("mvid-audio-mix".into())
                .spawn(move || mixer(mix))
            {
                tracing::warn!(error = %e, "could not start the audio mixer");
                self.mix.state.lock().running = false;
            }
        }
        id
    }

    /// Stops playing `tile` (stopped watching, track ended, peer left).
    pub fn remove(&self, tile: TileKey) {
        let Some(s) = self.streams.lock().remove(&tile) else {
            return;
        };
        s.reader.abort();
        self.mix.state.lock().inputs.retain(|i| i.id != s.id);
        tracing::info!(?tile, "stream audio: stopped");
    }

    /// Stops `tile` only if it still plays the track added as `id` (a
    /// connection closing after a newer one for the same tile started).
    pub fn remove_if(&self, tile: TileKey, id: u64) {
        let s = {
            let mut streams = self.streams.lock();
            if streams.get(&tile).is_none_or(|s| s.id != id) {
                return;
            }
            streams.remove(&tile)
        };
        if let Some(s) = s {
            s.reader.abort();
            self.mix.state.lock().inputs.retain(|i| i.id != s.id);
            tracing::info!(?tile, "stream audio: stopped");
        }
    }

    /// Sets and remembers the volume/mute of `tile`.
    pub fn set_gain(&self, tile: TileKey, gain: StreamGain) {
        let gain = StreamGain {
            volume: if gain.volume.is_finite() {
                gain.volume.clamp(0.0, MAX_VOLUME)
            } else {
                1.0
            },
            muted: gain.muted,
        };
        self.gains.lock().insert(tile, gain);
        if let Some(s) = self.streams.lock().get(&tile) {
            s.gain.set(gain);
        }
    }

    /// Current (or remembered) gain of `tile`.
    pub fn gain(&self, tile: TileKey) -> StreamGain {
        self.gains.lock().get(&tile).copied().unwrap_or_default()
    }

    /// Mutes all playback while set (a whole-screen audio share on Windows
    /// that could not exclude mvid-app, `AudioStatus::Capturing {
    /// self_excluded: false }`).
    pub fn set_suppressed(&self, yes: bool) {
        self.mix.suppressed.store(yes, Ordering::Relaxed);
    }

    pub fn is_suppressed(&self) -> bool {
        self.mix.suppressed.load(Ordering::Relaxed)
    }

    pub fn is_playing(&self, tile: TileKey) -> bool {
        self.streams.lock().contains_key(&tile)
    }

    /// Tiles whose audio is being played.
    pub fn playing(&self) -> Vec<TileKey> {
        self.streams.lock().keys().copied().collect()
    }

    /// Level of what `tile` plays (before gain): stats overlay and tests.
    pub fn meter(&self, tile: TileKey) -> Option<Arc<AudioMeter>> {
        self.streams.lock().get(&tile).map(|s| s.meter.clone())
    }

    /// Keep the last `samples` interleaved samples of streams added from
    /// now on, for [`Self::recorded`] (tests: checking what arrived).
    pub fn set_recording(&self, samples: usize) {
        self.record.store(samples, Ordering::Relaxed);
    }

    /// The last received samples of `tile` (interleaved stereo, before
    /// gain), when recording was on as it was added.
    pub fn recorded(&self, tile: TileKey) -> Vec<f32> {
        self.streams
            .lock()
            .get(&tile)
            .map(|s| s.recording.lock().iter().copied().collect())
            .unwrap_or_default()
    }

    /// Stops everything (shutdown).
    pub fn clear(&self) {
        let tiles = self.playing();
        for t in tiles {
            self.remove(t);
        }
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        for (_, s) in self.streams.lock().drain() {
            s.reader.abort();
        }
        self.mix.state.lock().inputs.clear();
    }
}

/// Reads decoded 10 ms frames of one stream into its ring.
async fn read_stream(
    track: RtcAudioTrack,
    tile: TileKey,
    meter: Arc<AudioMeter>,
    mut ring: rtrb::Producer<f32>,
    record: Option<(Recording, usize)>,
) {
    let mut stream = NativeAudioStream::with_options(
        track,
        SAMPLE_RATE as i32,
        CHANNELS as i32,
        NativeAudioStreamOptions {
            queue_size_frames: Some(10),
        },
    );
    let mut buf: Vec<f32> = Vec::with_capacity(FRAME_SAMPLES * 2);
    let mut n: u64 = 0;
    while let Some(frame) = stream.next().await {
        n += 1;
        if n == 1 {
            tracing::info!(
                ?tile,
                rate = frame.sample_rate,
                channels = frame.num_channels,
                "first stream audio frame"
            );
        }
        meter.record_i16(&frame.data);
        buf.clear();
        if frame.num_channels == CHANNELS {
            buf.extend(frame.data.iter().map(|s| i16_to_f32(*s)));
        } else if frame.num_channels == 1 {
            buf.extend(frame.data.iter().flat_map(|s| {
                let v = i16_to_f32(*s);
                [v, v]
            }));
        } else {
            continue;
        }
        let (done, _) = ring.push_partial_slice(&buf);
        if done.len() < buf.len() {
            meter.add_dropped(1);
        }
        if let Some((rec, keep)) = &record {
            let mut r = rec.lock();
            r.extend(buf.iter().copied());
            let extra = r.len().saturating_sub(*keep);
            r.drain(..extra);
        }
    }
    tracing::info!(?tile, frames = n, "stream audio ended");
}

/// Mixes one 10 ms frame of every input into `out` (cleared first).
fn mix_frame(inputs: &mut [MixInput], suppressed: bool, out: &mut [f32], tmp: &mut [f32]) {
    out.fill(0.0);
    for input in inputs.iter_mut() {
        let avail = input.ring.slots();
        if avail > STREAM_MAX {
            // Behind (clock drift, a burst after a stall): catch up by one
            // frame.
            if let Ok(c) = input.ring.read_chunk(FRAME_SAMPLES) {
                c.commit_all();
                input.meter.add_dropped(1);
            }
        }
        if !input.primed {
            if input.ring.slots() < STREAM_PRIME {
                continue;
            }
            input.primed = true;
        }
        if input.ring.slots() < FRAME_SAMPLES {
            input.primed = false;
            input.meter.add_filled(1);
            continue;
        }
        if input.ring.pop_entire_slice(tmp).is_err() {
            continue;
        }
        let g = if suppressed { 0.0 } else { input.gain.get() };
        if g == 0.0 {
            continue;
        }
        for (o, s) in out.iter_mut().zip(tmp.iter()) {
            *o += s * g;
        }
    }
    for o in out.iter_mut() {
        *o = o.clamp(-1.0, 1.0);
    }
}

/// Logged once per run when no output device can be opened.
static OUTPUT_WARNED: AtomicBool = AtomicBool::new(false);

/// The mixer thread: opens the device, keeps its ring at
/// [`DEVICE_TARGET`], and ends (closing the device) [`CLOSE_AFTER`] after
/// the last input left.
fn mixer(mix: Arc<MixShared>) {
    let (mut producer, consumer) = rtrb::RingBuffer::new(DEVICE_RING);
    let device = match open_output(consumer) {
        Ok(d) => {
            tracing::info!(device = d.name(), "stream audio output opened");
            Some(d)
        }
        Err(e) => {
            if !OUTPUT_WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(error = %e, "no audio output: stream audio is not played");
            } else {
                tracing::debug!(error = %e, "no audio output");
            }
            None
        }
    };
    let mut out = vec![0.0f32; FRAME_SAMPLES];
    let mut tmp = vec![0.0f32; FRAME_SAMPLES];
    let started = Instant::now();
    let mut produced: u64 = 0;
    let mut idle_since: Option<Instant> = None;
    loop {
        let frames = if device.is_some() {
            let fill = DEVICE_RING - producer.slots();
            DEVICE_TARGET.saturating_sub(fill).div_ceil(FRAME_SAMPLES)
        } else {
            // No device: consume at wall-clock pace so rings do not fill up.
            let due = (started.elapsed().as_millis() / 10) as u64;
            due.saturating_sub(produced).min(20) as usize
        };
        {
            let mut st = mix.state.lock();
            if st.inputs.is_empty() {
                let since = *idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= CLOSE_AFTER {
                    st.running = false;
                    break;
                }
            } else {
                idle_since = None;
            }
            let suppressed = mix.suppressed.load(Ordering::Relaxed);
            for _ in 0..frames {
                mix_frame(&mut st.inputs, suppressed, &mut out, &mut tmp);
                if device.is_some() {
                    let _ = producer.push_partial_slice(&out);
                }
            }
        }
        produced += frames as u64;
        std::thread::sleep(MIX_TICK);
    }
    drop(device);
    tracing::info!("stream audio output closed");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(gain: f32) -> (rtrb::Producer<f32>, MixInput) {
        let (p, c) = rtrb::RingBuffer::new(STREAM_RING);
        let g = Arc::new(GainCell::default());
        g.factor.store(gain.to_bits(), Ordering::Relaxed);
        (
            p,
            MixInput {
                id: 0,
                ring: c,
                gain: g,
                meter: Arc::new(AudioMeter::new()),
                primed: false,
            },
        )
    }

    #[test]
    fn mixes_with_gain_priming_and_drift_control() {
        let mut out = vec![0.0; FRAME_SAMPLES];
        let mut tmp = vec![0.0; FRAME_SAMPLES];
        let (mut pa, a) = input(1.0);
        let (mut pb, b) = input(0.5);
        let mut inputs = vec![a, b];
        // Not primed yet: silence.
        let _ = pa.push_partial_slice(&[0.25; FRAME_SAMPLES]);
        mix_frame(&mut inputs, false, &mut out, &mut tmp);
        assert!(out.iter().all(|s| *s == 0.0));
        // 40 ms buffered on both: they play, b at half volume.
        let _ = pa.push_partial_slice(&[0.25; 3 * FRAME_SAMPLES]);
        let _ = pb.push_partial_slice(&[0.5; 4 * FRAME_SAMPLES]);
        mix_frame(&mut inputs, false, &mut out, &mut tmp);
        assert!(out.iter().all(|s| (*s - 0.5).abs() < 1e-6), "{}", out[0]);
        // Suppressed: consumed but silent.
        mix_frame(&mut inputs, true, &mut out, &mut tmp);
        assert!(out.iter().all(|s| *s == 0.0));
        assert_eq!(inputs[0].ring.slots(), 2 * FRAME_SAMPLES);
        // Clamped.
        inputs[1].gain.set(StreamGain {
            volume: 2.0,
            muted: false,
        });
        let _ = pb.push_partial_slice(&[0.9; 4 * FRAME_SAMPLES]);
        mix_frame(&mut inputs, false, &mut out, &mut tmp);
        assert!(out.iter().all(|s| *s == 1.0));
        // Too much buffered: one frame dropped on top of the one played.
        let before = inputs[1].ring.slots();
        let _ = pb.push_partial_slice(&[0.0; 12 * FRAME_SAMPLES]);
        let filled = before + 12 * FRAME_SAMPLES;
        assert!(filled > STREAM_MAX);
        mix_frame(&mut inputs, false, &mut out, &mut tmp);
        assert_eq!(inputs[1].ring.slots(), filled - 2 * FRAME_SAMPLES);
        assert_eq!(inputs[1].meter.dropped(), 1);
    }

    #[test]
    fn volume_follows_a_loudness_curve() {
        let db = |volume: f32| {
            20.0 * StreamGain {
                volume,
                muted: false,
            }
            .factor()
            .log10()
        };
        assert_eq!(db(1.0), 0.0);
        assert!((db(0.5) + 18.06).abs() < 0.1, "{}", db(0.5));
        assert!(db(0.05) < -75.0, "{}", db(0.05));
        assert!((db(2.0) - 6.02).abs() < 0.1, "{}", db(2.0));
        let f = |volume| {
            StreamGain {
                volume,
                muted: false,
            }
            .factor()
        };
        assert_eq!(f(0.0), 0.0);
        // Rising everywhere, continuous at 100 %.
        let mut last = 0.0;
        for i in 1..=200 {
            let x = f(i as f32 / 100.0);
            assert!(x > last, "{i}");
            last = x;
        }
        assert!((f(1.01) - f(0.99)).abs() < 0.05);
    }

    #[test]
    fn gains_are_remembered_and_clamped() {
        let p = AudioPlayback::new();
        let t = TileKey::remote(3, mvid_proto::StreamKind::Screen);
        assert_eq!(p.gain(t), StreamGain::default());
        p.set_gain(
            t,
            StreamGain {
                volume: 5.0,
                muted: true,
            },
        );
        assert_eq!(
            p.gain(t),
            StreamGain {
                volume: 2.0,
                muted: true
            }
        );
        assert_eq!(p.gain(t).factor(), 0.0);
        assert!(!p.is_playing(t));
        p.set_suppressed(true);
        assert!(p.is_suppressed());
    }
}
