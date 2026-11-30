//! Synthetic screen-share audio for tests and demos (`--test-tone`): a sine
//! of 440 Hz on the left channel and 660 Hz on the right, amplitude 0.25,
//! paced by the wall clock in 10 ms chunks. Different frequencies per channel
//! let tests check that stereo survives the trip.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{CaptureBackend, CaptureError, CaptureSink};
use crate::media::audio::{FRAME_SAMPLES, FRAME_SAMPLES_PER_CHANNEL, SAMPLE_RATE};

pub const LEFT_HZ: f32 = 440.0;
pub const RIGHT_HZ: f32 = 660.0;
pub const AMPLITUDE: f32 = 0.25;

struct ToneBackend {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureBackend for ToneBackend {
    fn name(&self) -> &'static str {
        "test-tone"
    }
}

impl Drop for ToneBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Fills `out` (interleaved stereo) with the tone starting at sample `n`.
pub fn render(n: u64, out: &mut [f32]) {
    let sr = SAMPLE_RATE as f64;
    for (i, frame) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let t = (n + i as u64) as f64 / sr;
        frame[0] = AMPLITUDE * (2.0 * std::f64::consts::PI * LEFT_HZ as f64 * t).sin() as f32;
        frame[1] = AMPLITUDE * (2.0 * std::f64::consts::PI * RIGHT_HZ as f64 * t).sin() as f32;
    }
}

pub(super) fn start(mut sink: CaptureSink) -> Result<Box<dyn CaptureBackend>, CaptureError> {
    sink.control().set_sample_rate(SAMPLE_RATE);
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let thread = std::thread::Builder::new()
        .name("mvid-test-tone".into())
        .spawn(move || {
            let mut buf = vec![0.0f32; FRAME_SAMPLES];
            let mut n = 0u64;
            let start = Instant::now();
            let mut chunks = 0u64;
            while !stop2.load(Ordering::SeqCst) {
                render(n, &mut buf);
                sink.push(&buf);
                n += FRAME_SAMPLES_PER_CHANNEL as u64;
                chunks += 1;
                let next = start + Duration::from_millis(chunks * 10);
                if let Some(d) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
            }
        })
        .map_err(|e| CaptureError::Other(format!("test tone thread: {e}")))?;
    Ok(Box::new(ToneBackend {
        stop,
        thread: Some(thread),
    }))
}
