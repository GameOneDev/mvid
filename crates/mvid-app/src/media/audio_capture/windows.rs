//! Windows screen-share audio: WASAPI process loopback
//! (`ActivateAudioInterfaceAsync` on `VAD\Process_Loopback`, Windows 10
//! build 20348+ / Windows 11), docs/design/audio-streaming.md §3.2.
//!
//! * `WholeSystemExcept { pids: [mumble, self] }`:
//!   `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` on `pids[0]` (Mumble).
//!   The API takes one tree: if mvid-app (`pids[1]`) does not descend from
//!   Mumble (Toolhelp32 parent walk with a creation-time check against PID
//!   reuse), `CaptureControl::set_self_excluded(false)` is called before the
//!   first push and core suppresses local playback while the share runs.
//! * `AppTrees { pids: [app], exclude }` (one window shared, mvid's picker):
//!   `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` on the window's
//!   process: only that program (and its child processes) is heard. Refused
//!   if Mumble runs inside that tree.
//! * 48 kHz float stereo with `AUTOCONVERTPCM`; an event-driven capture
//!   thread (COM MTA) with a 10 ms wait timeout; silent packets become
//!   `push_silence`. Nothing arrives while nothing plays; the pump fills
//!   silence.
//! * Any activation/initialisation failure: `Unsupported("…needs Windows 11…")`.
//!   Never falls back to endpoint loopback (it would capture Mumble).

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use ::windows::Win32::Foundation::{
    CloseHandle, E_NOINTERFACE, E_POINTER, FILETIME, HANDLE, S_OK, WAIT_OBJECT_0,
};
use ::windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Vtbl,
    IAudioCaptureClient, IAudioClient, PROCESS_LOOPBACK_MODE,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use ::windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use ::windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use ::windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use ::windows::Win32::System::Threading::{
    CreateEventW, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, SetEvent,
    WaitForSingleObject,
};
use ::windows::Win32::System::Variant::VT_BLOB;
use ::windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

use super::util::descends_from;
use super::{AudioCaptureTarget, CaptureBackend, CaptureControl, CaptureError, CaptureSink};

const NEEDS_WIN11: &str =
    "Sharing computer audio needs Windows 11 (or Windows 10 build 20348 or later).";

/// `WAVE_FORMAT_IEEE_FLOAT` (mmreg.h).
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const RATE: u32 = 48_000;
/// Shared-mode buffer: 100 ms in 100 ns units (event-driven draining keeps
/// latency low; the slack survives scheduling stalls of the capture thread).
const BUFFER_HNS: i64 = 1_000_000;

/// An owned Win32 handle.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: we own the handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

/// A hand-written COM object implementing
/// `IActivateAudioInterfaceCompletionHandler` (+ `IUnknown`, `IAgileObject`)
/// that signals an event when `ActivateAudioInterfaceAsync` completes.
///
/// Not `#[implement]`: that macro expands to `::windows_core::...` paths,
/// which need `windows-core` as a direct dependency of mvid-app (it is not
/// one; only `windows` is).
#[repr(C)]
struct Completion {
    vtbl: *const IActivateAudioInterfaceCompletionHandler_Vtbl,
    refs: AtomicU32,
    event: Arc<OwnedHandle>,
}

/// `IAgileObject` ({94ea2b94-e9cc-49e0-c0ff-ee64ca8f5b90}): the activation
/// API requires an agile completion handler.
const IID_IAGILE_OBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

static COMPLETION_VTBL: IActivateAudioInterfaceCompletionHandler_Vtbl =
    IActivateAudioInterfaceCompletionHandler_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: completion_qi,
            AddRef: completion_add_ref,
            Release: completion_release,
        },
        ActivateCompleted: completion_done,
    };

unsafe extern "system" fn completion_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: COM calling convention; `this` is a live Completion.
    unsafe {
        if out.is_null() || iid.is_null() {
            return E_POINTER;
        }
        let iid = &*iid;
        if *iid == IUnknown::IID
            || *iid == IActivateAudioInterfaceCompletionHandler::IID
            || *iid == IID_IAGILE_OBJECT
        {
            completion_add_ref(this);
            *out = this;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn completion_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` is a live Completion.
    let c = unsafe { &*(this as *const Completion) };
    c.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn completion_release(this: *mut c_void) -> u32 {
    // SAFETY: `this` is a live Completion created by `Box::into_raw`; the
    // last release frees it.
    unsafe {
        let n = (*(this as *const Completion))
            .refs
            .fetch_sub(1, Ordering::AcqRel)
            - 1;
        if n == 0 {
            drop(Box::from_raw(this as *mut Completion));
        }
        n
    }
}

unsafe extern "system" fn completion_done(this: *mut c_void, _op: *mut c_void) -> HRESULT {
    // SAFETY: `this` is a live Completion; its event handle is open.
    unsafe {
        let c = &*(this as *const Completion);
        let _ = SetEvent(c.event.0);
    }
    S_OK
}

impl Completion {
    fn new_handler(event: Arc<OwnedHandle>) -> IActivateAudioInterfaceCompletionHandler {
        let raw = Box::into_raw(Box::new(Completion {
            vtbl: &COMPLETION_VTBL,
            refs: AtomicU32::new(1),
            event,
        }));
        // SAFETY: a valid COM object pointer with one reference, which the
        // returned interface owns (and releases on drop).
        unsafe { IActivateAudioInterfaceCompletionHandler::from_raw(raw.cast()) }
    }
}

/// Activates a process-loopback `IAudioClient` excluding `pid`'s tree.
///
/// # Safety
/// COM must be initialised on this thread.
unsafe fn activate(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> ::windows::core::Result<IAudioClient> {
    // SAFETY (whole block): documented WASAPI calls; `params` outlives the
    // activation (leaked if it does not complete), and the PROPVARIANT only
    // borrows it.
    unsafe {
        let event = Arc::new(OwnedHandle(CreateEventW(None, false, false, None)?));
        let params = Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: mode,
                },
            },
        });
        // `windows`' PROPVARIANT clears itself on drop (PropVariantClear),
        // which for VT_BLOB would CoTaskMemFree `pBlobData`: a pointer to
        // `params`, which COM did not allocate: heap corruption (0xc0000374).
        // Never drop it.
        let mut pv = ManuallyDrop::new(PROPVARIANT::default());
        {
            let inner = &mut pv.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB {
                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: &*params as *const AUDIOCLIENT_ACTIVATION_PARAMS as *mut u8,
            };
        }
        let handler = Completion::new_handler(event.clone());
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv as *const PROPVARIANT),
            &handler,
        )?;
        if WaitForSingleObject(event.0, 5_000) != WAIT_OBJECT_0 {
            // The activation may still read `params` later: keep it alive.
            let _ = Box::leak(params);
            return Err(::windows::core::Error::from_hresult(
                ::windows::Win32::Foundation::E_FAIL,
            ));
        }
        let mut hr = ::windows::core::HRESULT(0);
        let mut unk: Option<IUnknown> = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        unk.ok_or_else(|| {
            ::windows::core::Error::from_hresult(::windows::Win32::Foundation::E_FAIL)
        })?
        .cast::<IAudioClient>()
    }
}

fn float_stereo_48k() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// An initialised, started capture.
struct Capture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: OwnedHandle,
}

/// # Safety
/// COM must be initialised on this thread.
unsafe fn open(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> ::windows::core::Result<Capture> {
    // SAFETY: documented WASAPI sequence on this (MTA) thread.
    unsafe {
        let client = activate(pid, mode)?;
        let fmt = float_stereo_48k();
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_HNS,
            0,
            &fmt,
            None,
        )?;
        let event = OwnedHandle(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(event.0)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok(Capture {
            client,
            capture,
            event,
        })
    }
}

/// Drains every available packet into the sink. `Err` = the stream died.
///
/// # Safety
/// Called on the thread that opened `c`.
unsafe fn drain(c: &Capture, sink: &mut CaptureSink) -> ::windows::core::Result<()> {
    // SAFETY: GetBuffer/ReleaseBuffer pairs; the data pointer is valid for
    // `frames` float stereo frames until ReleaseBuffer.
    unsafe {
        loop {
            if c.capture.GetNextPacketSize()? == 0 {
                return Ok(());
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            c.capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            if frames > 0 {
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    sink.push_silence(frames as usize);
                } else {
                    let s = std::slice::from_raw_parts(data as *const f32, frames as usize * 2);
                    sink.push(s);
                }
            }
            c.capture.ReleaseBuffer(frames)?;
        }
    }
}

/// Snapshot of the process table: pid -> parent pid.
fn process_parents() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    // SAFETY: Toolhelp32 snapshot iteration with a correctly sized entry.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return map;
        };
        let snap = OwnedHandle(snap);
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap.0, &mut e).is_ok();
        while ok {
            map.insert(e.th32ProcessID, e.th32ParentProcessID);
            ok = Process32NextW(snap.0, &mut e).is_ok();
        }
    }
    map
}

/// Process creation time (100 ns since 1601), if the process can be opened.
fn creation_time(pid: u32) -> Option<u64> {
    // SAFETY: query-limited handle, closed by OwnedHandle.
    unsafe {
        let h = OwnedHandle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?);
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u).ok()?;
        Some(((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64)
    }
}

/// Whether `pid` is inside `root`'s process tree (so a tree exclusion of
/// `root` also excludes it).
fn in_tree(pid: u32, root: u32) -> bool {
    let parents = process_parents();
    descends_from(pid, &[root], |p| parents.get(&p).copied(), creation_time)
}

struct WinBackend {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureBackend for WinBackend {
    fn name(&self) -> &'static str {
        "wasapi-process-loopback"
    }
}

impl Drop for WinBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn capture_thread(
    root: u32,
    mode: PROCESS_LOOPBACK_MODE,
    mut sink: CaptureSink,
    ctl: CaptureControl,
    stop: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<(), CaptureError>>,
) {
    // SAFETY: balanced with CoUninitialize below; everything COM is dropped
    // before that.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_ok = com.is_ok();
    {
        // SAFETY: COM initialised on this thread (or already initialised in
        // a compatible mode; failures surface from the calls below).
        let cap = match unsafe { open(root, mode) } {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "WASAPI process loopback unavailable");
                let _ = ready.send(Err(CaptureError::Unsupported(NEEDS_WIN11.into())));
                if com_ok {
                    // SAFETY: matches the successful CoInitializeEx.
                    unsafe { CoUninitialize() };
                }
                return;
            }
        };
        let _ = ready.send(Ok(()));
        while !stop.load(Ordering::SeqCst) {
            // SAFETY: live event handle owned by `cap`.
            let _ = unsafe { WaitForSingleObject(cap.event.0, 10) };
            // SAFETY: same thread that opened `cap`.
            if let Err(e) = unsafe { drain(&cap, &mut sink) } {
                tracing::warn!(error = %e, "WASAPI process loopback stopped");
                ctl.fail(CaptureError::Other(format!(
                    "Computer audio stopped (Windows audio error {:#010x}).",
                    e.code().0 as u32
                )));
                break;
            }
        }
        // SAFETY: stop the started client before releasing it.
        unsafe {
            let _ = cap.client.Stop();
        }
    }
    if com_ok {
        // SAFETY: matches the successful CoInitializeEx.
        unsafe { CoUninitialize() };
    }
}

pub(super) fn start(
    target: &AudioCaptureTarget,
    sink: CaptureSink,
) -> Result<Box<dyn CaptureBackend>, CaptureError> {
    let self_pid = std::process::id();
    let (root, mode, self_excluded) = match target {
        AudioCaptureTarget::WholeSystemExcept { pids } => {
            // pids = [mumble, self] (target_for); exclude the first tree that
            // is not ourselves, then check whether we are inside it.
            let root = pids
                .iter()
                .copied()
                .find(|p| *p != self_pid && *p != 0)
                .unwrap_or(self_pid);
            let self_excluded = root == self_pid || in_tree(self_pid, root);
            (
                root,
                PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                self_excluded,
            )
        }
        AudioCaptureTarget::AppTrees { pids, exclude } => {
            // One shared window: only its program's process tree. The API
            // takes one tree; a window has one owning process.
            let Some(&root) = pids.first() else {
                return Err(CaptureError::Unsupported(
                    "This window's audio is not shared.".into(),
                ));
            };
            // Mumble started by the shared program would be captured too.
            if exclude
                .iter()
                .any(|&p| p != self_pid && p != 0 && in_tree(p, root))
            {
                return Err(CaptureError::Unsupported(
                    "This window's audio is not shared: its program also runs Mumble.".into(),
                ));
            }
            (
                root,
                PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                !in_tree(self_pid, root),
            )
        }
        AudioCaptureTarget::TestTone => {
            return Err(CaptureError::Other(
                "test tone is not a WASAPI target".into(),
            ));
        }
    };
    let include = mode == PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE;
    let ctl = sink.control();
    // Before the first push (CaptureControl contract).
    ctl.set_sample_rate(RATE);
    ctl.set_self_excluded(self_excluded);
    tracing::info!(
        root,
        include,
        self_excluded,
        "screen audio: WASAPI process loopback"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let thread = {
        let stop = stop.clone();
        let ctl = ctl.clone();
        std::thread::Builder::new()
            .name("mvid-wasapi-loopback".into())
            .spawn(move || capture_thread(root, mode, sink, ctl, stop, ready_tx))
            .map_err(|e| CaptureError::Other(format!("screen audio thread: {e}")))?
    };
    let backend = WinBackend {
        stop,
        thread: Some(thread),
    };
    match ready_rx.recv_timeout(Duration::from_secs(8)) {
        Ok(Ok(())) => Ok(Box::new(backend)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(CaptureError::Unsupported(NEEDS_WIN11.into())),
    }
}
