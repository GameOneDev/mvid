//! Raw bindings to the Swimble Extension ABI v1
//! (`vendor/swimble/swimble_plugin.h`), the parts the engine uses.
//!
//! Hand-written `#[repr(C)]` mirrors, like `mvid-plugin`'s `ffi_swimble.rs`
//! (which only covers what the plugin itself touches): the host table and
//! events, plus the service vtables `swimble.core`, `swimble.connections`,
//! `swimble.ui`, `swimble.settings`, `swimble.prompts`, `swimble.notify`,
//! `swimble.storage`, `swimble.permissions`, `swimble.video` and
//! `swimble.capture`. Every vtable is mirrored completely (field order is
//! what matters), even where the engine calls only some functions.
//!
//! The test compiles a C program against the vendored header and compares
//! every size, offset and constant (skipped with a notice when no C compiler
//! is available).
//!
//! `SWIMBLE_CALL` is `__cdecl` with MSVC and empty elsewhere, i.e. Rust's
//! `extern "C"`. Function pointers are `Option<..>` so a NULL from the host is
//! representable.

#![allow(non_camel_case_types)]

use std::ffi::{CStr, c_char, c_void};

pub type swimble_status_t = i32;
pub type Host = *const c_void;

pub const SWIMBLE_EXT_ABI_MAJOR: u32 = 1;
pub const SWIMBLE_EXT_ABI_MINOR: u32 = 0;
pub const SWIMBLE_EXT_ABI_VERSION: u32 = (SWIMBLE_EXT_ABI_MAJOR << 16) | SWIMBLE_EXT_ABI_MINOR;

pub const SWIMBLE_OK: swimble_status_t = 0;
pub const SWIMBLE_UNSUPPORTED: swimble_status_t = -1;
pub const SWIMBLE_DENIED: swimble_status_t = -2;
pub const SWIMBLE_INVALID_ARG: swimble_status_t = -3;
pub const SWIMBLE_DETACHED: swimble_status_t = -4;
pub const SWIMBLE_BUSY: swimble_status_t = -5;
pub const SWIMBLE_NOT_FOUND: swimble_status_t = -6;
pub const SWIMBLE_TIMEOUT: swimble_status_t = -7;
pub const SWIMBLE_RATE_LIMITED: swimble_status_t = -8;
pub const SWIMBLE_TOO_LARGE: swimble_status_t = -9;
pub const SWIMBLE_INTERNAL: swimble_status_t = -10;

pub const SWIMBLE_CAP_UI: u64 = 1 << 0;
pub const SWIMBLE_CAP_STORAGE: u64 = 1 << 1;
pub const SWIMBLE_CAP_SECRETS: u64 = 1 << 2;
pub const SWIMBLE_CAP_NOTIFY: u64 = 1 << 3;
pub const SWIMBLE_CAP_PROMPTS: u64 = 1 << 4;
pub const SWIMBLE_CAP_VIDEO: u64 = 1 << 12;
pub const SWIMBLE_CAP_CAPTURE_SCREEN: u64 = 1 << 13;
pub const SWIMBLE_CAP_CAPTURE_CAMERA: u64 = 1 << 14;
pub const SWIMBLE_CAP_CAPTURE_AUDIO: u64 = 1 << 15;

pub const SWIMBLE_LOG_ERROR: i32 = 0;
pub const SWIMBLE_LOG_WARN: i32 = 1;
pub const SWIMBLE_LOG_INFO: i32 = 2;
pub const SWIMBLE_LOG_DEBUG: i32 = 3;

pub const SWIMBLE_EV_UI: u32 = 1;
pub const SWIMBLE_EV_PROMPT_RESULT: u32 = 2;
pub const SWIMBLE_EV_SURFACE_VISIBILITY: u32 = 3;
pub const SWIMBLE_EV_FOCUSED_CONNECTION: u32 = 4;
pub const SWIMBLE_EV_BINDING_CHANGED: u32 = 5;
pub const SWIMBLE_EV_CAPTURE_ENDED: u32 = 7;
pub const SWIMBLE_EV_PERMISSION: u32 = 8;
pub const SWIMBLE_EV_SETTINGS_CHANGED: u32 = 9;
pub const SWIMBLE_EV_CONNECTION_STATE: u32 = 18;

pub const SWIMBLE_CONN_CONNECTED: i64 = 1;
pub const SWIMBLE_CONN_SYNCHRONIZED: i64 = 2;
pub const SWIMBLE_CONN_DISCONNECTED: i64 = 3;

pub const SWIMBLE_SERVICE_CORE: &CStr = c"swimble.core";
pub const SWIMBLE_SERVICE_CONNECTIONS: &CStr = c"swimble.connections";
pub const SWIMBLE_SERVICE_UI: &CStr = c"swimble.ui";
pub const SWIMBLE_SERVICE_SETTINGS: &CStr = c"swimble.settings";
pub const SWIMBLE_SERVICE_PROMPTS: &CStr = c"swimble.prompts";
pub const SWIMBLE_SERVICE_NOTIFY: &CStr = c"swimble.notify";
pub const SWIMBLE_SERVICE_STORAGE: &CStr = c"swimble.storage";
pub const SWIMBLE_SERVICE_PERMISSIONS: &CStr = c"swimble.permissions";
pub const SWIMBLE_SERVICE_VIDEO: &CStr = c"swimble.video";
pub const SWIMBLE_SERVICE_CAPTURE: &CStr = c"swimble.capture";
/// Every service the engine uses is at version 1, except `swimble.ui`
/// ([`SWIMBLE_SERVICE_UI_VERSION`]). The engine always requests version 1.
pub const SWIMBLE_SERVICE_VERSION_1: u32 = 1;
/// `SWIMBLE_SERVICE_UI_VERSION`: version 2 keeps the v1 vtable and adds sui
/// fields (native video player, filled/clickable badges) and the
/// `"presentation"` window option.
pub const SWIMBLE_SERVICE_UI_VERSION: u32 = 2;

/// `SwimbleStr`: borrowed UTF-8, not necessarily NUL-terminated.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SwimbleStr {
    pub ptr: *const c_char,
    pub len: usize,
}

impl SwimbleStr {
    /// Borrow `s` for one call.
    pub fn new(s: &str) -> Self {
        Self {
            ptr: s.as_ptr().cast(),
            len: s.len(),
        }
    }

    /// The bytes, if any.
    ///
    /// # Safety
    /// `ptr` must point to `len` readable bytes (or `len == 0`).
    pub unsafe fn as_bytes<'a>(&self) -> &'a [u8] {
        if self.ptr.is_null() || self.len == 0 {
            &[]
        } else {
            // SAFETY: see the function docs.
            unsafe { std::slice::from_raw_parts(self.ptr.cast(), self.len) }
        }
    }
}

/// `SwimbleBuf`: host-allocated output, returned with `host->release`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SwimbleBuf {
    pub ptr: *const u8,
    pub len: usize,
    pub token: u64,
}

impl SwimbleBuf {
    pub const ZERO: Self = Self {
        ptr: std::ptr::null(),
        len: 0,
        token: 0,
    };
}

/// `SwimbleEvent`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SwimbleEvent {
    pub struct_size: u32,
    pub kind: u32,
    pub connection: i32,
    pub reserved: u32,
    pub id: u64,
    pub value: i64,
    pub json: SwimbleStr,
    pub data: *const c_void,
    pub data_len: usize,
}

pub type GetServiceFn = unsafe extern "C" fn(
    host: Host,
    name: *const c_char,
    min_version: u32,
    out_vtable: *mut *const c_void,
    out_version: *mut u32,
) -> swimble_status_t;
pub type ReleaseFn = unsafe extern "C" fn(host: Host, buf: *mut SwimbleBuf);
pub type LogFn = unsafe extern "C" fn(host: Host, level: i32, message: SwimbleStr);

/// `SwimbleHostV1`.
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleHostV1 {
    pub struct_size: u32,
    pub abi: u32,
    pub host_version: u32,
    pub plugin_id: u32,
    pub granted_caps: u64,
    pub get_service: Option<GetServiceFn>,
    pub release: Option<ReleaseFn>,
    pub log: Option<LogFn>,
}

type BufOut = unsafe extern "C" fn(host: Host, out: *mut SwimbleBuf) -> swimble_status_t;
type StrIn = unsafe extern "C" fn(host: Host, s: SwimbleStr) -> swimble_status_t;
type StrStrIn = unsafe extern "C" fn(host: Host, a: SwimbleStr, b: SwimbleStr) -> swimble_status_t;
type StrBufOut =
    unsafe extern "C" fn(host: Host, s: SwimbleStr, out: *mut SwimbleBuf) -> swimble_status_t;

/// `SwimbleCoreV1` (`swimble.core`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleCoreV1 {
    pub struct_size: u32,
    pub get_info: Option<BufOut>,
    pub open_url: Option<StrIn>,
}

/// `SwimbleConnectionsV1` (`swimble.connections`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleConnectionsV1 {
    pub struct_size: u32,
    pub get_bound: Option<unsafe extern "C" fn(host: Host, out: *mut i32) -> swimble_status_t>,
    pub get_focused: Option<unsafe extern "C" fn(host: Host, out: *mut i32) -> swimble_status_t>,
    pub list: Option<BufOut>,
    pub title: Option<
        unsafe extern "C" fn(host: Host, conn: i32, out: *mut SwimbleBuf) -> swimble_status_t,
    >,
    pub request_bind: Option<unsafe extern "C" fn(host: Host, conn: i32) -> swimble_status_t>,
    pub get_user: Option<
        unsafe extern "C" fn(
            host: Host,
            conn: i32,
            session: u32,
            out: *mut SwimbleBuf,
        ) -> swimble_status_t,
    >,
    pub get_channel: Option<
        unsafe extern "C" fn(
            host: Host,
            conn: i32,
            channel: i32,
            out: *mut SwimbleBuf,
        ) -> swimble_status_t,
    >,
}

/// `SwimbleUiV1` (`swimble.ui`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleUiV1 {
    pub struct_size: u32,
    pub set_tree: Option<StrStrIn>,
    pub patch_tree: Option<StrStrIn>,
    pub clear_tree: Option<StrIn>,
    pub open_window: Option<StrStrIn>,
    pub close_window: Option<StrIn>,
}

/// `SwimbleSettingsV1` (`swimble.settings`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleSettingsV1 {
    pub struct_size: u32,
    pub register_schema: Option<StrIn>,
    pub get: Option<StrBufOut>,
    pub set: Option<StrStrIn>,
    pub get_secret: Option<StrBufOut>,
    pub set_secret: Option<StrStrIn>,
}

/// `SwimblePromptsV1` (`swimble.prompts`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimblePromptsV1 {
    pub struct_size: u32,
    pub show: Option<
        unsafe extern "C" fn(host: Host, json: SwimbleStr, out: *mut u64) -> swimble_status_t,
    >,
    pub cancel: Option<unsafe extern "C" fn(host: Host, request: u64) -> swimble_status_t>,
}

/// `SwimbleNotifyV1` (`swimble.notify`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleNotifyV1 {
    pub struct_size: u32,
    pub post: Option<StrIn>,
    pub withdraw: Option<StrIn>,
}

/// `SwimbleStorageV1` (`swimble.storage`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleStorageV1 {
    pub struct_size: u32,
    pub kv_get: Option<StrBufOut>,
    pub kv_set: Option<
        unsafe extern "C" fn(
            host: Host,
            key: SwimbleStr,
            value: *const u8,
            len: usize,
        ) -> swimble_status_t,
    >,
    pub kv_delete: Option<StrIn>,
    pub kv_list: Option<StrBufOut>,
}

/// `SwimblePermissionsV1` (`swimble.permissions`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimblePermissionsV1 {
    pub struct_size: u32,
    pub query: Option<unsafe extern "C" fn(host: Host, out: *mut u64) -> swimble_status_t>,
    pub request: Option<
        unsafe extern "C" fn(
            host: Host,
            caps: u64,
            reason: SwimbleStr,
            out: *mut u64,
        ) -> swimble_status_t,
    >,
}

/// `swimble.video` `push_i420`.
pub type PushI420Fn = unsafe extern "C" fn(
    host: Host,
    surface: u64,
    y: *const u8,
    u: *const u8,
    v: *const u8,
    stride_y: i32,
    stride_u: i32,
    stride_v: i32,
    width: u32,
    height: u32,
    rotation: u32,
    pts_us: i64,
) -> swimble_status_t;

/// `SwimbleVideoV1` (`swimble.video`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleVideoV1 {
    pub struct_size: u32,
    pub create_surface: Option<
        unsafe extern "C" fn(
            host: Host,
            conn: i32,
            json: SwimbleStr,
            out: *mut u64,
        ) -> swimble_status_t,
    >,
    pub push_pixel_buffer: Option<
        unsafe extern "C" fn(
            host: Host,
            surface: u64,
            cvpixelbuffer: *mut c_void,
            pts_us: i64,
            flags: u32,
        ) -> swimble_status_t,
    >,
    pub push_i420: Option<PushI420Fn>,
    pub update_surface: Option<
        unsafe extern "C" fn(host: Host, surface: u64, json: SwimbleStr) -> swimble_status_t,
    >,
    pub end_surface: Option<unsafe extern "C" fn(host: Host, surface: u64) -> swimble_status_t>,
}

/// `SwimbleCaptureSinkV1` (only for the layout of `start`; unused).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleCaptureSinkV1 {
    pub struct_size: u32,
    pub user_data: *mut c_void,
    pub on_video_frame:
        Option<unsafe extern "C" fn(user_data: *mut c_void, pb: *mut c_void, pts: i64, flags: u32)>,
    pub on_audio: Option<
        unsafe extern "C" fn(
            user_data: *mut c_void,
            pcm: *const f32,
            frames: usize,
            channels: u32,
            rate: u32,
            pts: i64,
        ),
    >,
    pub on_ended: Option<unsafe extern "C" fn(user_data: *mut c_void, status: swimble_status_t)>,
}

/// `SwimbleCaptureV1` (`swimble.capture`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleCaptureV1 {
    pub struct_size: u32,
    pub start: Option<
        unsafe extern "C" fn(
            host: Host,
            json: SwimbleStr,
            sink: *const SwimbleCaptureSinkV1,
            out: *mut u64,
        ) -> swimble_status_t,
    >,
    pub stop: Option<unsafe extern "C" fn(host: Host, stream: u64) -> swimble_status_t>,
    pub list_devices: Option<BufOut>,
    pub declare_capture_active: Option<
        unsafe extern "C" fn(host: Host, json: SwimbleStr, active: bool) -> swimble_status_t,
    >,
}

/// `SWIMBLE_HAS(tbl, field)` for a table whose `struct_size` is `size`.
pub const fn has_field(size: u32, offset: usize, len: usize) -> bool {
    size as usize >= offset + len
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::mem::{offset_of, size_of};
    use std::path::Path;
    use std::process::Command;

    const C_PROGRAM: &str = r##"
#include <stdio.h>
#include "swimble_plugin.h"
#define S(T) printf(#T " %zu\n", sizeof(T));
#define O(T, f) printf(#T "." #f " %zu\n", offsetof(T, f));
#define C(c) printf("#" #c " %lld\n", (long long) (c));
#define Q(c) printf("$" #c " %s\n", c);
int main(void) {
    S(SwimbleStr) O(SwimbleStr, ptr) O(SwimbleStr, len)
    S(SwimbleBuf) O(SwimbleBuf, ptr) O(SwimbleBuf, len) O(SwimbleBuf, token)
    S(SwimbleEvent) O(SwimbleEvent, struct_size) O(SwimbleEvent, kind) O(SwimbleEvent, connection)
    O(SwimbleEvent, reserved) O(SwimbleEvent, id) O(SwimbleEvent, value) O(SwimbleEvent, json)
    O(SwimbleEvent, data) O(SwimbleEvent, data_len)
    S(SwimbleHostV1) O(SwimbleHostV1, struct_size) O(SwimbleHostV1, abi)
    O(SwimbleHostV1, host_version) O(SwimbleHostV1, plugin_id) O(SwimbleHostV1, granted_caps)
    O(SwimbleHostV1, get_service) O(SwimbleHostV1, release) O(SwimbleHostV1, log)
    S(SwimbleCoreV1) O(SwimbleCoreV1, get_info) O(SwimbleCoreV1, open_url)
    S(SwimbleConnectionsV1) O(SwimbleConnectionsV1, get_bound) O(SwimbleConnectionsV1, get_focused)
    O(SwimbleConnectionsV1, list) O(SwimbleConnectionsV1, title) O(SwimbleConnectionsV1, request_bind)
    O(SwimbleConnectionsV1, get_user) O(SwimbleConnectionsV1, get_channel)
    S(SwimbleUiV1) O(SwimbleUiV1, set_tree) O(SwimbleUiV1, patch_tree)
    O(SwimbleUiV1, clear_tree) O(SwimbleUiV1, open_window) O(SwimbleUiV1, close_window)
    S(SwimbleSettingsV1) O(SwimbleSettingsV1, register_schema) O(SwimbleSettingsV1, get)
    O(SwimbleSettingsV1, set) O(SwimbleSettingsV1, get_secret) O(SwimbleSettingsV1, set_secret)
    S(SwimblePromptsV1) O(SwimblePromptsV1, show) O(SwimblePromptsV1, cancel)
    S(SwimbleNotifyV1) O(SwimbleNotifyV1, post) O(SwimbleNotifyV1, withdraw)
    S(SwimbleStorageV1) O(SwimbleStorageV1, kv_get) O(SwimbleStorageV1, kv_set)
    O(SwimbleStorageV1, kv_delete) O(SwimbleStorageV1, kv_list)
    S(SwimblePermissionsV1) O(SwimblePermissionsV1, query) O(SwimblePermissionsV1, request)
    S(SwimbleVideoV1) O(SwimbleVideoV1, create_surface) O(SwimbleVideoV1, push_pixel_buffer)
    O(SwimbleVideoV1, push_i420) O(SwimbleVideoV1, update_surface) O(SwimbleVideoV1, end_surface)
    S(SwimbleCaptureSinkV1) O(SwimbleCaptureSinkV1, user_data) O(SwimbleCaptureSinkV1, on_video_frame)
    O(SwimbleCaptureSinkV1, on_audio) O(SwimbleCaptureSinkV1, on_ended)
    S(SwimbleCaptureV1) O(SwimbleCaptureV1, start) O(SwimbleCaptureV1, stop)
    O(SwimbleCaptureV1, list_devices) O(SwimbleCaptureV1, declare_capture_active)
    C(SWIMBLE_EXT_ABI_VERSION)
    C(SWIMBLE_OK) C(SWIMBLE_UNSUPPORTED) C(SWIMBLE_DENIED) C(SWIMBLE_INVALID_ARG)
    C(SWIMBLE_DETACHED) C(SWIMBLE_BUSY) C(SWIMBLE_NOT_FOUND) C(SWIMBLE_TIMEOUT)
    C(SWIMBLE_RATE_LIMITED) C(SWIMBLE_TOO_LARGE) C(SWIMBLE_INTERNAL)
    C(SWIMBLE_CAP_UI) C(SWIMBLE_CAP_STORAGE) C(SWIMBLE_CAP_SECRETS) C(SWIMBLE_CAP_NOTIFY)
    C(SWIMBLE_CAP_PROMPTS) C(SWIMBLE_CAP_VIDEO) C(SWIMBLE_CAP_CAPTURE_SCREEN)
    C(SWIMBLE_CAP_CAPTURE_CAMERA) C(SWIMBLE_CAP_CAPTURE_AUDIO)
    C(SWIMBLE_LOG_ERROR) C(SWIMBLE_LOG_WARN) C(SWIMBLE_LOG_INFO) C(SWIMBLE_LOG_DEBUG)
    C(SWIMBLE_EV_UI) C(SWIMBLE_EV_PROMPT_RESULT) C(SWIMBLE_EV_SURFACE_VISIBILITY)
    C(SWIMBLE_EV_FOCUSED_CONNECTION) C(SWIMBLE_EV_BINDING_CHANGED) C(SWIMBLE_EV_CAPTURE_ENDED) C(SWIMBLE_EV_PERMISSION)
    C(SWIMBLE_EV_SETTINGS_CHANGED) C(SWIMBLE_EV_CONNECTION_STATE)
    C(SWIMBLE_CONN_CONNECTED) C(SWIMBLE_CONN_SYNCHRONIZED) C(SWIMBLE_CONN_DISCONNECTED)
    C(SWIMBLE_SERVICE_CORE_VERSION) C(SWIMBLE_SERVICE_CONNECTIONS_VERSION)
    C(SWIMBLE_SERVICE_UI_VERSION) C(SWIMBLE_SERVICE_SETTINGS_VERSION)
    C(SWIMBLE_SERVICE_PROMPTS_VERSION) C(SWIMBLE_SERVICE_NOTIFY_VERSION)
    C(SWIMBLE_SERVICE_STORAGE_VERSION) C(SWIMBLE_SERVICE_PERMISSIONS_VERSION)
    C(SWIMBLE_SERVICE_VIDEO_VERSION) C(SWIMBLE_SERVICE_CAPTURE_VERSION)
    Q(SWIMBLE_SERVICE_CORE) Q(SWIMBLE_SERVICE_CONNECTIONS) Q(SWIMBLE_SERVICE_UI)
    Q(SWIMBLE_SERVICE_SETTINGS) Q(SWIMBLE_SERVICE_PROMPTS) Q(SWIMBLE_SERVICE_NOTIFY)
    Q(SWIMBLE_SERVICE_STORAGE) Q(SWIMBLE_SERVICE_PERMISSIONS) Q(SWIMBLE_SERVICE_VIDEO)
    Q(SWIMBLE_SERVICE_CAPTURE)
    return 0;
}
"##;

    fn c_layout() -> Option<(BTreeMap<String, i64>, BTreeMap<String, String>)> {
        let dir =
            std::env::temp_dir().join(format!("mvid-engine-swimble-layout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("layout.c");
        let exe = dir.join("layout");
        std::fs::write(&src, C_PROGRAM).unwrap();
        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
        let header_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/swimble");
        let status = Command::new(&cc)
            .args(["-std=c11", "-Wall", "-I"])
            .arg(header_dir)
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .status();
        let Ok(status) = status else {
            eprintln!("note: no C compiler ({cc}); skipping the swimble_plugin.h layout check");
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        };
        assert!(status.success(), "compiling the layout program failed");
        let out = Command::new(&exe).output().expect("run layout program");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success());
        let mut nums = BTreeMap::new();
        let mut strs = BTreeMap::new();
        for l in String::from_utf8(out.stdout).unwrap().lines() {
            let Some((k, v)) = l.rsplit_once(' ') else {
                continue;
            };
            if let Some(name) = k.strip_prefix('$') {
                strs.insert(name.to_owned(), v.to_owned());
            } else {
                nums.insert(k.to_owned(), v.parse().unwrap());
            }
        }
        Some((nums, strs))
    }

    #[test]
    fn layout_matches_the_vendored_header() {
        let Some((c, c_strings)) = c_layout() else {
            return;
        };
        let u = |n: usize| n as i64;
        macro_rules! layout {
            ($($t:ident { $($f:ident),* })*) => {{
                let mut m = BTreeMap::<String, i64>::new();
                $(
                    m.insert(stringify!($t).into(), u(size_of::<$t>()));
                    $( m.insert(concat!(stringify!($t), ".", stringify!($f)).into(), u(offset_of!($t, $f))); )*
                )*
                m
            }};
        }
        let mut rust = layout! {
            SwimbleStr { ptr, len }
            SwimbleBuf { ptr, len, token }
            SwimbleEvent { struct_size, kind, connection, reserved, id, value, json, data, data_len }
            SwimbleHostV1 { struct_size, abi, host_version, plugin_id, granted_caps, get_service, release, log }
            SwimbleCoreV1 { get_info, open_url }
            SwimbleConnectionsV1 { get_bound, get_focused, list, title, request_bind, get_user, get_channel }
            SwimbleUiV1 { set_tree, patch_tree, clear_tree, open_window, close_window }
            SwimbleSettingsV1 { register_schema, get, set, get_secret, set_secret }
            SwimblePromptsV1 { show, cancel }
            SwimbleNotifyV1 { post, withdraw }
            SwimbleStorageV1 { kv_get, kv_set, kv_delete, kv_list }
            SwimblePermissionsV1 { query, request }
            SwimbleVideoV1 { create_surface, push_pixel_buffer, push_i420, update_surface, end_surface }
            SwimbleCaptureSinkV1 { user_data, on_video_frame, on_audio, on_ended }
            SwimbleCaptureV1 { start, stop, list_devices, declare_capture_active }
        };
        let v1 = i64::from(SWIMBLE_SERVICE_VERSION_1);
        let consts: Vec<(&str, i64)> = vec![
            ("SWIMBLE_EXT_ABI_VERSION", SWIMBLE_EXT_ABI_VERSION.into()),
            ("SWIMBLE_OK", SWIMBLE_OK.into()),
            ("SWIMBLE_UNSUPPORTED", SWIMBLE_UNSUPPORTED.into()),
            ("SWIMBLE_DENIED", SWIMBLE_DENIED.into()),
            ("SWIMBLE_INVALID_ARG", SWIMBLE_INVALID_ARG.into()),
            ("SWIMBLE_DETACHED", SWIMBLE_DETACHED.into()),
            ("SWIMBLE_BUSY", SWIMBLE_BUSY.into()),
            ("SWIMBLE_NOT_FOUND", SWIMBLE_NOT_FOUND.into()),
            ("SWIMBLE_TIMEOUT", SWIMBLE_TIMEOUT.into()),
            ("SWIMBLE_RATE_LIMITED", SWIMBLE_RATE_LIMITED.into()),
            ("SWIMBLE_TOO_LARGE", SWIMBLE_TOO_LARGE.into()),
            ("SWIMBLE_INTERNAL", SWIMBLE_INTERNAL.into()),
            ("SWIMBLE_CAP_UI", SWIMBLE_CAP_UI as i64),
            ("SWIMBLE_CAP_STORAGE", SWIMBLE_CAP_STORAGE as i64),
            ("SWIMBLE_CAP_SECRETS", SWIMBLE_CAP_SECRETS as i64),
            ("SWIMBLE_CAP_NOTIFY", SWIMBLE_CAP_NOTIFY as i64),
            ("SWIMBLE_CAP_PROMPTS", SWIMBLE_CAP_PROMPTS as i64),
            ("SWIMBLE_CAP_VIDEO", SWIMBLE_CAP_VIDEO as i64),
            (
                "SWIMBLE_CAP_CAPTURE_SCREEN",
                SWIMBLE_CAP_CAPTURE_SCREEN as i64,
            ),
            (
                "SWIMBLE_CAP_CAPTURE_CAMERA",
                SWIMBLE_CAP_CAPTURE_CAMERA as i64,
            ),
            (
                "SWIMBLE_CAP_CAPTURE_AUDIO",
                SWIMBLE_CAP_CAPTURE_AUDIO as i64,
            ),
            ("SWIMBLE_LOG_ERROR", SWIMBLE_LOG_ERROR.into()),
            ("SWIMBLE_LOG_WARN", SWIMBLE_LOG_WARN.into()),
            ("SWIMBLE_LOG_INFO", SWIMBLE_LOG_INFO.into()),
            ("SWIMBLE_LOG_DEBUG", SWIMBLE_LOG_DEBUG.into()),
            ("SWIMBLE_EV_UI", SWIMBLE_EV_UI.into()),
            ("SWIMBLE_EV_PROMPT_RESULT", SWIMBLE_EV_PROMPT_RESULT.into()),
            (
                "SWIMBLE_EV_SURFACE_VISIBILITY",
                SWIMBLE_EV_SURFACE_VISIBILITY.into(),
            ),
            (
                "SWIMBLE_EV_FOCUSED_CONNECTION",
                SWIMBLE_EV_FOCUSED_CONNECTION.into(),
            ),
            (
                "SWIMBLE_EV_BINDING_CHANGED",
                SWIMBLE_EV_BINDING_CHANGED.into(),
            ),
            ("SWIMBLE_EV_CAPTURE_ENDED", SWIMBLE_EV_CAPTURE_ENDED.into()),
            ("SWIMBLE_EV_PERMISSION", SWIMBLE_EV_PERMISSION.into()),
            (
                "SWIMBLE_EV_SETTINGS_CHANGED",
                SWIMBLE_EV_SETTINGS_CHANGED.into(),
            ),
            (
                "SWIMBLE_EV_CONNECTION_STATE",
                SWIMBLE_EV_CONNECTION_STATE.into(),
            ),
            ("SWIMBLE_CONN_CONNECTED", SWIMBLE_CONN_CONNECTED),
            ("SWIMBLE_CONN_SYNCHRONIZED", SWIMBLE_CONN_SYNCHRONIZED),
            ("SWIMBLE_CONN_DISCONNECTED", SWIMBLE_CONN_DISCONNECTED),
            ("SWIMBLE_SERVICE_CORE_VERSION", v1),
            ("SWIMBLE_SERVICE_CONNECTIONS_VERSION", v1),
            (
                "SWIMBLE_SERVICE_UI_VERSION",
                SWIMBLE_SERVICE_UI_VERSION.into(),
            ),
            ("SWIMBLE_SERVICE_SETTINGS_VERSION", v1),
            ("SWIMBLE_SERVICE_PROMPTS_VERSION", v1),
            ("SWIMBLE_SERVICE_NOTIFY_VERSION", v1),
            ("SWIMBLE_SERVICE_STORAGE_VERSION", v1),
            ("SWIMBLE_SERVICE_PERMISSIONS_VERSION", v1),
            ("SWIMBLE_SERVICE_VIDEO_VERSION", v1),
            ("SWIMBLE_SERVICE_CAPTURE_VERSION", v1),
        ];
        for (k, v) in consts {
            rust.insert(format!("#{k}"), v);
        }
        // `struct_size` is at offset 0 everywhere; the C side prints only the
        // fields listed.
        assert_eq!(c, rust);
        let strings: BTreeMap<String, String> = [
            ("SWIMBLE_SERVICE_CORE", SWIMBLE_SERVICE_CORE),
            ("SWIMBLE_SERVICE_CONNECTIONS", SWIMBLE_SERVICE_CONNECTIONS),
            ("SWIMBLE_SERVICE_UI", SWIMBLE_SERVICE_UI),
            ("SWIMBLE_SERVICE_SETTINGS", SWIMBLE_SERVICE_SETTINGS),
            ("SWIMBLE_SERVICE_PROMPTS", SWIMBLE_SERVICE_PROMPTS),
            ("SWIMBLE_SERVICE_NOTIFY", SWIMBLE_SERVICE_NOTIFY),
            ("SWIMBLE_SERVICE_STORAGE", SWIMBLE_SERVICE_STORAGE),
            ("SWIMBLE_SERVICE_PERMISSIONS", SWIMBLE_SERVICE_PERMISSIONS),
            ("SWIMBLE_SERVICE_VIDEO", SWIMBLE_SERVICE_VIDEO),
            ("SWIMBLE_SERVICE_CAPTURE", SWIMBLE_SERVICE_CAPTURE),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_str().unwrap().to_owned()))
        .collect();
        assert_eq!(c_strings, strings);
    }
}
