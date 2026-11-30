//! Shared audio constants and helpers for screen-share audio
//! (docs/design/audio-streaming.md).
//!
//! Everything that crosses into libwebrtc is 48 kHz, stereo, interleaved,
//! in 10 ms frames ([`FRAME_SAMPLES_PER_CHANNEL`]). Capture backends and the
//! playback mixer exchange interleaved stereo `f32` in [-1, 1].
//!
//! [`AudioMeter`] is the one place levels are kept: atomics only, written from
//! audio threads, read by the stats overlay and tests. Nothing here asks the UI
//! to repaint.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Sample rate of every audio track mvid sends or receives.
pub const SAMPLE_RATE: u32 = 48_000;
/// Channel count of every audio track mvid sends or receives.
pub const CHANNELS: u32 = 2;
/// Samples per channel in one 10 ms frame at [`SAMPLE_RATE`].
pub const FRAME_SAMPLES_PER_CHANNEL: u32 = SAMPLE_RATE / 100;
/// Interleaved samples in one 10 ms stereo frame.
pub const FRAME_SAMPLES: usize = (FRAME_SAMPLES_PER_CHANNEL * CHANNELS) as usize;
/// Opus target bitrate for screen-share audio (P2P sender encodings and SFU
/// `AudioEncoding`).
pub const OPUS_MAX_BITRATE: u64 = 128_000;

/// Level/throughput counters for one audio stream (local capture or one
/// watched remote stream). Lock-free; cheap to update every 10 ms.
#[derive(Debug, Default)]
pub struct AudioMeter {
    /// RMS of the last 10 ms frame (both channels), as `f32` bits.
    rms_bits: AtomicU32,
    /// Peak absolute sample of the last frame, as `f32` bits.
    peak_bits: AtomicU32,
    /// 10 ms frames processed.
    frames: AtomicU64,
    /// 10 ms frames that had to be invented (silence fill / underrun).
    filled: AtomicU64,
    /// 10 ms frames thrown away (overflow / drift correction).
    dropped: AtomicU64,
}

impl AudioMeter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one interleaved `f32` frame.
    pub fn record_f32(&self, samples: &[f32]) {
        let (rms, peak) = rms_peak_f32(samples);
        self.store(rms, peak);
    }

    /// Records one interleaved `i16` frame.
    pub fn record_i16(&self, samples: &[i16]) {
        let (rms, peak) = rms_peak_i16(samples);
        self.store(rms, peak);
    }

    fn store(&self, rms: f32, peak: f32) {
        self.rms_bits.store(rms.to_bits(), Ordering::Relaxed);
        self.peak_bits.store(peak.to_bits(), Ordering::Relaxed);
        self.frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_filled(&self, n: u64) {
        self.filled.fetch_add(n, Ordering::Relaxed);
    }

    pub fn add_dropped(&self, n: u64) {
        self.dropped.fetch_add(n, Ordering::Relaxed);
    }

    /// RMS of the last frame, linear 0..1.
    pub fn rms(&self) -> f32 {
        f32::from_bits(self.rms_bits.load(Ordering::Relaxed))
    }

    /// Peak of the last frame, linear 0..1.
    pub fn peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed))
    }

    /// RMS of the last frame in dBFS (-inf for silence, clamped to -120).
    pub fn rms_dbfs(&self) -> f32 {
        to_dbfs(self.rms())
    }

    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn filled(&self) -> u64 {
        self.filled.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Linear amplitude to dBFS, clamped to -120.
pub fn to_dbfs(v: f32) -> f32 {
    if v <= 1e-6 {
        -120.0
    } else {
        (20.0 * v.log10()).max(-120.0)
    }
}

/// (RMS, peak) of interleaved `f32` samples.
pub fn rms_peak_f32(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum = 0.0f64;
    let mut peak = 0.0f32;
    for &s in samples {
        sum += (s as f64) * (s as f64);
        peak = peak.max(s.abs());
    }
    (((sum / samples.len() as f64).sqrt()) as f32, peak)
}

/// (RMS, peak) of interleaved `i16` samples, normalised to 0..1.
pub fn rms_peak_i16(samples: &[i16]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum = 0.0f64;
    let mut peak = 0i32;
    for &s in samples {
        let v = s as f64;
        sum += v * v;
        peak = peak.max((s as i32).abs());
    }
    (
        ((sum / samples.len() as f64).sqrt() / 32768.0) as f32,
        peak as f32 / 32768.0,
    )
}

/// `f32` [-1, 1] to `i16` with clamping.
#[inline]
pub fn f32_to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// `i16` to `f32` [-1, 1).
#[inline]
pub fn i16_to_f32(s: i16) -> f32 {
    s as f32 / 32768.0
}

/// Goertzel power of `freq_hz` in one channel of an interleaved buffer,
/// normalised so a full-scale sine gives about 0.25 and silence 0. Used by
/// tests to check that a tone of the right frequency arrived on the right
/// channel.
pub fn goertzel_power(
    interleaved: &[f32],
    channels: usize,
    channel: usize,
    sample_rate: u32,
    freq_hz: f32,
) -> f32 {
    let n = interleaved.len() / channels.max(1);
    if n == 0 {
        return 0.0;
    }
    let w = 2.0 * std::f64::consts::PI * freq_hz as f64 / sample_rate as f64;
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for i in 0..n {
        let x = interleaved[i * channels + channel] as f64;
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    (power / (n as f64 * n as f64)) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, n: usize) -> Vec<f32> {
        (0..n)
            .flat_map(|i| {
                let v = (2.0 * std::f32::consts::PI * freq * i as f32 / SAMPLE_RATE as f32).sin();
                [v, 0.0]
            })
            .collect()
    }

    #[test]
    fn goertzel_finds_the_tone() {
        let s = sine(440.0, 4800);
        let hit = goertzel_power(&s, 2, 0, SAMPLE_RATE, 440.0);
        let miss = goertzel_power(&s, 2, 0, SAMPLE_RATE, 1000.0);
        let other = goertzel_power(&s, 2, 1, SAMPLE_RATE, 440.0);
        assert!(hit > 0.2, "{hit}");
        assert!(miss < 0.01, "{miss}");
        assert!(other < 1e-9, "{other}");
    }

    #[test]
    fn meter_records() {
        let m = AudioMeter::new();
        m.record_f32(&[0.5, -0.5, 0.5, -0.5]);
        assert!((m.rms() - 0.5).abs() < 1e-6);
        assert!((m.peak() - 0.5).abs() < 1e-6);
        assert_eq!(m.frames(), 1);
        m.record_i16(&[0; 4]);
        assert_eq!(m.rms_dbfs(), -120.0);
    }
}
