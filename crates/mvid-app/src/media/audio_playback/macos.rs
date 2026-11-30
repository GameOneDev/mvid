//! Audio output on macOS: an AudioToolbox output AudioQueue on the system
//! default output (it follows default-device changes by itself), 48 kHz
//! float32 interleaved stereo, three 10 ms buffers refilled on the queue's
//! internal thread from the mixer ring (zero-filled on underrun).
//!
//! Bound by hand (`extern "C"`); no extra crates.

use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::ptr;

use super::{OutputDevice, OutputError};
use crate::media::audio::{CHANNELS, FRAME_SAMPLES_PER_CHANNEL, SAMPLE_RATE};

type OSStatus = i32;
type AudioQueueRef = *mut c_void;

#[repr(C)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioQueueBuffer {
    audio_data_bytes_capacity: u32,
    audio_data: *mut c_void,
    audio_data_byte_size: u32,
    user_data: *mut c_void,
    packet_description_capacity: u32,
    packet_descriptions: *mut c_void,
    packet_description_count: u32,
}

type AudioQueueOutputCallback =
    extern "C" fn(user: *mut c_void, queue: AudioQueueRef, buffer: *mut AudioQueueBuffer);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        format: *const AudioStreamBasicDescription,
        callback: AudioQueueOutputCallback,
        user: *mut c_void,
        run_loop: *const c_void,
        run_loop_mode: *const c_void,
        flags: u32,
        out_queue: *mut AudioQueueRef,
    ) -> OSStatus;
    fn AudioQueueAllocateBuffer(
        queue: AudioQueueRef,
        byte_size: u32,
        out_buffer: *mut *mut AudioQueueBuffer,
    ) -> OSStatus;
    fn AudioQueueEnqueueBuffer(
        queue: AudioQueueRef,
        buffer: *mut AudioQueueBuffer,
        num_packet_descs: u32,
        packet_descs: *const c_void,
    ) -> OSStatus;
    fn AudioQueueStart(queue: AudioQueueRef, start_time: *const c_void) -> OSStatus;
    fn AudioQueueStop(queue: AudioQueueRef, immediate: u8) -> OSStatus;
    fn AudioQueueDispose(queue: AudioQueueRef, immediate: u8) -> OSStatus;
}

/// `'lpcm'`
const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
/// 4 x 20 ms: AudioQueue refills from a non-real-time thread, so leave it
/// slack (latency does not matter for stream audio).
const BUFFERS: usize = 4;
const BYTES_PER_FRAME: u32 = 4 * CHANNELS;
const BUFFER_BYTES: u32 = 2 * FRAME_SAMPLES_PER_CHANNEL * BYTES_PER_FRAME;

/// State touched only by the queue's callback thread (and by `open_output`
/// before the queue starts).
struct Callback {
    ring: rtrb::Consumer<f32>,
}

/// Fills one queue buffer from the ring (rest zero) and re-enqueues it.
/// Real-time: no locks, no allocation.
fn fill(cb: &mut Callback, queue: AudioQueueRef, buffer: *mut AudioQueueBuffer) {
    // SAFETY: AudioQueue hands us a valid buffer it allocated with
    // `BUFFER_BYTES` capacity (f32-aligned).
    unsafe {
        let b = &mut *buffer;
        let n = (b.audio_data_bytes_capacity / 4) as usize;
        let out = std::slice::from_raw_parts_mut(b.audio_data as *mut f32, n);
        let take = cb.ring.slots().min(n) & !1;
        let mut done = 0;
        if let Ok(chunk) = cb.ring.read_chunk(take) {
            let (a, c) = chunk.as_slices();
            out[..a.len()].copy_from_slice(a);
            out[a.len()..a.len() + c.len()].copy_from_slice(c);
            done = a.len() + c.len();
            chunk.commit_all();
        }
        out[done..].fill(0.0);
        b.audio_data_byte_size = (n * 4) as u32;
        AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null());
    }
}

extern "C" fn output_callback(
    user: *mut c_void,
    queue: AudioQueueRef,
    buffer: *mut AudioQueueBuffer,
) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is the `Callback` box owned by `AudioQueueOutput`,
        // which outlives the queue (disposed synchronously first). Only this
        // (serial) callback thread uses it once the queue runs.
        let cb = unsafe { &mut *(user as *mut Callback) };
        fill(cb, queue, buffer);
    }));
}

struct AudioQueueOutput {
    queue: AudioQueueRef,
    cb: *mut Callback,
}

// SAFETY: the queue handle may be used from any thread; `cb` is only
// touched by the queue's callback thread until `drop`, which disposes the
// queue (synchronously stopping callbacks) before freeing it.
unsafe impl Send for AudioQueueOutput {}

impl OutputDevice for AudioQueueOutput {
    fn name(&self) -> &'static str {
        "audioqueue"
    }
}

impl Drop for AudioQueueOutput {
    fn drop(&mut self) {
        // SAFETY: valid queue; immediate stop/dispose waits for callbacks to
        // finish, after which `cb` is unused.
        unsafe {
            AudioQueueStop(self.queue, 1);
            AudioQueueDispose(self.queue, 1);
            drop(Box::from_raw(self.cb));
        }
    }
}

pub(super) fn open_output(ring: rtrb::Consumer<f32>) -> Result<Box<dyn OutputDevice>, OutputError> {
    let format = AudioStreamBasicDescription {
        sample_rate: f64::from(SAMPLE_RATE),
        format_id: K_AUDIO_FORMAT_LINEAR_PCM,
        format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
        bytes_per_packet: BYTES_PER_FRAME,
        frames_per_packet: 1,
        bytes_per_frame: BYTES_PER_FRAME,
        channels_per_frame: CHANNELS,
        bits_per_channel: 32,
        reserved: 0,
    };
    let cb = Box::into_raw(Box::new(Callback { ring }));
    let mut queue: AudioQueueRef = ptr::null_mut();
    // SAFETY: valid pointers; no run loop = callbacks on an internal thread.
    let st = unsafe {
        AudioQueueNewOutput(
            &format,
            output_callback,
            cb as *mut c_void,
            ptr::null(),
            ptr::null(),
            0,
            &mut queue,
        )
    };
    if st != 0 || queue.is_null() {
        // SAFETY: not shared with any queue.
        unsafe { drop(Box::from_raw(cb)) };
        return Err(OutputError(format!("AudioQueueNewOutput failed ({st})")));
    }
    let out = AudioQueueOutput { queue, cb };
    for _ in 0..BUFFERS {
        let mut buf: *mut AudioQueueBuffer = ptr::null_mut();
        // SAFETY: valid queue.
        let st = unsafe { AudioQueueAllocateBuffer(queue, BUFFER_BYTES, &mut buf) };
        if st != 0 || buf.is_null() {
            return Err(OutputError(format!(
                "AudioQueueAllocateBuffer failed ({st})"
            )));
        }
        // Prime with what the ring has (silence at first). The queue is not
        // running, so no callback uses `cb` concurrently.
        // SAFETY: see above.
        fill(unsafe { &mut *cb }, queue, buf);
    }
    // SAFETY: valid queue.
    let st = unsafe { AudioQueueStart(queue, ptr::null()) };
    if st != 0 {
        return Err(OutputError(format!("AudioQueueStart failed ({st})")));
    }
    Ok(Box::new(out))
}
