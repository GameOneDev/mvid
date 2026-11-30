//! Audio output on Linux: `libpulse-simple.so.0` (PulseAudio, or PipeWire
//! through pipewire-pulse) loaded at run time with libloading, one playback
//! stream (float32 48 kHz stereo, 40 ms target latency) written by a
//! blocking writer thread that takes 10 ms at a time from the mixer ring
//! (zero-filled on underrun). The server moves the stream when the default
//! output changes. Without the library: an error (logged once, no sound).

use std::ffi::{c_char, c_int, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use super::{OutputDevice, OutputError};
use crate::media::audio::{CHANNELS, FRAME_SAMPLES, SAMPLE_RATE};

const PA_STREAM_PLAYBACK: c_int = 1;
const PA_SAMPLE_FLOAT32LE: c_int = 5;

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaSimpleNew = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const PaSampleSpec,
    map: *const c_void,
    attr: *const PaBufferAttr,
    error: *mut c_int,
) -> *mut c_void;
type PaSimpleWrite = unsafe extern "C" fn(
    s: *mut c_void,
    data: *const c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;
type PaSimpleFree = unsafe extern "C" fn(s: *mut c_void);

struct Simple {
    _lib: libloading::Library,
    handle: *mut c_void,
    write: PaSimpleWrite,
    free: PaSimpleFree,
}

// SAFETY: a pa_simple handle may be used from one thread at a time; it is
// moved into the writer thread and used only there.
unsafe impl Send for Simple {}

impl Drop for Simple {
    fn drop(&mut self) {
        // SAFETY: valid handle from pa_simple_new, freed once.
        unsafe { (self.free)(self.handle) };
    }
}

fn open_simple() -> Result<Simple, String> {
    // SAFETY: loading a well-known system library; its initialisers are
    // trusted like any linked library.
    let lib = unsafe { libloading::Library::new("libpulse-simple.so.0") }
        .map_err(|e| format!("libpulse-simple not available ({e})"))?;
    // SAFETY: symbol types match the libpulse-simple C API.
    let (new, write, free) = unsafe {
        let new: PaSimpleNew = *lib
            .get::<PaSimpleNew>(b"pa_simple_new\0")
            .map_err(|e| e.to_string())?;
        let write: PaSimpleWrite = *lib
            .get::<PaSimpleWrite>(b"pa_simple_write\0")
            .map_err(|e| e.to_string())?;
        let free: PaSimpleFree = *lib
            .get::<PaSimpleFree>(b"pa_simple_free\0")
            .map_err(|e| e.to_string())?;
        (new, write, free)
    };
    let spec = PaSampleSpec {
        format: PA_SAMPLE_FLOAT32LE,
        rate: SAMPLE_RATE,
        channels: CHANNELS as u8,
    };
    let bytes_per_ms = SAMPLE_RATE * CHANNELS * 4 / 1000;
    let attr = PaBufferAttr {
        maxlength: u32::MAX,
        tlength: 40 * bytes_per_ms,
        prebuf: u32::MAX,
        minreq: 10 * bytes_per_ms,
        fragsize: u32::MAX,
    };
    let mut err: c_int = 0;
    // SAFETY: valid NUL-terminated strings and structs for the call.
    let handle = unsafe {
        new(
            std::ptr::null(),
            c"mvid".as_ptr(),
            PA_STREAM_PLAYBACK,
            std::ptr::null(),
            c"Screen share audio".as_ptr(),
            &spec,
            std::ptr::null(),
            &attr,
            &mut err,
        )
    };
    if handle.is_null() {
        return Err(format!("pa_simple_new failed (error {err})"));
    }
    Ok(Simple {
        _lib: lib,
        handle,
        write,
        free,
    })
}

struct PulseOutput {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl OutputDevice for PulseOutput {
    fn name(&self) -> &'static str {
        "pulse-simple"
    }
}

impl Drop for PulseOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub(super) fn open_output(
    mut ring: rtrb::Consumer<f32>,
) -> Result<Box<dyn OutputDevice>, OutputError> {
    let simple = open_simple().map_err(OutputError)?;
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let thread = std::thread::Builder::new()
        .name("mvid-audio-out".into())
        .spawn(move || {
            let mut buf = vec![0.0f32; FRAME_SAMPLES];
            while !s.load(Ordering::Relaxed) {
                let take = ring.slots().min(FRAME_SAMPLES) & !1;
                let mut done = 0;
                if let Ok(chunk) = ring.read_chunk(take) {
                    let (a, b) = chunk.as_slices();
                    buf[..a.len()].copy_from_slice(a);
                    buf[a.len()..a.len() + b.len()].copy_from_slice(b);
                    done = a.len() + b.len();
                    chunk.commit_all();
                }
                buf[done..].fill(0.0);
                let mut err: c_int = 0;
                // SAFETY: valid handle; `buf` holds FRAME_SAMPLES f32. Blocks
                // until the server has room (this paces the thread).
                let r = unsafe {
                    (simple.write)(
                        simple.handle,
                        buf.as_ptr() as *const c_void,
                        buf.len() * 4,
                        &mut err,
                    )
                };
                if r < 0 {
                    tracing::warn!(error = err, "audio output write failed");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            drop(simple);
        })
        .map_err(|e| OutputError(format!("audio output thread: {e}")))?;
    Ok(Box::new(PulseOutput {
        stop,
        thread: Some(thread),
    }))
}
