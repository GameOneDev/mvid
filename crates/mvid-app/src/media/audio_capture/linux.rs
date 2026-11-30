//! Linux screen-share audio: libpulse.so.0 loaded at run time (PulseAudio, or
//! PipeWire through pipewire-pulse), docs/design/audio-streaming.md §3.3.
//!
//! * A threaded mainloop + context subscribed to sink-input events. For every
//!   sink input that passes the filter, one record stream on the monitor
//!   source of that input's sink with `pa_stream_set_monitor_stream` (only
//!   that input's audio), float32 48 kHz stereo, 10 ms fragments,
//!   `DONT_MOVE | ADJUST_LATENCY`. The user's routing is never changed.
//! * Each stream fills its own ring; a mixer thread sums the rings every
//!   10 ms into the [`CaptureSink`] (dropping backlog, zero-filling
//!   underruns).
//! * `WholeSystemExcept`: drop inputs whose `application.process.id` /
//!   `pipewire.sec.pid` is an excluded PID or descends from one
//!   (`/proc/<pid>/stat` walk), and inputs whose binary/name/app id names
//!   Mumble or mvid (Flatpak PIDs live in another namespace).
//! * `AppTrees` cannot occur (Linux shares whole screens): `Unsupported`.
//! * All callbacks run on the pulse mainloop thread with its lock held, inside
//!   `catch_unwind`; our own calls into pulse take that lock.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use libloading::Library;

use super::util::{
    clamp_unit, descends_from, is_mumble_or_mvid_name, mix_add, parse_proc_stat_ppid,
    parse_proc_stat_start,
};
use super::{AudioCaptureTarget, CaptureBackend, CaptureError, CaptureSink};
use crate::media::audio::{FRAME_SAMPLES, SAMPLE_RATE};

const NO_PULSE: &str = "Sharing computer audio needs PulseAudio or PipeWire (pipewire-pulse).";

// ---------------------------------------------------------------------------
// libpulse FFI (subset), loaded with libloading
// ---------------------------------------------------------------------------

#[repr(C)]
struct Opaque {
    _p: [u8; 0],
}
type Mainloop = Opaque;
type Api = Opaque;
type Context = Opaque;
type Operation = Opaque;
type Stream = Opaque;
type Proplist = Opaque;

const CHANNELS_MAX: usize = 32;
const SAMPLE_FLOAT32LE: c_int = 5;

#[repr(C)]
#[derive(Clone, Copy)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct ChannelMap {
    channels: u8,
    map: [c_int; CHANNELS_MAX],
}

#[repr(C)]
struct CVolume {
    channels: u8,
    values: [u32; CHANNELS_MAX],
}

/// `pa_sink_input_info` up to `proplist` (we never construct it, only read
/// through the pointer pulse hands us).
#[repr(C)]
struct SinkInputInfo {
    index: u32,
    name: *const c_char,
    owner_module: u32,
    client: u32,
    sink: u32,
    sample_spec: SampleSpec,
    channel_map: ChannelMap,
    volume: CVolume,
    buffer_usec: u64,
    sink_usec: u64,
    resample_method: *const c_char,
    driver: *const c_char,
    mute: c_int,
    proplist: *const Proplist,
}

/// `pa_sink_info` up to `monitor_source_name`.
#[repr(C)]
struct SinkInfo {
    name: *const c_char,
    index: u32,
    description: *const c_char,
    sample_spec: SampleSpec,
    channel_map: ChannelMap,
    owner_module: u32,
    volume: CVolume,
    mute: c_int,
    monitor_source: u32,
    monitor_source_name: *const c_char,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

const CONTEXT_READY: c_int = 4;
const CONTEXT_FAILED: c_int = 5;
const CONTEXT_TERMINATED: c_int = 6;

const SUBSCRIPTION_MASK_SINK_INPUT: u32 = 0x0004;
const EVENT_FACILITY_MASK: u32 = 0x000F;
const EVENT_SINK_INPUT: u32 = 0x0002;
const EVENT_TYPE_MASK: u32 = 0x0030;
const EVENT_REMOVE: u32 = 0x0020;

const STREAM_DONT_MOVE: c_int = 0x0200;
const STREAM_ADJUST_LATENCY: c_int = 0x2000;

type ContextNotifyCb = unsafe extern "C" fn(*mut Context, *mut c_void);
type SubscribeCb = unsafe extern "C" fn(*mut Context, u32, u32, *mut c_void);
type SinkInputInfoCb = unsafe extern "C" fn(*mut Context, *const SinkInputInfo, c_int, *mut c_void);
type SinkInfoCb = unsafe extern "C" fn(*mut Context, *const SinkInfo, c_int, *mut c_void);
type StreamRequestCb = unsafe extern "C" fn(*mut Stream, usize, *mut c_void);
type PeekFn = unsafe extern "C" fn(*mut Stream, *mut *const c_void, *mut usize) -> c_int;
type DropFn = unsafe extern "C" fn(*mut Stream) -> c_int;

/// The libpulse entry points we use. The library stays loaded as long as
/// this lives.
struct Pulse {
    _lib: Library,
    ml_new: unsafe extern "C" fn() -> *mut Mainloop,
    ml_free: unsafe extern "C" fn(*mut Mainloop),
    ml_start: unsafe extern "C" fn(*mut Mainloop) -> c_int,
    ml_stop: unsafe extern "C" fn(*mut Mainloop),
    ml_lock: unsafe extern "C" fn(*mut Mainloop),
    ml_unlock: unsafe extern "C" fn(*mut Mainloop),
    ml_wait: unsafe extern "C" fn(*mut Mainloop),
    ml_signal: unsafe extern "C" fn(*mut Mainloop, c_int),
    ml_get_api: unsafe extern "C" fn(*mut Mainloop) -> *mut Api,
    ctx_new: unsafe extern "C" fn(*mut Api, *const c_char) -> *mut Context,
    ctx_set_state_cb: unsafe extern "C" fn(*mut Context, Option<ContextNotifyCb>, *mut c_void),
    ctx_connect: unsafe extern "C" fn(*mut Context, *const c_char, c_int, *const c_void) -> c_int,
    ctx_get_state: unsafe extern "C" fn(*mut Context) -> c_int,
    ctx_disconnect: unsafe extern "C" fn(*mut Context),
    ctx_unref: unsafe extern "C" fn(*mut Context),
    ctx_set_subscribe_cb: unsafe extern "C" fn(*mut Context, Option<SubscribeCb>, *mut c_void),
    ctx_subscribe:
        unsafe extern "C" fn(*mut Context, u32, *const c_void, *mut c_void) -> *mut Operation,
    ctx_sink_input_list:
        unsafe extern "C" fn(*mut Context, SinkInputInfoCb, *mut c_void) -> *mut Operation,
    ctx_sink_input:
        unsafe extern "C" fn(*mut Context, u32, SinkInputInfoCb, *mut c_void) -> *mut Operation,
    ctx_sink_by_index:
        unsafe extern "C" fn(*mut Context, u32, SinkInfoCb, *mut c_void) -> *mut Operation,
    op_unref: unsafe extern "C" fn(*mut Operation),
    proplist_gets: unsafe extern "C" fn(*const Proplist, *const c_char) -> *const c_char,
    stream_new: unsafe extern "C" fn(
        *mut Context,
        *const c_char,
        *const SampleSpec,
        *const c_void,
    ) -> *mut Stream,
    stream_set_monitor: unsafe extern "C" fn(*mut Stream, u32) -> c_int,
    stream_set_read_cb: unsafe extern "C" fn(*mut Stream, Option<StreamRequestCb>, *mut c_void),
    stream_connect_record:
        unsafe extern "C" fn(*mut Stream, *const c_char, *const BufferAttr, c_int) -> c_int,
    stream_peek: PeekFn,
    stream_drop: DropFn,
    stream_disconnect: unsafe extern "C" fn(*mut Stream) -> c_int,
    stream_unref: unsafe extern "C" fn(*mut Stream),
}

impl Pulse {
    fn load() -> Result<Self, String> {
        // SAFETY: loading the system libpulse runs only its (benign)
        // initialisers; every symbol is cast to its documented C signature.
        unsafe {
            let lib = Library::new("libpulse.so.0").map_err(|e| e.to_string())?;
            macro_rules! sym {
                ($name:literal) => {
                    *lib.get(concat!($name, "\0").as_bytes())
                        .map_err(|e| format!("{}: {e}", $name))?
                };
            }
            Ok(Self {
                ml_new: sym!("pa_threaded_mainloop_new"),
                ml_free: sym!("pa_threaded_mainloop_free"),
                ml_start: sym!("pa_threaded_mainloop_start"),
                ml_stop: sym!("pa_threaded_mainloop_stop"),
                ml_lock: sym!("pa_threaded_mainloop_lock"),
                ml_unlock: sym!("pa_threaded_mainloop_unlock"),
                ml_wait: sym!("pa_threaded_mainloop_wait"),
                ml_signal: sym!("pa_threaded_mainloop_signal"),
                ml_get_api: sym!("pa_threaded_mainloop_get_api"),
                ctx_new: sym!("pa_context_new"),
                ctx_set_state_cb: sym!("pa_context_set_state_callback"),
                ctx_connect: sym!("pa_context_connect"),
                ctx_get_state: sym!("pa_context_get_state"),
                ctx_disconnect: sym!("pa_context_disconnect"),
                ctx_unref: sym!("pa_context_unref"),
                ctx_set_subscribe_cb: sym!("pa_context_set_subscribe_callback"),
                ctx_subscribe: sym!("pa_context_subscribe"),
                ctx_sink_input_list: sym!("pa_context_get_sink_input_info_list"),
                ctx_sink_input: sym!("pa_context_get_sink_input_info"),
                ctx_sink_by_index: sym!("pa_context_get_sink_info_by_index"),
                op_unref: sym!("pa_operation_unref"),
                proplist_gets: sym!("pa_proplist_gets"),
                stream_new: sym!("pa_stream_new"),
                stream_set_monitor: sym!("pa_stream_set_monitor_stream"),
                stream_set_read_cb: sym!("pa_stream_set_read_callback"),
                stream_connect_record: sym!("pa_stream_connect_record"),
                stream_peek: sym!("pa_stream_peek"),
                stream_drop: sym!("pa_stream_drop"),
                stream_disconnect: sym!("pa_stream_disconnect"),
                stream_unref: sym!("pa_stream_unref"),
                _lib: lib,
            })
        }
    }

    /// Drops an operation reference (we never wait on operations).
    unsafe fn forget(&self, op: *mut Operation) {
        if !op.is_null() {
            // SAFETY: a live operation returned by pulse.
            unsafe { (self.op_unref)(op) }
        }
    }
}

// ---------------------------------------------------------------------------
// Filter
// ---------------------------------------------------------------------------

fn proc_stat(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
}

fn descends(pid: u32, roots: &[u32]) -> bool {
    descends_from(
        pid,
        roots,
        |p| proc_stat(p).as_deref().and_then(parse_proc_stat_ppid),
        |p| proc_stat(p).as_deref().and_then(parse_proc_stat_start),
    )
}

/// Whether a sink input must stay out of the capture (Mumble, mvid).
///
/// # Safety
/// `props` must be a live proplist (or null).
unsafe fn excluded(pa: &Pulse, props: *const Proplist, exclude: &[u32]) -> bool {
    if props.is_null() {
        return false;
    }
    let get = |k: &CStr| -> Option<String> {
        // SAFETY: proplist lookup; the returned string lives as long as the
        // proplist and is copied at once.
        let v = unsafe { (pa.proplist_gets)(props, k.as_ptr()) };
        (!v.is_null()).then(|| unsafe { CStr::from_ptr(v) }.to_string_lossy().into_owned())
    };
    for key in [c"application.process.id", c"pipewire.sec.pid"] {
        if let Some(pid) = get(key).and_then(|v| v.trim().parse::<u32>().ok())
            && descends(pid, exclude)
        {
            return true;
        }
    }
    [
        c"application.process.binary",
        c"application.name",
        c"application.id",
        c"pipewire.access.portal.app_id",
    ]
    .into_iter()
    .filter_map(get)
    .any(|v| is_mumble_or_mvid_name(&v))
}

// ---------------------------------------------------------------------------
// State shared with the mainloop callbacks (only touched with the lock held)
// ---------------------------------------------------------------------------

/// Per-stream context for the read callback.
struct ReadCtx {
    peek: PeekFn,
    drop: DropFn,
    producer: rtrb::Producer<f32>,
}

struct Entry {
    stream: *mut Stream,
    sink: u32,
    read: *mut ReadCtx,
}

type Rings = Arc<Mutex<Vec<(u32, rtrb::Consumer<f32>)>>>;

struct State {
    pa: Arc<Pulse>,
    ml: *mut Mainloop,
    ctx: *mut Context,
    exclude: Vec<u32>,
    /// Sink inputs we want, by index -> sink (set when the info arrives).
    wanted: HashMap<u32, u32>,
    streams: HashMap<u32, Entry>,
    rings: Rings,
    closing: bool,
}

/// Per-stream ring: 0.5 s of 48 kHz stereo.
const STREAM_RING: usize = SAMPLE_RATE as usize;
/// 10 ms of float stereo, in bytes.
const FRAGMENT_BYTES: u32 = (FRAME_SAMPLES * 4) as u32;

impl State {
    /// # Safety
    /// Lock held (or on the mainloop thread).
    unsafe fn remove(&mut self, input: u32) {
        let Some(e) = self.streams.remove(&input) else {
            return;
        };
        // SAFETY: the stream and its read context are ours; the read
        // callback is cleared before the context is freed.
        unsafe {
            (self.pa.stream_set_read_cb)(e.stream, None, std::ptr::null_mut());
            (self.pa.stream_disconnect)(e.stream);
            (self.pa.stream_unref)(e.stream);
            drop(Box::from_raw(e.read));
        }
        if let Ok(mut r) = self.rings.lock() {
            r.retain(|(i, _)| *i != input);
        }
        tracing::debug!(input, "screen audio: stopped monitoring sink input");
    }

    /// # Safety
    /// Lock held (or on the mainloop thread).
    unsafe fn add(&mut self, input: u32, sink: u32, monitor_source: u32) {
        if self.streams.contains_key(&input) {
            return;
        }
        let ss = SampleSpec {
            format: SAMPLE_FLOAT32LE,
            rate: SAMPLE_RATE,
            channels: 2,
        };
        let (producer, consumer) = rtrb::RingBuffer::new(STREAM_RING);
        // SAFETY: documented libpulse calls on our context; on failure
        // everything created here is released again.
        unsafe {
            let s = (self.pa.stream_new)(
                self.ctx,
                c"mvid screen audio".as_ptr(),
                &ss,
                std::ptr::null(),
            );
            if s.is_null() {
                return;
            }
            if (self.pa.stream_set_monitor)(s, input) < 0 {
                (self.pa.stream_unref)(s);
                return;
            }
            let read = Box::into_raw(Box::new(ReadCtx {
                peek: self.pa.stream_peek,
                drop: self.pa.stream_drop,
                producer,
            }));
            (self.pa.stream_set_read_cb)(s, Some(on_read), read.cast());
            let attr = BufferAttr {
                maxlength: u32::MAX,
                tlength: u32::MAX,
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: FRAGMENT_BYTES,
            };
            let dev = CString::new(monitor_source.to_string()).unwrap_or_default();
            if (self.pa.stream_connect_record)(
                s,
                dev.as_ptr(),
                &attr,
                STREAM_DONT_MOVE | STREAM_ADJUST_LATENCY,
            ) < 0
            {
                (self.pa.stream_set_read_cb)(s, None, std::ptr::null_mut());
                (self.pa.stream_unref)(s);
                drop(Box::from_raw(read));
                tracing::debug!(input, "screen audio: monitor stream failed");
                return;
            }
            if let Ok(mut r) = self.rings.lock() {
                r.push((input, consumer));
            }
            self.streams.insert(
                input,
                Entry {
                    stream: s,
                    sink,
                    read,
                },
            );
        }
        tracing::debug!(
            input,
            sink,
            monitor_source,
            "screen audio: monitoring sink input"
        );
    }
}

fn guard(f: impl FnOnce()) {
    if std::panic::catch_unwind(AssertUnwindSafe(f)).is_err() {
        tracing::error!("panic in a PulseAudio callback");
    }
}

unsafe extern "C" fn on_state(_c: *mut Context, ud: *mut c_void) {
    guard(|| {
        // SAFETY: `ud` is our State, alive while the context exists.
        let st = unsafe { &*(ud as *const State) };
        unsafe { (st.pa.ml_signal)(st.ml, 0) };
    });
}

unsafe extern "C" fn on_read(s: *mut Stream, _n: usize, ud: *mut c_void) {
    guard(|| {
        // SAFETY: `ud` is this stream's ReadCtx (cleared before it is freed);
        // peek/drop pairs as documented.
        let rc = unsafe { &mut *(ud as *mut ReadCtx) };
        loop {
            let mut data: *const c_void = std::ptr::null();
            let mut nbytes = 0usize;
            if unsafe { (rc.peek)(s, &mut data, &mut nbytes) } < 0 || nbytes == 0 {
                return;
            }
            if !data.is_null() {
                let n = nbytes / 4;
                if (data as usize).is_multiple_of(std::mem::align_of::<f32>()) {
                    let f = unsafe { std::slice::from_raw_parts(data as *const f32, n) };
                    let _ = rc.producer.push_partial_slice(f);
                } else {
                    let b = unsafe { std::slice::from_raw_parts(data as *const u8, n * 4) };
                    for c in b.chunks_exact(4) {
                        let _ = rc
                            .producer
                            .push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
                    }
                }
            }
            // A hole (data == NULL, nbytes > 0) is dropped as well.
            unsafe { (rc.drop)(s) };
        }
    });
}

unsafe extern "C" fn on_sink_info(
    _c: *mut Context,
    info: *const SinkInfo,
    eol: c_int,
    ud: *mut c_void,
) {
    guard(|| {
        // SAFETY: `ud` is a Box<Pending> we created; freed at end of list.
        let pending = ud as *mut Pending;
        if eol != 0 || info.is_null() {
            unsafe { drop(Box::from_raw(pending)) };
            return;
        }
        let p = unsafe { &*pending };
        let st = unsafe { &mut *p.state };
        let info = unsafe { &*info };
        if st.closing || st.wanted.get(&p.input) != Some(&info.index) {
            return;
        }
        unsafe { st.add(p.input, info.index, info.monitor_source) };
    });
}

/// Sink-info lookup in flight for one sink input.
struct Pending {
    state: *mut State,
    input: u32,
}

unsafe extern "C" fn on_sink_input(
    c: *mut Context,
    info: *const SinkInputInfo,
    eol: c_int,
    ud: *mut c_void,
) {
    guard(|| {
        if eol != 0 || info.is_null() {
            return;
        }
        // SAFETY: `ud` is our State; `info` is valid for this call.
        let st = unsafe { &mut *(ud as *mut State) };
        let info = unsafe { &*info };
        if st.closing {
            return;
        }
        let input = info.index;
        if unsafe { excluded(&st.pa, info.proplist, &st.exclude) } {
            st.wanted.remove(&input);
            unsafe { st.remove(input) };
            return;
        }
        if let Some(e) = st.streams.get(&input) {
            if e.sink == info.sink {
                return;
            }
            // Moved to another sink: the DONT_MOVE monitor died; re-open.
            unsafe { st.remove(input) };
        }
        st.wanted.insert(input, info.sink);
        let pending = Box::into_raw(Box::new(Pending {
            state: st as *mut State,
            input,
        }));
        let op = unsafe { (st.pa.ctx_sink_by_index)(c, info.sink, on_sink_info, pending.cast()) };
        if op.is_null() {
            unsafe { drop(Box::from_raw(pending)) };
        } else {
            unsafe { st.pa.forget(op) };
        }
    });
}

unsafe extern "C" fn on_event(c: *mut Context, event: u32, idx: u32, ud: *mut c_void) {
    guard(|| {
        if event & EVENT_FACILITY_MASK != EVENT_SINK_INPUT {
            return;
        }
        // SAFETY: `ud` is our State.
        let st = unsafe { &mut *(ud as *mut State) };
        if st.closing {
            return;
        }
        if event & EVENT_TYPE_MASK == EVENT_REMOVE {
            st.wanted.remove(&idx);
            unsafe { st.remove(idx) };
        } else {
            let op = unsafe { (st.pa.ctx_sink_input)(c, idx, on_sink_input, ud) };
            unsafe { st.pa.forget(op) };
        }
    });
}

// ---------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------

struct PulseBackend {
    pa: Arc<Pulse>,
    state: *mut State,
    stop: Arc<AtomicBool>,
    mixer: Option<JoinHandle<()>>,
}

// SAFETY: the raw State/mainloop pointers are only used with the pulse lock
// held (or after the mainloop stopped, in Drop).
unsafe impl Send for PulseBackend {}

impl CaptureBackend for PulseBackend {
    fn name(&self) -> &'static str {
        "pulse-monitor-streams"
    }
}

impl Drop for PulseBackend {
    fn drop(&mut self) {
        // SAFETY: teardown with the lock held, then stop the loop outside
        // the lock, then free what is left.
        unsafe { teardown(&self.pa, self.state) };
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.mixer.take() {
            let _ = t.join();
        }
    }
}

/// # Safety
/// `state` came from `Box::into_raw` in [`start`] and is not used afterwards.
unsafe fn teardown(pa: &Pulse, state: *mut State) {
    // SAFETY: see the function contract; documented libpulse shutdown order.
    unsafe {
        let ml = (*state).ml;
        (pa.ml_lock)(ml);
        {
            let st = &mut *state;
            st.closing = true;
            let inputs: Vec<u32> = st.streams.keys().copied().collect();
            for i in inputs {
                st.remove(i);
            }
            if !st.ctx.is_null() {
                (pa.ctx_set_subscribe_cb)(st.ctx, None, std::ptr::null_mut());
                (pa.ctx_set_state_cb)(st.ctx, None, std::ptr::null_mut());
                (pa.ctx_disconnect)(st.ctx);
                (pa.ctx_unref)(st.ctx);
                st.ctx = std::ptr::null_mut();
            }
        }
        (pa.ml_unlock)(ml);
        (pa.ml_stop)(ml);
        (pa.ml_free)(ml);
        // Sink-info lookups still in flight were cancelled with the context
        // (their callbacks never run, so their few-byte `Pending` boxes are
        // leaked rather than touching the freed state).
        drop(Box::from_raw(state));
    }
}

/// Mixer: every 10 ms, sum one frame from every stream ring into the sink.
fn mixer_thread(rings: Rings, mut sink: CaptureSink, stop: Arc<AtomicBool>) {
    // Pulse delivers fragments with jitter on its own clock: a ring is mixed
    // only once it holds PRIME, and then only in whole 10 ms frames, so a
    // short ring skips a tick (and re-primes) instead of leaving a gap in
    // the middle of a frame.
    const PRIME: usize = FRAME_SAMPLES * 3; // 30 ms
    const BACKLOG_MAX: usize = FRAME_SAMPLES * 15; // 150 ms
    const BACKLOG_KEEP: usize = FRAME_SAMPLES * 4; // 40 ms
    let mut acc = vec![0.0f32; FRAME_SAMPLES];
    let mut tmp = vec![0.0f32; FRAME_SAMPLES];
    let mut primed: Vec<u32> = Vec::new();
    let start = Instant::now();
    let mut ticks = 0u64;
    while !stop.load(Ordering::SeqCst) {
        acc.fill(0.0);
        if let Ok(mut rings) = rings.lock() {
            primed.retain(|k| rings.iter().any(|(r, _)| r == k));
            for (key, ring) in rings.iter_mut() {
                let avail = ring.slots();
                if avail > BACKLOG_MAX {
                    let drop_n = (avail - BACKLOG_KEEP) & !1;
                    if let Ok(c) = ring.read_chunk(drop_n) {
                        c.commit_all();
                    }
                }
                let is_primed = primed.contains(key);
                if !is_primed {
                    if ring.slots() < PRIME {
                        continue;
                    }
                    primed.push(*key);
                }
                if ring.slots() < FRAME_SAMPLES {
                    // Ran dry: wait until it holds PRIME again.
                    primed.retain(|k| k != key);
                    continue;
                }
                if ring.pop_entire_slice(&mut tmp).is_ok() {
                    mix_add(&mut acc, &tmp);
                }
            }
        }
        clamp_unit(&mut acc);
        sink.push(&acc);
        ticks += 1;
        let next = start + Duration::from_millis(ticks * 10);
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
}

pub(super) fn start(
    target: &AudioCaptureTarget,
    sink: CaptureSink,
) -> Result<Box<dyn CaptureBackend>, CaptureError> {
    let mut exclude = match target {
        AudioCaptureTarget::WholeSystemExcept { pids } => pids.clone(),
        AudioCaptureTarget::AppTrees { .. } => {
            return Err(CaptureError::Unsupported(
                "Sharing one application's audio is not supported on Linux.".into(),
            ));
        }
        AudioCaptureTarget::TestTone => {
            return Err(CaptureError::Other(
                "test tone is not a pulse target".into(),
            ));
        }
    };
    let self_pid = std::process::id();
    if !exclude.contains(&self_pid) {
        exclude.push(self_pid);
    }
    let pa = Arc::new(Pulse::load().map_err(|e| {
        tracing::warn!(error = %e, "libpulse not available");
        CaptureError::Unsupported(NO_PULSE.into())
    })?);
    sink.control().set_sample_rate(SAMPLE_RATE);
    let rings: Rings = Arc::new(Mutex::new(Vec::new()));

    // SAFETY: documented threaded-mainloop setup; our calls hold the lock;
    // on every error path the partially built state is torn down.
    unsafe {
        let ml = (pa.ml_new)();
        if ml.is_null() {
            return Err(CaptureError::Other(
                "pa_threaded_mainloop_new failed".into(),
            ));
        }
        let state = Box::into_raw(Box::new(State {
            pa: pa.clone(),
            ml,
            ctx: std::ptr::null_mut(),
            exclude,
            wanted: HashMap::new(),
            streams: HashMap::new(),
            rings: rings.clone(),
            closing: false,
        }));
        let pa_ref: &Pulse = &pa;
        let fail = move |msg: String| -> CaptureError {
            teardown(pa_ref, state);
            tracing::warn!(%msg, "screen audio: pulse capture failed");
            CaptureError::Unsupported(NO_PULSE.into())
        };
        let ctx = (pa.ctx_new)((pa.ml_get_api)(ml), c"mvid".as_ptr());
        if ctx.is_null() {
            return Err(fail("pa_context_new failed".into()));
        }
        (*state).ctx = ctx;
        (pa.ctx_set_state_cb)(ctx, Some(on_state), state.cast());
        if (pa.ctx_connect)(ctx, std::ptr::null(), 0, std::ptr::null()) < 0 {
            return Err(fail("pa_context_connect failed".into()));
        }
        (pa.ml_lock)(ml);
        if (pa.ml_start)(ml) < 0 {
            (pa.ml_unlock)(ml);
            return Err(fail("pa_threaded_mainloop_start failed".into()));
        }
        loop {
            match (pa.ctx_get_state)(ctx) {
                CONTEXT_READY => break,
                CONTEXT_FAILED | CONTEXT_TERMINATED => {
                    (pa.ml_unlock)(ml);
                    return Err(fail("could not connect to the sound server".into()));
                }
                _ => (pa.ml_wait)(ml),
            }
        }
        (pa.ctx_set_subscribe_cb)(ctx, Some(on_event), state.cast());
        pa.forget((pa.ctx_subscribe)(
            ctx,
            SUBSCRIPTION_MASK_SINK_INPUT,
            std::ptr::null(),
            std::ptr::null_mut(),
        ));
        pa.forget((pa.ctx_sink_input_list)(ctx, on_sink_input, state.cast()));
        (pa.ml_unlock)(ml);

        let stop = Arc::new(AtomicBool::new(false));
        let mixer = {
            let stop = stop.clone();
            let rings = rings.clone();
            std::thread::Builder::new()
                .name("mvid-pulse-mix".into())
                .spawn(move || mixer_thread(rings, sink, stop))
        };
        let mixer = match mixer {
            Ok(m) => m,
            Err(e) => return Err(fail(format!("mixer thread: {e}"))),
        };
        Ok(Box::new(PulseBackend {
            pa,
            state,
            stop,
            mixer: Some(mixer),
        }))
    }
}
