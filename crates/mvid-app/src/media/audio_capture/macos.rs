//! macOS screen-share audio: Core Audio process taps (macOS 14.2+) and the
//! ScreenCaptureKit picker observer (docs/design/audio-streaming.md §3.1).
//!
//! * Runtime gate: `AudioHardwareCreateProcessTap` is looked up with `dlsym`,
//!   so the binary still loads on older macOS (where it reports
//!   `Unsupported`).
//! * `WholeSystemExcept`: `CATapDescription initStereoGlobalTapButExcludeProcesses:`
//!   with the Core Audio process objects of the PIDs and all their
//!   descendants (by PID, never by bundle ID: Mumble's audio bundle ID is
//!   `mumble-client`).
//! * `AppTrees`: `initStereoMixdownOfProcesses:` with every process object
//!   whose PID descends from a target PID or whose bundle ID is the target
//!   app's bundle ID or starts with it plus "." (browser/Electron helpers).
//! * Private, unmuted tap; private aggregate device with tap auto-start; an
//!   IOProc block on a serial dispatch queue copies into the
//!   [`CaptureSink`] (no locks, no allocation, panics caught).
//! * A worker thread rebuilds the tap (taps cannot be edited while running)
//!   when the process list, the tap format or the default output device
//!   changes, debounced, and runs the permission heuristic: exact zeros for
//!   5 s while a relevant process is playing probably means macOS denied
//!   System Audio Recording (or its prompt is still open, or the app plays
//!   digital silence). That is never fatal: the user is told once, and the
//!   tap is rebuilt with back-off while it stays silent, so audio starts as
//!   soon as permission is granted.
//! * Teardown: `AudioDeviceStop`, `AudioDeviceDestroyIOProcID`,
//!   `AudioHardwareDestroyAggregateDevice`, `AudioHardwareDestroyProcessTap`,
//!   then a barrier on the IOProc queue.
//!
//! All Core Audio / dispatch / ScreenCaptureKit bindings are hand-written
//! (`extern "C"`, `#[repr(C)]`, objc2 `msg_send!`); no extra crates.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, AnyProtocol, Bool, ClassBuilder, NSObject, Sel};
use objc2::{ClassType, msg_send, sel};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};

use super::util::{any_nonzero, descends_from, stereo_chunks};
use super::{
    AudioCaptureTarget, CaptureBackend, CaptureControl, CaptureError, CaptureSink, SelectionWatch,
    ShareSelection,
};

// ---------------------------------------------------------------------------
// Core Audio FFI
// ---------------------------------------------------------------------------

type AudioObjectID = u32;
type OSStatus = i32;

const SYSTEM_OBJECT: AudioObjectID = 1;
const UNKNOWN_OBJECT: AudioObjectID = 0;

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const SCOPE_INPUT: u32 = fourcc(b"inpt");
const ELEMENT_MAIN: u32 = 0;

const HW_PROCESS_OBJECT_LIST: u32 = fourcc(b"prs#");
const HW_TRANSLATE_PID_TO_PROCESS: u32 = fourcc(b"id2p");
const HW_DEFAULT_OUTPUT_DEVICE: u32 = fourcc(b"dOut");
const PROCESS_PID: u32 = fourcc(b"ppid");
const PROCESS_BUNDLE_ID: u32 = fourcc(b"pbid");
const PROCESS_IS_RUNNING_OUTPUT: u32 = fourcc(b"piro");
const TAP_FORMAT: u32 = fourcc(b"tfmt");
const DEVICE_NOMINAL_SAMPLE_RATE: u32 = fourcc(b"nsrt");
const DEVICE_STREAM_FORMAT: u32 = fourcc(b"sfmt");

/// `kAudioFormatFlagIsFloat`.
const FORMAT_FLAG_FLOAT: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct PropAddr {
    selector: u32,
    scope: u32,
    element: u32,
}

const fn addr(selector: u32) -> PropAddr {
    PropAddr {
        selector,
        scope: SCOPE_GLOBAL,
        element: ELEMENT_MAIN,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Asbd {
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
struct AudioBuffer {
    channels: u32,
    size: u32,
    data: *mut c_void,
}

/// Variable-length in C (`mBuffers[mNumberBuffers]`).
#[repr(C)]
struct AudioBufferList {
    count: u32,
    buffers: [AudioBuffer; 1],
}

type IoBlock =
    block2::Block<dyn Fn(*const c_void, *const c_void, *const c_void, *mut c_void, *const c_void)>;

type ListenerProc =
    unsafe extern "C" fn(AudioObjectID, u32, *const PropAddr, *mut c_void) -> OSStatus;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        id: AudioObjectID,
        address: *const PropAddr,
        qualifier_size: u32,
        qualifier: *const c_void,
        out_size: *mut u32,
    ) -> OSStatus;
    fn AudioObjectGetPropertyData(
        id: AudioObjectID,
        address: *const PropAddr,
        qualifier_size: u32,
        qualifier: *const c_void,
        io_size: *mut u32,
        out: *mut c_void,
    ) -> OSStatus;
    fn AudioObjectAddPropertyListener(
        id: AudioObjectID,
        address: *const PropAddr,
        listener: ListenerProc,
        client: *mut c_void,
    ) -> OSStatus;
    fn AudioObjectRemovePropertyListener(
        id: AudioObjectID,
        address: *const PropAddr,
        listener: ListenerProc,
        client: *mut c_void,
    ) -> OSStatus;
    fn AudioHardwareCreateAggregateDevice(
        description: *const c_void,
        out: *mut AudioObjectID,
    ) -> OSStatus;
    fn AudioHardwareDestroyAggregateDevice(id: AudioObjectID) -> OSStatus;
    fn AudioDeviceCreateIOProcIDWithBlock(
        out: *mut *mut c_void,
        device: AudioObjectID,
        queue: *mut c_void,
        block: &IoBlock,
    ) -> OSStatus;
    fn AudioDeviceDestroyIOProcID(device: AudioObjectID, proc_id: *mut c_void) -> OSStatus;
    fn AudioDeviceStart(device: AudioObjectID, proc_id: *mut c_void) -> OSStatus;
    fn AudioDeviceStop(device: AudioObjectID, proc_id: *mut c_void) -> OSStatus;
}

// libdispatch (libSystem).
unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *mut c_void) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
    fn dispatch_sync_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

// SCContentSharingPicker & co. are looked up by name at run time; linking the
// framework makes sure the classes are registered (macOS 12.3+, the app's
// minimum).
#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {}

type CreateTapFn = unsafe extern "C" fn(*mut AnyObject, *mut AudioObjectID) -> OSStatus;
type DestroyTapFn = unsafe extern "C" fn(AudioObjectID) -> OSStatus;

/// The macOS 14.2 tap functions, resolved at run time.
#[derive(Clone, Copy)]
struct TapFns {
    create: CreateTapFn,
    destroy: DestroyTapFn,
}

const NEEDS_14_2: &str = "Sharing computer audio needs macOS 14.2 or later.";

fn tap_fns() -> Result<TapFns, CaptureError> {
    static FNS: OnceLock<Option<TapFns>> = OnceLock::new();
    FNS.get_or_init(|| {
        // SAFETY: dlsym with RTLD_DEFAULT and NUL-terminated names; the
        // signatures match AudioHardwareTapping.h.
        unsafe {
            let c = libc::dlsym(
                libc::RTLD_DEFAULT,
                c"AudioHardwareCreateProcessTap".as_ptr(),
            );
            let d = libc::dlsym(
                libc::RTLD_DEFAULT,
                c"AudioHardwareDestroyProcessTap".as_ptr(),
            );
            if c.is_null() || d.is_null() || AnyClass::get(c"CATapDescription").is_none() {
                return None;
            }
            Some(TapFns {
                create: std::mem::transmute::<*mut c_void, CreateTapFn>(c),
                destroy: std::mem::transmute::<*mut c_void, DestroyTapFn>(d),
            })
        }
    })
    .ok_or_else(|| CaptureError::Unsupported(NEEDS_14_2.into()))
}

fn get_prop<T: Copy + Default>(obj: AudioObjectID, selector: u32) -> Result<T, OSStatus> {
    get_prop_scoped(obj, addr(selector))
}

fn get_prop_scoped<T: Copy + Default>(obj: AudioObjectID, a: PropAddr) -> Result<T, OSStatus> {
    let mut v = T::default();
    let mut size = std::mem::size_of::<T>() as u32;
    // SAFETY: `v` is a plain-old-data out buffer of `size` bytes.
    let st = unsafe {
        AudioObjectGetPropertyData(
            obj,
            &a,
            0,
            std::ptr::null(),
            &mut size,
            (&mut v as *mut T).cast(),
        )
    };
    if st == 0 { Ok(v) } else { Err(st) }
}

/// `None` when the list cannot be read (it may change between the size and
/// the data call: retried a few times). Callers must not mistake that for an
/// empty list (an exclusion tap over nothing would capture Mumble).
fn get_object_list(obj: AudioObjectID, selector: u32) -> Option<Vec<AudioObjectID>> {
    let a = addr(selector);
    for _ in 0..3 {
        let mut size = 0u32;
        // SAFETY: size query, then a buffer of exactly that many bytes.
        unsafe {
            if AudioObjectGetPropertyDataSize(obj, &a, 0, std::ptr::null(), &mut size) != 0 {
                continue;
            }
            let mut v = vec![0u32; size as usize / 4];
            let mut size = (v.len() * 4) as u32;
            if AudioObjectGetPropertyData(
                obj,
                &a,
                0,
                std::ptr::null(),
                &mut size,
                v.as_mut_ptr().cast(),
            ) != 0
            {
                continue;
            }
            v.truncate(size as usize / 4);
            return Some(v);
        }
    }
    None
}

fn get_string_prop(obj: AudioObjectID, selector: u32) -> Option<String> {
    let a = addr(selector);
    let mut s: *mut c_void = std::ptr::null_mut();
    let mut size = std::mem::size_of::<*mut c_void>() as u32;
    // SAFETY: the property is a CFStringRef returned at +1, toll-free bridged
    // to NSString; `Retained::from_raw` takes over that reference.
    unsafe {
        if AudioObjectGetPropertyData(
            obj,
            &a,
            0,
            std::ptr::null(),
            &mut size,
            (&mut s as *mut *mut c_void).cast(),
        ) != 0
        {
            return None;
        }
        let s: Retained<NSString> = Retained::from_raw(s.cast())?;
        let s = s.to_string();
        (!s.is_empty()).then_some(s)
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn pid_to_process_object(pid: i32) -> AudioObjectID {
    let a = addr(HW_TRANSLATE_PID_TO_PROCESS);
    let mut o: AudioObjectID = UNKNOWN_OBJECT;
    let mut size = 4u32;
    // SAFETY: qualifier is a pid_t, output an AudioObjectID.
    unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &a,
            4,
            (&pid as *const i32).cast(),
            &mut size,
            (&mut o as *mut AudioObjectID).cast(),
        );
    }
    o
}

/// One Core Audio process object (a process that talks to coreaudiod).
#[derive(Clone, Debug)]
struct ProcObj {
    id: AudioObjectID,
    pid: u32,
    bundle: Option<String>,
}

/// The current Core Audio process objects; `None` if the list could not be
/// read (never build a tap from that).
fn try_process_objects() -> Option<Vec<ProcObj>> {
    Some(
        get_object_list(SYSTEM_OBJECT, HW_PROCESS_OBJECT_LIST)?
            .into_iter()
            .filter_map(|id| {
                let pid: i32 = get_prop(id, PROCESS_PID).ok()?;
                Some(ProcObj {
                    id,
                    pid: u32::try_from(pid).ok()?,
                    bundle: get_string_prop(id, PROCESS_BUNDLE_ID),
                })
            })
            .collect(),
    )
}

/// [`try_process_objects`] for lookups where an empty list is harmless.
fn process_objects() -> Vec<ProcObj> {
    try_process_objects().unwrap_or_default()
}

fn is_running_output(id: AudioObjectID) -> bool {
    get_prop::<u32>(id, PROCESS_IS_RUNNING_OUTPUT).is_ok_and(|v| v != 0)
}

/// `(ppid, start time in µs)` of a process, from `proc_pidinfo`.
fn bsd_info(pid: u32) -> Option<(u32, u64)> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: `info` is a correctly sized out buffer.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then(|| {
        (
            info.pbi_ppid,
            info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        )
    })
}

fn descends(pid: u32, roots: &[u32]) -> bool {
    descends_from(
        pid,
        roots,
        |p| bsd_info(p).map(|i| i.0),
        |p| bsd_info(p).map(|i| i.1),
    )
}

/// Bundle identifier of a running application (`NSRunningApplication`,
/// AppKit), used to attribute helper processes (`<bundle>.helper...`).
fn app_bundle_id(pid: u32) -> Option<String> {
    let cls = AnyClass::get(c"NSRunningApplication")?;
    // SAFETY: documented class method / property; nil handled by Option.
    unsafe {
        let app: Option<Retained<AnyObject>> =
            msg_send![cls, runningApplicationWithProcessIdentifier: pid as i32];
        let app = app?;
        let bid: Option<Retained<NSString>> = msg_send![&*app, bundleIdentifier];
        let s = bid?.to_string();
        (!s.is_empty()).then_some(s)
    }
}

// ---------------------------------------------------------------------------
// Target resolution (which process objects go into the tap)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Plan {
    /// Global tap minus these PIDs' trees.
    Exclude { pids: Vec<u32> },
    /// Mixdown of these PIDs' trees plus bundle-ID helpers, never anything
    /// in the `exclude` trees (Mumble, mvid-app: the shared app may be their
    /// ancestor, e.g. the terminal that started Mumble).
    Include {
        pids: Vec<u32>,
        bundles: Vec<String>,
        exclude: Vec<u32>,
    },
}

impl Plan {
    fn new(target: &AudioCaptureTarget, self_pid: u32) -> Result<Self, CaptureError> {
        match target {
            AudioCaptureTarget::WholeSystemExcept { pids } => {
                let mut pids = pids.clone();
                if !pids.contains(&self_pid) {
                    pids.push(self_pid);
                }
                Ok(Plan::Exclude { pids })
            }
            AudioCaptureTarget::AppTrees { pids, exclude } => {
                let objs = process_objects();
                let mut bundles = Vec::new();
                for &pid in pids {
                    let bid = app_bundle_id(pid).or_else(|| {
                        objs.iter()
                            .find(|o| o.pid == pid)
                            .and_then(|o| o.bundle.clone())
                    });
                    if let Some(b) = bid
                        && !bundles.contains(&b)
                    {
                        bundles.push(b);
                    }
                }
                tracing::info!(?pids, ?bundles, "screen audio: app tap targets");
                let mut exclude = exclude.clone();
                if !exclude.contains(&self_pid) {
                    exclude.push(self_pid);
                }
                Ok(Plan::Include {
                    pids: pids.clone(),
                    bundles,
                    exclude,
                })
            }
            AudioCaptureTarget::TestTone => Err(CaptureError::Other(
                "test tone is not a Core Audio target".into(),
            )),
        }
    }

    fn is_exclude(&self) -> bool {
        matches!(self, Plan::Exclude { .. })
    }

    /// Whether this process object belongs in the tap's process list (the
    /// exclusion list for `Exclude`, the inclusion list for `Include`).
    fn selects(&self, o: &ProcObj, self_pid: u32) -> bool {
        match self {
            Plan::Exclude { pids } => descends(o.pid, pids),
            Plan::Include {
                pids,
                bundles,
                exclude,
            } => {
                if o.pid == self_pid || descends(o.pid, exclude) {
                    return false;
                }
                descends(o.pid, pids)
                    || o.bundle.as_deref().is_some_and(|b| {
                        bundles.iter().any(|t| {
                            b == t || (b.starts_with(t.as_str()) && b[t.len()..].starts_with('.'))
                        })
                    })
            }
        }
    }

    /// Sorted object IDs for the tap description.
    fn objects(&self, objs: &[ProcObj], self_pid: u32) -> Vec<AudioObjectID> {
        let mut v: Vec<AudioObjectID> = objs
            .iter()
            .filter(|o| self.selects(o, self_pid))
            .map(|o| o.id)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Whether something that the tap should hear is playing right now
    /// (permission heuristic).
    fn something_audible(
        &self,
        objs: &[ProcObj],
        selected: &[AudioObjectID],
        self_pid: u32,
    ) -> bool {
        objs.iter()
            .filter(|o| o.pid != self_pid && o.pid != 0)
            .filter(|o| selected.contains(&o.id) != self.is_exclude())
            .any(|o| is_running_output(o.id))
    }
}

// ---------------------------------------------------------------------------
// Property listeners -> flags
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Flags {
    processes: AtomicBool,
    format: AtomicBool,
}

fn listeners() -> &'static Mutex<HashMap<usize, Arc<Flags>>> {
    static L: OnceLock<Mutex<HashMap<usize, Arc<Flags>>>> = OnceLock::new();
    L.get_or_init(Default::default)
}

/// Called on a Core Audio notification thread. `client` is a key into
/// [`listeners`], so a late call after removal is harmless.
unsafe extern "C" fn on_property(
    _obj: AudioObjectID,
    n: u32,
    addrs: *const PropAddr,
    client: *mut c_void,
) -> OSStatus {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let Some(flags) = listeners()
            .lock()
            .ok()
            .and_then(|m| m.get(&(client as usize)).cloned())
        else {
            return;
        };
        let addrs = if addrs.is_null() || n == 0 {
            &[][..]
        } else {
            // SAFETY: Core Audio passes `n` addresses.
            unsafe { std::slice::from_raw_parts(addrs, n as usize) }
        };
        for a in addrs {
            match a.selector {
                HW_PROCESS_OBJECT_LIST => flags.processes.store(true, Ordering::SeqCst),
                _ => flags.format.store(true, Ordering::SeqCst),
            }
        }
    }));
    0
}

struct Listener {
    obj: AudioObjectID,
    addr: PropAddr,
    key: usize,
}

impl Listener {
    fn add(obj: AudioObjectID, selector: u32, key: usize) -> Option<Self> {
        let a = addr(selector);
        // SAFETY: `on_property` matches AudioObjectPropertyListenerProc.
        let st =
            unsafe { AudioObjectAddPropertyListener(obj, &a, on_property, key as *mut c_void) };
        if st != 0 {
            tracing::debug!(st, selector, "AudioObjectAddPropertyListener failed");
            return None;
        }
        Some(Self { obj, addr: a, key })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // SAFETY: same arguments as the registration.
        unsafe {
            AudioObjectRemovePropertyListener(
                self.obj,
                &self.addr,
                on_property,
                self.key as *mut c_void,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// One tap + aggregate device + IOProc
// ---------------------------------------------------------------------------

/// State shared with the IOProc block. The sink is only touched from the
/// backend's serial dispatch queue (every IOProc of this backend runs on it),
/// so there is never concurrent access.
struct IoShared {
    sink: UnsafeCell<CaptureSink>,
    callbacks: AtomicU64,
    /// Ever saw a non-zero sample (permission heuristic).
    heard: AtomicBool,
    panicked: AtomicBool,
}

// SAFETY: see the type docs (serial queue); the atomics are Sync anyway.
unsafe impl Sync for IoShared {}

/// The IOProc body: forward the tap's input buffers as interleaved stereo.
fn io_callback(io: &IoShared, input: *const c_void) {
    io.callbacks.fetch_add(1, Ordering::Relaxed);
    if input.is_null() {
        return;
    }
    // SAFETY: Core Audio passes a valid AudioBufferList with `count` buffers
    // for the duration of the call; buffer data is f32 (tap format).
    let bufs = unsafe {
        let list = &*(input as *const AudioBufferList);
        std::slice::from_raw_parts(list.buffers.as_ptr(), list.count as usize)
    };
    let slice = |b: &AudioBuffer| -> &[f32] {
        if b.data.is_null() {
            &[]
        } else {
            // SAFETY: `size` bytes of f32 samples.
            unsafe { std::slice::from_raw_parts(b.data as *const f32, b.size as usize / 4) }
        }
    };
    let Some(first) = bufs.first() else { return };
    let a = slice(first);
    let b = bufs.get(1).map(slice);
    if !io.heard.load(Ordering::Relaxed) && (any_nonzero(a) || b.is_some_and(any_nonzero)) {
        io.heard.store(true, Ordering::Relaxed);
    }
    // SAFETY: only this serial queue touches the sink (IoShared docs).
    let sink = unsafe { &mut *io.sink.get() };
    let mut scratch = [0.0f32; 1024];
    stereo_chunks(a, first.channels as usize, b, &mut scratch, |c| {
        sink.push(c);
    });
}

struct Tap {
    fns: TapFns,
    tap: AudioObjectID,
    agg: AudioObjectID,
    proc_id: *mut c_void,
    _block:
        RcBlock<dyn Fn(*const c_void, *const c_void, *const c_void, *mut c_void, *const c_void)>,
    _format_listener: Option<Listener>,
    rate: u32,
}

/// What failed while building a tap.
#[derive(Debug)]
struct TapError {
    step: &'static str,
    status: OSStatus,
}

/// `kAudioDevicePermissionsError` ('!hog'): what Core Audio returns when
/// System Audio Recording is denied.
const PERMISSIONS_ERROR: OSStatus = 0x2168_6f67;

impl TapError {
    /// The user-facing error (the OSStatus goes to the log only).
    fn to_capture_error(&self, what: &str) -> CaptureError {
        tracing::warn!(error = %self, "screen audio: Core Audio tap failed");
        if self.status == PERMISSIONS_ERROR {
            CaptureError::PermissionDenied(DENIED_MSG.into())
        } else {
            CaptureError::Other(format!("{what} (Core Audio could not start the capture)."))
        }
    }
}

impl std::fmt::Display for TapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed (OSStatus {})", self.step, self.status)
    }
}

// SAFETY: `proc_id` is an opaque Core Audio handle usable from any thread,
// and the block is only retained/released (thread-safe) after creation; it
// is invoked by Core Audio on the backend's serial queue.
unsafe impl Send for Tap {}

impl Tap {
    /// Builds and starts a tap over `objects` (exclusion or inclusion list).
    ///
    /// # Safety
    /// `queue` must be a live serial dispatch queue used by no other IOProc
    /// sink than `io`'s.
    unsafe fn start(
        fns: TapFns,
        objects: &[AudioObjectID],
        exclude: bool,
        io: &Arc<IoShared>,
        queue: *mut c_void,
        ctl: &CaptureControl,
        listener_key: usize,
    ) -> Result<Self, TapError> {
        let nums: Vec<Retained<NSNumber>> = objects.iter().map(|o| NSNumber::new_u32(*o)).collect();
        let arr = NSArray::from_retained_slice(&nums);
        // SAFETY (whole block): documented CATapDescription / Core Audio
        // calls; every object created here is destroyed on the error paths.
        unsafe {
            let cls = AnyClass::get(c"CATapDescription").ok_or(TapError {
                step: "CATapDescription",
                status: -1,
            })?;
            let alloc: *mut AnyObject = msg_send![cls, alloc];
            let raw: *mut AnyObject = if exclude {
                msg_send![alloc, initStereoGlobalTapButExcludeProcesses: &*arr]
            } else {
                msg_send![alloc, initStereoMixdownOfProcesses: &*arr]
            };
            let desc: Retained<AnyObject> = Retained::from_raw(raw).ok_or(TapError {
                step: "CATapDescription init",
                status: -1,
            })?;
            let _: () = msg_send![&*desc, setName: &*NSString::from_str("mvid screen audio")];
            let _: () = msg_send![&*desc, setPrivate: Bool::YES];
            // CATapUnmuted: the sharer keeps hearing their own audio.
            let _: () = msg_send![&*desc, setMuteBehavior: 0isize];
            let uuid: Retained<NSUUID> = msg_send![&*desc, UUID];
            let tap_uid = uuid.UUIDString();

            let mut tap = UNKNOWN_OBJECT;
            let st = (fns.create)(Retained::as_ptr(&desc) as *mut AnyObject, &mut tap);
            if st != 0 || tap == UNKNOWN_OBJECT {
                return Err(TapError {
                    step: "AudioHardwareCreateProcessTap",
                    status: st,
                });
            }
            let destroy_tap = || {
                (fns.destroy)(tap);
            };

            let tap_format: Option<Asbd> = get_prop(tap, TAP_FORMAT).ok();

            // Private aggregate device whose only input is the tap.
            let sub_tap = NSDictionary::from_slices::<NSString>(
                &[&NSString::from_str("uid"), &NSString::from_str("drift")],
                &[&*tap_uid as &AnyObject, &*NSNumber::new_bool(true)],
            );
            let taps = NSArray::from_retained_slice(&[sub_tap]);
            let agg_uid = NSUUID::new().UUIDString();
            let name = NSString::from_str("mvid screen audio");
            let (yes, no) = (NSNumber::new_bool(true), NSNumber::new_bool(false));
            let keys = ["name", "uid", "private", "stacked", "tapautostart", "taps"]
                .map(NSString::from_str);
            let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
            let vals: [&AnyObject; 6] = [&name, &agg_uid, &yes, &no, &yes, &taps];
            let dict = NSDictionary::from_slices(&key_refs, &vals);
            let mut agg = UNKNOWN_OBJECT;
            let st = AudioHardwareCreateAggregateDevice(Retained::as_ptr(&dict).cast(), &mut agg);
            if st != 0 || agg == UNKNOWN_OBJECT {
                destroy_tap();
                return Err(TapError {
                    step: "AudioHardwareCreateAggregateDevice",
                    status: st,
                });
            }

            // The IOProc sees the aggregate's input stream; prefer its format.
            let in_format: Option<Asbd> = get_prop_scoped(
                agg,
                PropAddr {
                    selector: DEVICE_STREAM_FORMAT,
                    scope: SCOPE_INPUT,
                    element: ELEMENT_MAIN,
                },
            )
            .ok();
            let nominal: Option<f64> = get_prop(agg, DEVICE_NOMINAL_SAMPLE_RATE).ok();
            let rate = in_format
                .map(|f| f.sample_rate)
                .filter(|r| *r >= 8000.0)
                .or(nominal.filter(|r| *r >= 8000.0))
                .or(tap_format.map(|f| f.sample_rate).filter(|r| *r >= 8000.0))
                .unwrap_or(48_000.0)
                .round() as u32;
            if let Some(f) = tap_format.or(in_format)
                && (f.format_flags & FORMAT_FLAG_FLOAT == 0 || f.bits_per_channel != 32)
            {
                tracing::warn!(?f, "unexpected tap format (expected float32)");
            }
            tracing::debug!(?tap_format, ?in_format, ?nominal, rate, "tap formats");
            // Before the first push (CaptureControl contract).
            ctl.set_sample_rate(rate);

            let io2 = io.clone();
            let block = RcBlock::new(
                move |_now: *const c_void,
                      input: *const c_void,
                      _in_time: *const c_void,
                      _out: *mut c_void,
                      _out_time: *const c_void| {
                    if std::panic::catch_unwind(AssertUnwindSafe(|| io_callback(&io2, input)))
                        .is_err()
                    {
                        io2.panicked.store(true, Ordering::Relaxed);
                    }
                },
            );
            let mut proc_id: *mut c_void = std::ptr::null_mut();
            let st = AudioDeviceCreateIOProcIDWithBlock(&mut proc_id, agg, queue, &block);
            if st != 0 || proc_id.is_null() {
                AudioHardwareDestroyAggregateDevice(agg);
                destroy_tap();
                return Err(TapError {
                    step: "AudioDeviceCreateIOProcIDWithBlock",
                    status: st,
                });
            }
            let st = AudioDeviceStart(agg, proc_id);
            if st != 0 {
                AudioDeviceDestroyIOProcID(agg, proc_id);
                AudioHardwareDestroyAggregateDevice(agg);
                destroy_tap();
                return Err(TapError {
                    step: "AudioDeviceStart",
                    status: st,
                });
            }
            let format_listener = Listener::add(tap, TAP_FORMAT, listener_key);
            Ok(Tap {
                fns,
                tap,
                agg,
                proc_id,
                _block: block,
                _format_listener: format_listener,
                rate,
            })
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self._format_listener = None;
        // SAFETY: tear down in the documented order; the IDs are ours.
        unsafe {
            AudioDeviceStop(self.agg, self.proc_id);
            AudioDeviceDestroyIOProcID(self.agg, self.proc_id);
            AudioHardwareDestroyAggregateDevice(self.agg);
            (self.fns.destroy)(self.tap);
        }
    }
}

// ---------------------------------------------------------------------------
// Backend: worker thread owning the current tap
// ---------------------------------------------------------------------------

/// A serial dispatch queue (released on drop).
struct Queue(*mut c_void);

// SAFETY: dispatch queues are thread-safe objects.
unsafe impl Send for Queue {}

extern "C" fn noop(_: *mut c_void) {}

impl Queue {
    fn new() -> Self {
        // SAFETY: NULL attr = serial queue.
        Self(unsafe {
            dispatch_queue_create(c"mvid.screen-audio.tap".as_ptr(), std::ptr::null_mut())
        })
    }

    /// Waits until every block already queued (IOProc calls) has run.
    fn barrier(&self) {
        // SAFETY: live queue; `noop` ignores its context.
        unsafe { dispatch_sync_f(self.0, std::ptr::null_mut(), noop) }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.barrier();
        // SAFETY: we own the reference from dispatch_queue_create.
        unsafe { dispatch_release(self.0) }
    }
}

/// How long a debounced process-list change waits for quiet, and at most.
const REBUILD_QUIET: Duration = Duration::from_millis(150);
const REBUILD_MAX: Duration = Duration::from_millis(500);
/// Exact zeros for this long while something relevant plays = probably
/// denied (warned once, never fatal).
const DENIED_AFTER: Duration = Duration::from_secs(5);
/// While it stays like that, rebuild the tap after this, doubling up to
/// [`ZERO_RETRY_MAX`] (picks up a permission granted meanwhile).
const ZERO_RETRY_FIRST: Duration = Duration::from_secs(5);
const ZERO_RETRY_MAX: Duration = Duration::from_secs(60);
/// No IOProc call at all for this long with a running tap = broken.
const SILENT_DEVICE_AFTER: Duration = Duration::from_secs(3);
const CHECK_EVERY: Duration = Duration::from_millis(500);

const DENIED_MSG: &str = "macOS blocked system audio recording for mvid. Allow it in System \
     Settings > Privacy & Security > Screen & System Audio Recording, then share again.";
/// The heuristic's warning: it may also be an open permission prompt or an
/// app playing digital silence, so the capture keeps running.
const MAYBE_DENIED_MSG: &str = "mvid receives only silence from your computer audio. If macOS \
     asked about system audio recording, allow it; otherwise allow mvid in System Settings > \
     Privacy & Security > Screen & System Audio Recording.";

struct Worker {
    fns: TapFns,
    plan: Plan,
    self_pid: u32,
    io: Arc<IoShared>,
    ctl: CaptureControl,
    flags: Arc<Flags>,
    key: usize,
    tap: Option<Tap>,
    objects: Vec<AudioObjectID>,
    tap_started: Option<Instant>,
    zeros_since: Option<Instant>,
    /// The "only silence" warning was sent (once per capture).
    warned: bool,
    /// Next zero-retry rebuild and the back-off after it.
    zero_retry: Option<(Instant, Duration)>,
    failed: bool,
    // Declared last: dropped after the tap, so the IOProc barrier runs last.
    queue: Queue,
}

impl Worker {
    fn rebuild(&mut self, objs: &[ProcObj], force: bool) -> Result<(), TapError> {
        let objects = self.plan.objects(objs, self.self_pid);
        if !force && self.tap.is_some() == self.wants_tap(&objects) && objects == self.objects {
            return Ok(());
        }
        // Old tap first: running taps cannot be edited.
        self.tap = None;
        self.queue.barrier();
        // Per tap: a rebuilt tap that never runs must be noticed, and the
        // silence heuristic starts over.
        self.io.callbacks.store(0, Ordering::Relaxed);
        self.io.heard.store(false, Ordering::Relaxed);
        self.objects = objects;
        self.tap_started = None;
        self.zeros_since = None;
        if !self.wants_tap(&self.objects) {
            tracing::info!("screen audio: no matching process yet (silence)");
            return Ok(());
        }
        // SAFETY: our private serial queue; only `self.io` is pushed from it.
        let tap = unsafe {
            Tap::start(
                self.fns,
                &self.objects,
                self.plan.is_exclude(),
                &self.io,
                self.queue.0,
                &self.ctl,
                self.key,
            )
        }?;
        tracing::info!(
            exclude = self.plan.is_exclude(),
            objects = ?self.objects,
            rate = tap.rate,
            "screen audio: Core Audio tap running"
        );
        self.tap = Some(tap);
        self.tap_started = Some(Instant::now());
        Ok(())
    }

    /// An include tap with nothing to include would capture nothing (or be
    /// rejected); wait for a matching process instead.
    fn wants_tap(&self, objects: &[AudioObjectID]) -> bool {
        self.plan.is_exclude() || !objects.is_empty()
    }

    fn fail(&mut self, err: CaptureError) {
        if !self.failed {
            self.failed = true;
            self.tap = None;
            self.ctl.fail(err);
        }
    }

    /// Returns true when the tap should be rebuilt (silence retry).
    fn check_health(&mut self, now: Instant) -> bool {
        if self.failed || self.tap.is_none() {
            return false;
        }
        if self.io.panicked.load(Ordering::Relaxed) {
            self.fail(CaptureError::Other("screen audio capture crashed".into()));
            return false;
        }
        let started = self.tap_started.unwrap_or(now);
        if self.io.callbacks.load(Ordering::Relaxed) == 0 {
            if now.duration_since(started) >= SILENT_DEVICE_AFTER {
                self.fail(CaptureError::Other(
                    "Computer audio stopped: Core Audio did not deliver any (the capture \
                     device did not run)."
                        .into(),
                ));
            }
            return false;
        }
        if self.io.heard.load(Ordering::Relaxed) {
            self.zeros_since = None;
            self.zero_retry = None;
            return false;
        }
        let objs = process_objects();
        if !self
            .plan
            .something_audible(&objs, &self.objects, self.self_pid)
        {
            self.zeros_since = None;
            return false;
        }
        let since = *self.zeros_since.get_or_insert(now);
        if now.duration_since(since) < DENIED_AFTER {
            return false;
        }
        if !self.warned {
            self.warned = true;
            tracing::warn!(
                "screen audio: only exact zeros while audio plays (permission denied, prompt \
                 open, or digital silence); capture keeps running"
            );
            self.ctl
                .warn(CaptureError::PermissionDenied(MAYBE_DENIED_MSG.into()));
        }
        match self.zero_retry {
            None => {
                self.zero_retry = Some((now + ZERO_RETRY_FIRST, ZERO_RETRY_FIRST));
                false
            }
            Some((at, wait)) if now >= at => {
                let wait = (wait * 2).min(ZERO_RETRY_MAX);
                self.zero_retry = Some((now + wait, wait));
                true
            }
            Some(_) => false,
        }
    }

    fn run(mut self, stop: mpsc::Receiver<()>) {
        let _sys_listeners = [
            Listener::add(SYSTEM_OBJECT, HW_PROCESS_OBJECT_LIST, self.key),
            Listener::add(SYSTEM_OBJECT, HW_DEFAULT_OUTPUT_DEVICE, self.key),
        ];
        let mut changed_first: Option<Instant> = None;
        let mut changed_last = Instant::now();
        let mut last_check = Instant::now();
        loop {
            match stop.recv_timeout(Duration::from_millis(50)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if self.failed {
                continue;
            }
            let now = Instant::now();
            let format = self.flags.format.swap(false, Ordering::SeqCst);
            if self.flags.processes.swap(false, Ordering::SeqCst) {
                changed_first.get_or_insert(now);
                changed_last = now;
            }
            let due = changed_first.is_some_and(|first| {
                now.duration_since(changed_last) >= REBUILD_QUIET
                    || now.duration_since(first) >= REBUILD_MAX
            });
            let mut retry = false;
            if now.duration_since(last_check) >= CHECK_EVERY {
                last_check = now;
                retry = self.check_health(now);
                if self.failed {
                    continue;
                }
            }
            if format || due || retry {
                let Some(objs) = try_process_objects() else {
                    // Keep the current tap; try again shortly.
                    tracing::debug!("screen audio: process list unreadable, rebuild later");
                    changed_first.get_or_insert(now);
                    changed_last = now;
                    if format {
                        self.flags.format.store(true, Ordering::SeqCst);
                    }
                    continue;
                };
                changed_first = None;
                if format {
                    tracing::info!("screen audio: output format/device changed, rebuilding tap");
                }
                if retry {
                    tracing::info!("screen audio: still only silence, rebuilding tap");
                }
                if let Err(e) = self.rebuild(&objs, format || retry) {
                    let err = e.to_capture_error("Computer audio stopped");
                    self.fail(err);
                }
            }
        }
        self.tap = None;
    }
}

struct MacBackend {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    key: usize,
}

impl CaptureBackend for MacBackend {
    fn name(&self) -> &'static str {
        "coreaudio-process-tap"
    }
}

impl Drop for MacBackend {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Ok(mut m) = listeners().lock() {
            m.remove(&self.key);
        }
    }
}

static NEXT_KEY: AtomicUsize = AtomicUsize::new(1);

pub(super) fn start(
    target: &AudioCaptureTarget,
    sink: CaptureSink,
) -> Result<Box<dyn CaptureBackend>, CaptureError> {
    let fns = tap_fns()?;
    let self_pid = std::process::id();
    let plan = Plan::new(target, self_pid)?;
    let ctl = sink.control();
    let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
    let flags = Arc::new(Flags::default());
    if let Ok(mut m) = listeners().lock() {
        m.insert(key, flags.clone());
    }
    let mut worker = Worker {
        fns,
        plan,
        self_pid,
        io: Arc::new(IoShared {
            sink: UnsafeCell::new(sink),
            callbacks: AtomicU64::new(0),
            heard: AtomicBool::new(false),
            panicked: AtomicBool::new(false),
        }),
        ctl,
        flags,
        key,
        tap: None,
        objects: Vec::new(),
        tap_started: None,
        zeros_since: None,
        warned: false,
        zero_retry: None,
        failed: false,
        queue: Queue::new(),
    };
    let cleanup = |key: usize| {
        if let Ok(mut m) = listeners().lock() {
            m.remove(&key);
        }
    };
    // First tap synchronously, so hard failures reach the caller directly.
    let objs = (0..5)
        .find_map(|i| {
            if i > 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            try_process_objects()
        })
        .ok_or_else(|| {
            cleanup(key);
            CaptureError::Other(
                "Computer audio is not available (Core Audio process list unreadable).".into(),
            )
        });
    let objs = match objs {
        Ok(o) => o,
        Err(e) => {
            drop(worker);
            return Err(e);
        }
    };
    if let Err(e) = worker.rebuild(&objs, true) {
        drop(worker);
        cleanup(key);
        return Err(e.to_capture_error("Computer audio is not available"));
    }
    let (stop_tx, stop_rx) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("mvid-coreaudio-tap".into())
        .spawn(move || worker.run(stop_rx));
    let thread = match thread {
        Ok(t) => t,
        Err(e) => {
            cleanup(key);
            return Err(CaptureError::Other(format!("screen audio thread: {e}")));
        }
    };
    Ok(Box::new(MacBackend {
        stop: Some(stop_tx),
        thread: Some(thread),
        key,
    }))
}

// ---------------------------------------------------------------------------
// ScreenCaptureKit picker observer
// ---------------------------------------------------------------------------

type OnSelect = Arc<dyn Fn(ShareSelection) + Send + Sync>;

fn observers() -> &'static Mutex<HashMap<usize, OnSelect>> {
    static O: OnceLock<Mutex<HashMap<usize, OnSelect>>> = OnceLock::new();
    O.get_or_init(Default::default)
}

/// `SCShareableContentStyle`.
const STYLE_WINDOW: isize = 1;
const STYLE_DISPLAY: isize = 2;
const STYLE_APPLICATION: isize = 3;

fn responds(obj: &AnyObject, sel: Sel) -> bool {
    // SAFETY: NSObject protocol method.
    let r: Bool = unsafe { msg_send![obj, respondsToSelector: sel] };
    r.as_bool()
}

/// PIDs from an `NSArray<SCRunningApplication *>`.
///
/// # Safety
/// `arr` must be an NSArray of SCRunningApplication (or nil).
unsafe fn app_pids(arr: Option<Retained<NSArray<AnyObject>>>, out: &mut Vec<u32>) {
    let Some(arr) = arr else { return };
    for app in arr.iter() {
        // SAFETY: SCRunningApplication.processID is a pid_t.
        let pid: i32 = unsafe { msg_send![&*app, processID] };
        if let Ok(pid) = u32::try_from(pid)
            && pid != 0
            && !out.contains(&pid)
        {
            out.push(pid);
        }
    }
}

/// Maps an `SCContentFilter` to what the user shares.
///
/// # Safety
/// `filter` must be an SCContentFilter (or nil).
unsafe fn selection_from_filter(filter: *mut AnyObject) -> Option<ShareSelection> {
    // SAFETY: caller contract; every selector is checked before use.
    unsafe {
        let filter = filter.as_ref()?;
        if !responds(filter, sel!(style)) {
            return Some(ShareSelection::UnknownApp);
        }
        let style: isize = msg_send![filter, style];
        match style {
            STYLE_DISPLAY => Some(ShareSelection::Display),
            STYLE_WINDOW | STYLE_APPLICATION => {
                // includedApplications / includedWindows: macOS 15.2+.
                let mut pids = Vec::new();
                if responds(filter, sel!(includedApplications)) {
                    let apps: Option<Retained<NSArray<AnyObject>>> =
                        msg_send![filter, includedApplications];
                    app_pids(apps, &mut pids);
                }
                if pids.is_empty() && responds(filter, sel!(includedWindows)) {
                    let windows: Option<Retained<NSArray<AnyObject>>> =
                        msg_send![filter, includedWindows];
                    if let Some(windows) = windows {
                        for w in windows.iter() {
                            let app: Option<Retained<AnyObject>> =
                                msg_send![&*w, owningApplication];
                            if let Some(app) = app {
                                let pid: i32 = msg_send![&*app, processID];
                                if let Ok(pid) = u32::try_from(pid)
                                    && pid != 0
                                    && !pids.contains(&pid)
                                {
                                    pids.push(pid);
                                }
                            }
                        }
                    }
                }
                if pids.is_empty() {
                    Some(ShareSelection::UnknownApp)
                } else {
                    Some(ShareSelection::Apps { pids })
                }
            }
            _ => None,
        }
    }
}

fn notify(this: &AnyObject, sel: ShareSelection) {
    let key = this as *const AnyObject as usize;
    let cb = observers().lock().ok().and_then(|m| m.get(&key).cloned());
    if let Some(cb) = cb {
        tracing::info!(selection = ?sel, "screen share picker selection");
        cb(sel);
    }
}

extern "C" fn did_update(
    this: &AnyObject,
    _cmd: Sel,
    _picker: *mut AnyObject,
    filter: *mut AnyObject,
    _stream: *mut AnyObject,
) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: ScreenCaptureKit passes an SCContentFilter.
        if let Some(sel) = unsafe { selection_from_filter(filter) } {
            notify(this, sel);
        }
    }));
}

extern "C" fn did_cancel(
    _this: &AnyObject,
    _cmd: Sel,
    _picker: *mut AnyObject,
    _stream: *mut AnyObject,
) {
    tracing::debug!("screen share picker cancelled");
}

extern "C" fn start_failed(_this: &AnyObject, _cmd: Sel, _error: *mut AnyObject) {
    tracing::debug!("screen share picker failed to start");
}

fn observer_class() -> Option<&'static AnyClass> {
    static CLS: OnceLock<Option<&'static AnyClass>> = OnceLock::new();
    *CLS.get_or_init(|| {
        let name: &CStr = c"MvidAudioPickerObserver";
        if let Some(c) = AnyClass::get(name) {
            return Some(c);
        }
        let mut b = ClassBuilder::new(name, NSObject::class())?;
        if let Some(p) = AnyProtocol::get(c"SCContentSharingPickerObserver") {
            b.add_protocol(p);
        }
        // SAFETY: signatures match SCContentSharingPickerObserver.
        unsafe {
            b.add_method(
                sel!(contentSharingPicker:didUpdateWithFilter:forStream:),
                did_update as extern "C" fn(_, _, _, _, _),
            );
            b.add_method(
                sel!(contentSharingPicker:didCancelForStream:),
                did_cancel as extern "C" fn(_, _, _, _),
            );
            b.add_method(
                sel!(contentSharingPickerStartDidFailWithError:),
                start_failed as extern "C" fn(_, _, _),
            );
        }
        Some(b.register())
    })
}

struct PickerWatch {
    picker: Retained<AnyObject>,
    observer: Retained<AnyObject>,
}

// SAFETY: the picker is a process-wide singleton and the observer an inert
// NSObject subclass; both are only retained/released and messaged with
// thread-safe add/removeObserver.
unsafe impl Send for PickerWatch {}

impl SelectionWatch for PickerWatch {}

impl Drop for PickerWatch {
    fn drop(&mut self) {
        // SAFETY: documented SCContentSharingPicker method.
        unsafe {
            let _: () = msg_send![&*self.picker, removeObserver: &*self.observer];
        }
        let key = Retained::as_ptr(&self.observer) as usize;
        if let Ok(mut m) = observers().lock() {
            m.remove(&key);
        }
    }
}

pub(super) fn watch_picker(
    on_select: Arc<dyn Fn(ShareSelection) + Send + Sync>,
) -> Result<Box<dyn SelectionWatch>, CaptureError> {
    // No point watching if the tap cannot run anyway.
    tap_fns()?;
    let picker_cls = AnyClass::get(c"SCContentSharingPicker")
        .ok_or_else(|| CaptureError::Unsupported(NEEDS_14_2.into()))?;
    let cls = observer_class()
        .ok_or_else(|| CaptureError::Other("could not register the picker observer".into()))?;
    // SAFETY: documented class property / NSObject init / addObserver:.
    unsafe {
        let picker: Option<Retained<AnyObject>> = msg_send![picker_cls, sharedPicker];
        let picker =
            picker.ok_or_else(|| CaptureError::Other("no SCContentSharingPicker".into()))?;
        let observer: Retained<AnyObject> = msg_send![cls, new];
        let key = Retained::as_ptr(&observer) as usize;
        if let Ok(mut m) = observers().lock() {
            m.insert(key, on_select);
        }
        let _: () = msg_send![&*picker, addObserver: &*observer];
        tracing::debug!("screen share picker observer registered");
        Ok(Box::new(PickerWatch { picker, observer }))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::audio::goertzel_power;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn gate_reports_tap_support() {
        // macOS 14.2+ on every machine we build on; the message otherwise.
        match tap_fns() {
            Ok(_) => {}
            Err(e) => assert_eq!(e.to_string(), NEEDS_14_2),
        }
    }

    #[test]
    fn bundle_prefix_rule() {
        let plan = Plan::Include {
            pids: vec![u32::MAX - 1],
            bundles: vec!["com.google.Chrome".into()],
            exclude: vec![],
        };
        let o = |b: &str| ProcObj {
            id: 1,
            pid: u32::MAX - 2,
            bundle: Some(b.into()),
        };
        assert!(plan.selects(&o("com.google.Chrome"), 0));
        assert!(plan.selects(&o("com.google.Chrome.helper"), 0));
        assert!(!plan.selects(&o("com.google.ChromeX"), 0));
        assert!(!plan.selects(&o("org.mozilla.firefox"), 0));
    }

    #[test]
    fn app_share_never_includes_excluded_trees() {
        // Sharing our parent (e.g. the terminal that started Mumble/mvid):
        // its tree includes us, but excluded trees win over included ones.
        let me = std::process::id();
        let parent = bsd_info(me).map(|i| i.0).unwrap();
        let plan = Plan::Include {
            pids: vec![parent],
            bundles: vec!["com.example.app".into()],
            exclude: vec![me],
        };
        let o = |pid: u32, b: Option<&str>| ProcObj {
            id: 1,
            pid,
            bundle: b.map(Into::into),
        };
        assert!(plan.selects(&o(parent, None), 0));
        assert!(!plan.selects(&o(me, None), 0));
        assert!(!plan.selects(&o(me, Some("com.example.app.helper")), 0));
    }

    #[test]
    fn own_process_descends_from_itself_and_parent() {
        let me = std::process::id();
        let parent = bsd_info(me).map(|i| i.0).unwrap();
        assert!(descends(me, &[me]));
        assert!(descends(me, &[parent]));
        assert!(!descends(parent, &[me]));
    }

    /// Writes a 16-bit mono WAV of a sine.
    fn write_wav(path: &std::path::Path, hz: f32, secs: f32) {
        let sr = 48_000u32;
        let n = (sr as f32 * secs) as u32;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + n * 2).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&sr.to_le_bytes());
        b.extend_from_slice(&(sr * 2).to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(n * 2).to_le_bytes());
        for i in 0..n {
            let s = (0.3 * (2.0 * std::f32::consts::PI * hz * i as f32 / sr as f32).sin() * 32767.0)
                as i16;
            b.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, b).unwrap();
    }

    struct Probe {
        rms: f32,
        tone: f32,
        rate: u32,
        samples: usize,
        status: Option<CaptureError>,
    }

    /// Runs one backend for `secs` and measures what arrives.
    fn probe(target: AudioCaptureTarget, secs: f32, hz: f32) -> Result<Probe, CaptureError> {
        let (producer, mut consumer) = rtrb::RingBuffer::new(48_000 * 2 * 8);
        let (tx, rx) = mpsc::channel();
        let rate = Arc::new(AtomicU32::new(48_000));
        let sink = CaptureSink {
            producer,
            ctl: CaptureControl {
                rate: rate.clone(),
                self_excluded: Arc::new(AtomicBool::new(true)),
                events: tx,
                generation: 1,
            },
        };
        let backend = start(&target, sink)?;
        // Skip the first half second (tap start-up, afplay start-up).
        std::thread::sleep(Duration::from_millis(500));
        let skip = consumer.slots();
        if let Ok(c) = consumer.read_chunk(skip) {
            c.commit_all();
        }
        std::thread::sleep(Duration::from_secs_f32(secs));
        drop(backend);
        let n = consumer.slots();
        let mut v = vec![0.0f32; n];
        if n > 0 {
            consumer.pop_entire_slice(&mut v).unwrap();
        }
        let status = rx.try_iter().find_map(|c| match c {
            super::super::PumpCmd::Failed(_, e) => Some(e),
            _ => None,
        });
        let rate = rate.load(Ordering::Relaxed);
        let (rms, _) = crate::media::audio::rms_peak_f32(&v);
        let tone = if v.len() > 4096 {
            // Share of the left channel's power at `hz` (1.0 = pure tone).
            let frames = (v.len() / 2) as f32;
            let ms: f32 = v.iter().step_by(2).map(|s| s * s).sum::<f32>() / frames;
            let p = goertzel_power(&v, 2, 0, rate, hz);
            if ms > 0.0 { 2.0 * p / ms } else { 0.0 }
        } else {
            0.0
        };
        Ok(Probe {
            rms,
            tone,
            rate,
            samples: v.len(),
            status,
        })
    }

    /// Manual check with real audio (run with `--ignored --nocapture`):
    /// plays a 1 kHz tone with `afplay` and taps it four ways.
    #[test]
    #[ignore = "plays sound and needs System Audio Recording permission"]
    fn tap_probe_afplay() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("tone.wav");
        write_wav(&wav, 1000.0, 30.0);
        // Start afplay outside our process tree (the shell exits at once and
        // afplay is re-parented to launchd), like a real app would be.
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("afplay -v 0.3 \"$0\" >/dev/null 2>&1 & echo $!")
            .arg(&wav)
            .output()
            .unwrap();
        let ap: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        std::thread::sleep(Duration::from_millis(700));
        let me = std::process::id();
        let parent = bsd_info(me).map(|i| i.0).unwrap();
        eprintln!(
            "afplay parent: {:?} (1 = outside our tree)",
            bsd_info(ap).map(|i| i.0)
        );
        eprintln!(
            "self pid {me} -> process object {}, afplay pid {ap} -> {}",
            pid_to_process_object(me as i32),
            pid_to_process_object(ap as i32)
        );
        for o in process_objects() {
            eprintln!(
                "  obj {} pid {} out {} bundle {:?}",
                o.id,
                o.pid,
                is_running_output(o.id),
                o.bundle
            );
        }
        let cases = [
            (
                "global minus self (afplay audible)",
                AudioCaptureTarget::WholeSystemExcept { pids: vec![me] },
                true,
            ),
            (
                "global minus afplay",
                AudioCaptureTarget::WholeSystemExcept { pids: vec![ap, me] },
                false,
            ),
            (
                "app tree afplay",
                AudioCaptureTarget::AppTrees {
                    pids: vec![ap],
                    exclude: vec![me],
                },
                true,
            ),
            (
                "app tree of our parent (cargo)",
                AudioCaptureTarget::AppTrees {
                    pids: vec![parent],
                    exclude: vec![me],
                },
                false,
            ),
        ];
        let mut results = Vec::new();
        for (name, target, expect_tone) in cases {
            let r = probe(target, 2.0, 1000.0);
            match &r {
                Ok(p) => eprintln!(
                    "{name}: rate {} samples {} rms {:.4} 1kHz share {:.3} failure {:?}",
                    p.rate, p.samples, p.rms, p.tone, p.status
                ),
                Err(e) => eprintln!("{name}: start failed: {e}"),
            }
            results.push((name, expect_tone, r));
        }
        // SAFETY: plain kill(2) of the afplay we started.
        unsafe { libc::kill(ap as i32, libc::SIGTERM) };
        for (name, expect_tone, r) in results {
            let p = r.unwrap_or_else(|e| panic!("{name}: {e}"));
            if expect_tone {
                assert!(
                    p.rms > 0.02 && p.tone > 0.5,
                    "{name}: no tone (rms {}, share {})",
                    p.rms,
                    p.tone
                );
            } else {
                assert!(
                    p.tone < 0.5 || p.rms < 0.01,
                    "{name}: tone leaked (rms {}, share {})",
                    p.rms,
                    p.tone
                );
            }
        }
    }

    /// Manual check of the whole share path (picker observer registration,
    /// pump, resampling/i16 conversion, re-targeting) with real audio:
    /// `--ignored --nocapture`. The picker selection is injected the way the
    /// observer would deliver it.
    #[test]
    #[ignore = "plays sound and needs System Audio Recording permission"]
    fn screen_audio_probe_afplay() {
        use super::super::{AudioScope, AudioStatus, PumpCmd, ScreenAudio, ScreenAudioOptions};
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("tone.wav");
        write_wav(&wav, 1000.0, 30.0);
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("afplay -v 0.3 \"$0\" >/dev/null 2>&1 & echo $!")
            .arg(&wav)
            .output()
            .unwrap();
        let ap: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let statuses = Arc::new(Mutex::new(Vec::new()));
        let st = statuses.clone();
        // Pretend afplay is Mumble: a whole-display share must leave it out.
        let audio = ScreenAudio::start(
            ScreenAudioOptions {
                mumble_pid: Some(ap),
                test_tone: false,
                selection: None,
            },
            Arc::new(move |s| st.lock().unwrap().push(s)),
        )
        .unwrap();
        assert!(audio._watch.is_some(), "picker observer not registered");
        let mean_rms = |audio: &ScreenAudio| {
            let m = audio.meter();
            let mut sum = 0.0;
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(50));
                sum += m.rms();
            }
            (sum / 20.0, m.frames())
        };
        audio
            .cmd
            .send(PumpCmd::Select(ShareSelection::Display))
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let (display_rms, f1) = mean_rms(&audio);
        let s1 = audio.status();
        audio.stop();
        // Second share with a Mumble PID that plays nothing: the app share of
        // afplay carries the tone, and re-targeting to the display keeps it.
        let parent = bsd_info(std::process::id()).map(|i| i.0).unwrap();
        let st = statuses.clone();
        let audio = ScreenAudio::start(
            ScreenAudioOptions {
                mumble_pid: Some(parent),
                test_tone: false,
                selection: None,
            },
            Arc::new(move |s| st.lock().unwrap().push(s)),
        )
        .unwrap();
        audio
            .cmd
            .send(PumpCmd::Select(ShareSelection::Apps { pids: vec![ap] }))
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let (app_rms, f2) = mean_rms(&audio);
        let s2 = audio.status();
        audio
            .cmd
            .send(PumpCmd::Select(ShareSelection::Display))
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let (display2_rms, f3) = mean_rms(&audio);
        audio.stop();
        // SAFETY: plain kill(2) of the afplay we started.
        unsafe { libc::kill(ap as i32, libc::SIGTERM) };
        eprintln!("display (afplay not Mumble): rms {display2_rms:.4} frames {f3}");
        eprintln!("display (afplay as Mumble): {s1:?} rms {display_rms:.4} frames {f1}");
        eprintln!("app afplay: {s2:?} rms {app_rms:.4} frames {f2}");
        eprintln!("statuses: {:?}", statuses.lock().unwrap());
        assert_eq!(
            s1,
            AudioStatus::Capturing {
                scope: AudioScope::WholeSystem,
                self_excluded: true
            }
        );
        assert!(matches!(
            s2,
            AudioStatus::Capturing {
                scope: AudioScope::Apps,
                ..
            }
        ));
        assert!(app_rms > 0.04, "app share should carry the tone: {app_rms}");
        assert!(
            display2_rms > 0.04,
            "display share should carry afplay: {display2_rms}"
        );
        // Other apps may play too (only RMS is metered here; `tap_probe_afplay`
        // checks the tone itself): leaving afplay out must be clearly quieter.
        assert!(
            display_rms < display2_rms * 0.6,
            "Mumble stand-in leaked: {display_rms} vs {display2_rms}"
        );
        assert!(f1 > 80 && f3 > f2 + 80, "pump stalled: {f1} {f2} {f3}");
    }
}
