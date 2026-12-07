//! A safe handle on the Swimble host table and the services the engine uses.
//!
//! Host and service functions may be called from any thread and never block
//! on network or UI (Extension ABI v1, "THREADING"), and the host table and
//! service vtables are valid for the life of the process, so [`HostApi`] is
//! `Copy + Send + Sync`. A missing service, a vtable too small for a field or
//! a NULL function all read as [`SWIMBLE_UNSUPPORTED`]. After the plugin is
//! detached every call returns `SWIMBLE_DETACHED` (void calls do nothing),
//! which is harmless for anything still running.

use std::ffi::{CStr, c_void};
use std::fmt;
use std::mem::{offset_of, size_of};

use crate::ffi::*;

/// A non-OK `swimble_status_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostError(pub i32);

impl HostError {
    pub const UNSUPPORTED: HostError = HostError(SWIMBLE_UNSUPPORTED);
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.0 {
            SWIMBLE_UNSUPPORTED => "unsupported",
            SWIMBLE_DENIED => "denied",
            SWIMBLE_INVALID_ARG => "invalid argument",
            SWIMBLE_DETACHED => "detached",
            SWIMBLE_BUSY => "busy",
            SWIMBLE_NOT_FOUND => "not found",
            SWIMBLE_TIMEOUT => "timeout",
            SWIMBLE_RATE_LIMITED => "rate limited",
            SWIMBLE_TOO_LARGE => "too large",
            SWIMBLE_INTERNAL => "internal error",
            _ => "error",
        };
        write!(f, "{name} ({})", self.0)
    }
}

impl std::error::Error for HostError {}

pub type HostResult<T> = Result<T, HostError>;

fn check(status: i32) -> HostResult<()> {
    if status == SWIMBLE_OK {
        Ok(())
    } else {
        Err(HostError(status))
    }
}

/// The function `$field` of the vtable `$tbl` (an `Option<&$T>`), when the
/// table is large enough to hold it (`SWIMBLE_HAS`) and it is not NULL.
macro_rules! func {
    ($tbl:expr, $T:ty, $field:ident) => {
        $tbl.filter(|t| has_field(t.struct_size, offset_of!($T, $field), size_of::<usize>()))
            .and_then(|t| t.$field)
            .ok_or(HostError::UNSUPPORTED)
    };
}

/// The host table and the service vtables found at start.
#[derive(Clone, Copy)]
pub struct HostApi {
    raw: *const SwimbleHostV1,
    core: Option<&'static SwimbleCoreV1>,
    connections: Option<&'static SwimbleConnectionsV1>,
    ui: Option<&'static SwimbleUiV1>,
    /// The `swimble.ui` version get_service reported (0 when missing).
    ui_version: u32,
    settings: Option<&'static SwimbleSettingsV1>,
    prompts: Option<&'static SwimblePromptsV1>,
    notify: Option<&'static SwimbleNotifyV1>,
    storage: Option<&'static SwimbleStorageV1>,
    permissions: Option<&'static SwimblePermissionsV1>,
    video: Option<&'static SwimbleVideoV1>,
    capture: Option<&'static SwimbleCaptureV1>,
}

// SAFETY: the host table and the vtables are static for the life of the
// process and every host function may be called from any thread.
unsafe impl Send for HostApi {}
unsafe impl Sync for HostApi {}

impl fmt::Debug for HostApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostApi").field("raw", &self.raw).finish()
    }
}

/// Why a host table was refused.
pub fn check_host_table(raw: *const c_void) -> Result<(), &'static str> {
    if raw.is_null() {
        return Err("no host table");
    }
    // SAFETY: the plugin passes the table it got in swimble_plugin_attach,
    // which it validated the same way; reading the fixed header is fine.
    let h = unsafe { &*raw.cast::<SwimbleHostV1>() };
    if h.abi >> 16 != SWIMBLE_EXT_ABI_MAJOR {
        return Err("Swimble Extension ABI major mismatch");
    }
    if (h.struct_size as usize) < size_of::<SwimbleHostV1>() {
        return Err("host table too small");
    }
    if h.get_service.is_none() || h.release.is_none() {
        return Err("host table without get_service/release");
    }
    Ok(())
}

impl HostApi {
    /// Look up the services on `raw` (`SwimbleHostV1`).
    ///
    /// # Safety
    /// `raw` must be the host table Swimble passed to the plugin's attach
    /// (valid for the life of the process) and pass [`check_host_table`].
    pub unsafe fn new(raw: *const c_void) -> Self {
        let raw = raw.cast::<SwimbleHostV1>();
        // SAFETY: see the function docs.
        let h = unsafe { &*raw };
        let get = h.get_service;
        let service_v = |name: &CStr| -> (*const c_void, u32) {
            let Some(get) = get else {
                return (std::ptr::null(), 0);
            };
            let mut vt: *const c_void = std::ptr::null();
            let mut ver = 0u32;
            // SAFETY: host contract; `name` is NUL-terminated.
            let st = unsafe {
                get(
                    raw.cast(),
                    name.as_ptr(),
                    SWIMBLE_SERVICE_VERSION_1,
                    &mut vt,
                    &mut ver,
                )
            };
            if st == SWIMBLE_OK && !vt.is_null() {
                (vt, ver)
            } else {
                (std::ptr::null(), 0)
            }
        };
        let service = |name: &CStr| service_v(name).0;
        let (ui, ui_version) = service_v(SWIMBLE_SERVICE_UI);
        // SAFETY: a vtable returned by get_service is static, starts with
        // struct_size and has the layout of the named service.
        unsafe fn tbl<T>(p: *const c_void) -> Option<&'static T> {
            unsafe { p.cast::<T>().as_ref() }
        }
        // SAFETY: see `tbl`.
        unsafe {
            Self {
                raw,
                core: tbl(service(SWIMBLE_SERVICE_CORE)),
                connections: tbl(service(SWIMBLE_SERVICE_CONNECTIONS)),
                ui: tbl(ui),
                ui_version,
                settings: tbl(service(SWIMBLE_SERVICE_SETTINGS)),
                prompts: tbl(service(SWIMBLE_SERVICE_PROMPTS)),
                notify: tbl(service(SWIMBLE_SERVICE_NOTIFY)),
                storage: tbl(service(SWIMBLE_SERVICE_STORAGE)),
                permissions: tbl(service(SWIMBLE_SERVICE_PERMISSIONS)),
                video: tbl(service(SWIMBLE_SERVICE_VIDEO)),
                capture: tbl(service(SWIMBLE_SERVICE_CAPTURE)),
            }
        }
    }

    fn h(&self) -> Host {
        self.raw.cast()
    }

    fn table(&self) -> &SwimbleHostV1 {
        // SAFETY: valid for the life of the process (see `new`).
        unsafe { &*self.raw }
    }

    /// Copy a buffer the host filled and hand it back.
    fn take(&self, mut buf: SwimbleBuf) -> Vec<u8> {
        let out = if buf.ptr.is_null() || buf.len == 0 {
            Vec::new()
        } else {
            // SAFETY: on SWIMBLE_OK the host filled ptr/len.
            unsafe { std::slice::from_raw_parts(buf.ptr, buf.len) }.to_vec()
        };
        if let Some(release) = self.table().release {
            // SAFETY: we own the buffer; released exactly once.
            unsafe { release(self.h(), &mut buf) };
        }
        out
    }

    fn take_string(&self, buf: SwimbleBuf) -> String {
        String::from_utf8_lossy(&self.take(buf)).into_owned()
    }

    /// Write a line to Swimble's plugin log.
    pub fn log(&self, level: i32, msg: &str) {
        if let Some(log) = self.table().log {
            // SAFETY: host contract; `msg` is borrowed for the call.
            unsafe { log(self.h(), level, SwimbleStr::new(msg)) };
        }
    }

    /// Currently granted capabilities (`swimble.permissions` `query`, else
    /// the snapshot taken at attach).
    pub fn granted_caps(&self) -> u64 {
        if let Ok(query) = func!(self.permissions, SwimblePermissionsV1, query) {
            let mut caps = 0u64;
            // SAFETY: host contract.
            if unsafe { query(self.h(), &mut caps) } == SWIMBLE_OK {
                return caps;
            }
        }
        self.table().granted_caps
    }

    pub fn has_caps(&self, caps: u64) -> bool {
        self.granted_caps() & caps == caps
    }

    /// `swimble.core` `get_info` (JSON).
    pub fn info(&self) -> HostResult<String> {
        let f = func!(self.core, SwimbleCoreV1, get_info)?;
        let mut buf = SwimbleBuf::ZERO;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), &mut buf) })?;
        Ok(self.take_string(buf))
    }

    /// The connection the plugin is bound to.
    pub fn bound_connection(&self) -> HostResult<i32> {
        let f = func!(self.connections, SwimbleConnectionsV1, get_bound)?;
        let mut conn = -1;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), &mut conn) })?;
        Ok(conn)
    }

    // ---------------------------------------------------------------- ui

    /// The `swimble.ui` version the host offers (0 when missing). The
    /// engine requests version 1; version-2 sui features are used only when
    /// this is at least 2.
    pub fn ui_version(&self) -> u32 {
        self.ui_version
    }

    /// Whether the host's `swimble.ui` is version 2 or later.
    pub fn ui_v2(&self) -> bool {
        self.ui_version >= 2
    }

    pub fn set_tree(&self, slot: &str, json: &str) -> HostResult<()> {
        let f = func!(self.ui, SwimbleUiV1, set_tree)?;
        // SAFETY: host contract; strings borrowed for the call.
        check(unsafe { f(self.h(), SwimbleStr::new(slot), SwimbleStr::new(json)) })
    }

    pub fn clear_tree(&self, slot: &str) -> HostResult<()> {
        let f = func!(self.ui, SwimbleUiV1, clear_tree)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(slot)) })
    }

    pub fn open_window(&self, id: &str, options: &str) -> HostResult<()> {
        let f = func!(self.ui, SwimbleUiV1, open_window)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(id), SwimbleStr::new(options)) })
    }

    pub fn close_window(&self, id: &str) -> HostResult<()> {
        let f = func!(self.ui, SwimbleUiV1, close_window)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(id)) })
    }

    // ---------------------------------------------------------- settings

    /// JSON value of `key`.
    pub fn settings_get(&self, key: &str) -> HostResult<String> {
        let f = func!(self.settings, SwimbleSettingsV1, get)?;
        let mut buf = SwimbleBuf::ZERO;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(key), &mut buf) })?;
        Ok(self.take_string(buf))
    }

    pub fn settings_set(&self, key: &str, json_value: &str) -> HostResult<()> {
        let f = func!(self.settings, SwimbleSettingsV1, set)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(key), SwimbleStr::new(json_value)) })
    }

    /// A secret; `None` when absent.
    pub fn get_secret(&self, key: &str) -> HostResult<Option<String>> {
        let f = func!(self.settings, SwimbleSettingsV1, get_secret)?;
        let mut buf = SwimbleBuf::ZERO;
        // SAFETY: host contract.
        match unsafe { f(self.h(), SwimbleStr::new(key), &mut buf) } {
            SWIMBLE_OK => Ok(Some(self.take_string(buf))),
            SWIMBLE_NOT_FOUND => Ok(None),
            e => Err(HostError(e)),
        }
    }

    /// Store a secret; an empty value deletes it.
    pub fn set_secret(&self, key: &str, value: &str) -> HostResult<()> {
        let f = func!(self.settings, SwimbleSettingsV1, set_secret)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(key), SwimbleStr::new(value)) })
    }

    // ----------------------------------------------------------- storage

    /// Bytes under `key`; `None` when absent.
    pub fn kv_get(&self, key: &str) -> HostResult<Option<Vec<u8>>> {
        let f = func!(self.storage, SwimbleStorageV1, kv_get)?;
        let mut buf = SwimbleBuf::ZERO;
        // SAFETY: host contract.
        match unsafe { f(self.h(), SwimbleStr::new(key), &mut buf) } {
            SWIMBLE_OK => Ok(Some(self.take(buf))),
            SWIMBLE_NOT_FOUND => Ok(None),
            e => Err(HostError(e)),
        }
    }

    pub fn kv_set(&self, key: &str, value: &[u8]) -> HostResult<()> {
        let f = func!(self.storage, SwimbleStorageV1, kv_set)?;
        // SAFETY: host contract; `value` borrowed for the call.
        check(unsafe { f(self.h(), SwimbleStr::new(key), value.as_ptr(), value.len()) })
    }

    // ----------------------------------------------------- prompts/notify

    /// Show a prompt; the answer comes as SWIMBLE_EV_PROMPT_RESULT.
    pub fn prompt_show(&self, json: &str) -> HostResult<u64> {
        let f = func!(self.prompts, SwimblePromptsV1, show)?;
        let mut req = 0u64;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(json), &mut req) })?;
        Ok(req)
    }

    pub fn prompt_cancel(&self, request: u64) -> HostResult<()> {
        let f = func!(self.prompts, SwimblePromptsV1, cancel)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), request) })
    }

    pub fn notify(&self, json: &str) -> HostResult<()> {
        let f = func!(self.notify, SwimbleNotifyV1, post)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(json)) })
    }

    // ------------------------------------------------------------- video

    pub fn create_surface(&self, conn: i32, json: &str) -> HostResult<u64> {
        let f = func!(self.video, SwimbleVideoV1, create_surface)?;
        let mut id = 0u64;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), conn, SwimbleStr::new(json), &mut id) })?;
        Ok(id)
    }

    pub fn update_surface(&self, surface: u64, json: &str) -> HostResult<()> {
        let f = func!(self.video, SwimbleVideoV1, update_surface)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), surface, SwimbleStr::new(json)) })
    }

    pub fn end_surface(&self, surface: u64) -> HostResult<()> {
        let f = func!(self.video, SwimbleVideoV1, end_surface)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), surface) })
    }

    /// Push I420 planes (copied by the host before it returns).
    #[allow(clippy::too_many_arguments)]
    pub fn push_i420(
        &self,
        surface: u64,
        planes: (&[u8], &[u8], &[u8]),
        strides: (u32, u32, u32),
        width: u32,
        height: u32,
        pts_us: i64,
    ) -> HostResult<()> {
        let f = func!(self.video, SwimbleVideoV1, push_i420)?;
        let s = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
        // SAFETY: host contract; the planes are borrowed for the call and
        // cover `stride * rows` bytes each (libwebrtc's I420 layout).
        check(unsafe {
            f(
                self.h(),
                surface,
                planes.0.as_ptr(),
                planes.1.as_ptr(),
                planes.2.as_ptr(),
                s(strides.0),
                s(strides.1),
                s(strides.2),
                width,
                height,
                0,
                pts_us,
            )
        })
    }

    /// Push a CVPixelBufferRef (macOS; the host retains what it needs).
    // The pointer is opaque here (never dereferenced): the host retains it.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn push_pixel_buffer(
        &self,
        surface: u64,
        pixel_buffer: *mut c_void,
        pts_us: i64,
    ) -> HostResult<()> {
        let f = func!(self.video, SwimbleVideoV1, push_pixel_buffer)?;
        // SAFETY: host contract; the caller keeps its own reference.
        check(unsafe { f(self.h(), surface, pixel_buffer, pts_us, 0) })
    }

    // ----------------------------------------------------------- capture

    /// Show or hide the "mvid: sharing [Stop]" chip for our own capture.
    pub fn declare_capture_active(&self, json: &str, active: bool) -> HostResult<()> {
        let f = func!(self.capture, SwimbleCaptureV1, declare_capture_active)?;
        // SAFETY: host contract.
        check(unsafe { f(self.h(), SwimbleStr::new(json), active) })
    }
}
