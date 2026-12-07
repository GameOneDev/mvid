//! Raw bindings to the Swimble Extension ABI v1
//! (`vendor/swimble/swimble_plugin.h`).
//!
//! Hand-written `#[repr(C)]` mirrors of the parts the plugin itself touches:
//! the attach handshake (`SwimbleHostV1`, `SwimblePluginV1`, `SwimbleEvent`),
//! `swimble.core` (to find the bundle directory), `swimble.permissions` (the
//! live grants) and `swimble.ui` (the fallback settings page). Everything
//! else (video, prompts, settings, …) is the engine's business and is not
//! mirrored here. Hand-written rather than
//! bindgen output like [`crate::ffi`]: the subset is small, and Swimble's own
//! SDK mirrors are hand-written the same way.
//!
//! The tests compile a C program against the vendored header and compare
//! every size, offset and constant used here (skipped with a notice when no C
//! compiler is available).
//!
//! `SWIMBLE_CALL` is `__cdecl` with MSVC and empty elsewhere, i.e. Rust's
//! `extern "C"` everywhere. Function pointers are `Option<..>` so a NULL from
//! the host is representable.

#![allow(non_camel_case_types)]

use std::ffi::{CStr, c_char, c_void};

/// `swimble_status_t`.
pub type swimble_status_t = i32;

/// `SWIMBLE_EXT_ABI_MAJOR`.
pub const SWIMBLE_EXT_ABI_MAJOR: u32 = 1;
/// `SWIMBLE_EXT_ABI_MINOR`.
pub const SWIMBLE_EXT_ABI_MINOR: u32 = 0;
/// `SWIMBLE_EXT_ABI_VERSION`.
pub const SWIMBLE_EXT_ABI_VERSION: u32 = (SWIMBLE_EXT_ABI_MAJOR << 16) | SWIMBLE_EXT_ABI_MINOR;

/// `SWIMBLE_ABI_MAJOR_OF(v)`.
pub const fn abi_major_of(v: u32) -> u32 {
    v >> 16
}

/// `SWIMBLE_OK`.
pub const SWIMBLE_OK: swimble_status_t = 0;
/// `SWIMBLE_UNSUPPORTED`.
pub const SWIMBLE_UNSUPPORTED: swimble_status_t = -1;
/// `SWIMBLE_DENIED`.
pub const SWIMBLE_DENIED: swimble_status_t = -2;
/// `SWIMBLE_INVALID_ARG`.
pub const SWIMBLE_INVALID_ARG: swimble_status_t = -3;
/// `SWIMBLE_DETACHED`.
pub const SWIMBLE_DETACHED: swimble_status_t = -4;
/// `SWIMBLE_NOT_FOUND`.
pub const SWIMBLE_NOT_FOUND: swimble_status_t = -6;
/// `SWIMBLE_INTERNAL`.
pub const SWIMBLE_INTERNAL: swimble_status_t = -10;

/// `SWIMBLE_CAP_UI`.
pub const SWIMBLE_CAP_UI: u64 = 1 << 0;
/// `SWIMBLE_CAP_STORAGE`.
pub const SWIMBLE_CAP_STORAGE: u64 = 1 << 1;
/// `SWIMBLE_CAP_SECRETS`.
pub const SWIMBLE_CAP_SECRETS: u64 = 1 << 2;
/// `SWIMBLE_CAP_NOTIFY`.
pub const SWIMBLE_CAP_NOTIFY: u64 = 1 << 3;
/// `SWIMBLE_CAP_PROMPTS`.
pub const SWIMBLE_CAP_PROMPTS: u64 = 1 << 4;
/// `SWIMBLE_CAP_VIDEO`.
pub const SWIMBLE_CAP_VIDEO: u64 = 1 << 12;
/// `SWIMBLE_CAP_CAPTURE_SCREEN`.
pub const SWIMBLE_CAP_CAPTURE_SCREEN: u64 = 1 << 13;
/// `SWIMBLE_CAP_CAPTURE_CAMERA`.
pub const SWIMBLE_CAP_CAPTURE_CAMERA: u64 = 1 << 14;
/// `SWIMBLE_CAP_CAPTURE_AUDIO`.
pub const SWIMBLE_CAP_CAPTURE_AUDIO: u64 = 1 << 15;
/// `SWIMBLE_CAP_MULTI_CONNECTION` (never requested by mvid).
pub const SWIMBLE_CAP_MULTI_CONNECTION: u64 = 1 << 18;
/// `SWIMBLE_CAP_ALL_V1`.
pub const SWIMBLE_CAP_ALL_V1: u64 = (1 << 20) - 1;

/// `SWIMBLE_LOG_ERROR`.
pub const SWIMBLE_LOG_ERROR: i32 = 0;
/// `SWIMBLE_LOG_WARN`.
pub const SWIMBLE_LOG_WARN: i32 = 1;
/// `SWIMBLE_LOG_INFO`.
pub const SWIMBLE_LOG_INFO: i32 = 2;

/// `SWIMBLE_SERVICE_CORE`.
pub const SWIMBLE_SERVICE_CORE: &CStr = c"swimble.core";
/// `SWIMBLE_SERVICE_UI`.
pub const SWIMBLE_SERVICE_UI: &CStr = c"swimble.ui";
/// `SWIMBLE_SERVICE_CORE_VERSION`.
pub const SWIMBLE_SERVICE_CORE_VERSION: u32 = 1;
/// `SWIMBLE_SERVICE_UI_VERSION` (the header's current version; requests
/// ask for [`SWIMBLE_SERVICE_UI_MIN_VERSION`] so older hosts still work).
pub const SWIMBLE_SERVICE_UI_VERSION: u32 = 2;
/// The `swimble.ui` version the plugin requests: version 1 (the vtable it
/// uses is unchanged in later versions).
pub const SWIMBLE_SERVICE_UI_MIN_VERSION: u32 = 1;
/// `SWIMBLE_SERVICE_PERMISSIONS`.
pub const SWIMBLE_SERVICE_PERMISSIONS: &CStr = c"swimble.permissions";
/// `SWIMBLE_SERVICE_PERMISSIONS_VERSION`.
pub const SWIMBLE_SERVICE_PERMISSIONS_VERSION: u32 = 1;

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
    /// The zeroed buffer hosts expect as an out parameter.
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

/// `SwimbleHostV1.get_service`.
pub type GetServiceFn = unsafe extern "C" fn(
    host: *const c_void,
    name: *const c_char,
    min_version: u32,
    out_vtable: *mut *const c_void,
    out_version: *mut u32,
) -> swimble_status_t;
/// `SwimbleHostV1.release`.
pub type ReleaseFn = unsafe extern "C" fn(host: *const c_void, buf: *mut SwimbleBuf);
/// `SwimbleHostV1.log`.
pub type LogFn = unsafe extern "C" fn(host: *const c_void, level: i32, message: SwimbleStr);

/// `SwimbleHostV1`: the table the host passes to `swimble_plugin_attach`.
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

/// `SwimblePluginV1.on_host_event`.
pub type OnHostEventFn = unsafe extern "C" fn(user_data: *mut c_void, event: *const SwimbleEvent);
/// `SwimblePluginV1.on_detach`.
pub type OnDetachFn = unsafe extern "C" fn(user_data: *mut c_void);

/// `SwimblePluginV1`: the table the plugin fills in `swimble_plugin_attach`.
#[repr(C)]
#[derive(Debug)]
pub struct SwimblePluginV1 {
    pub struct_size: u32,
    pub abi: u32,
    pub requested_caps: u64,
    pub user_data: *mut c_void,
    pub on_host_event: Option<OnHostEventFn>,
    pub on_detach: Option<OnDetachFn>,
}

/// `SwimbleCoreV1` (`swimble.core`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleCoreV1 {
    pub struct_size: u32,
    pub get_info: Option<
        unsafe extern "C" fn(host: *const c_void, out_json: *mut SwimbleBuf) -> swimble_status_t,
    >,
    pub open_url:
        Option<unsafe extern "C" fn(host: *const c_void, url: SwimbleStr) -> swimble_status_t>,
}

/// `SwimbleUiV1` (`swimble.ui`).
#[repr(C)]
#[derive(Debug)]
pub struct SwimbleUiV1 {
    pub struct_size: u32,
    pub set_tree: Option<
        unsafe extern "C" fn(
            host: *const c_void,
            slot: SwimbleStr,
            json: SwimbleStr,
        ) -> swimble_status_t,
    >,
    pub patch_tree: Option<
        unsafe extern "C" fn(
            host: *const c_void,
            slot: SwimbleStr,
            patch: SwimbleStr,
        ) -> swimble_status_t,
    >,
    pub clear_tree:
        Option<unsafe extern "C" fn(host: *const c_void, slot: SwimbleStr) -> swimble_status_t>,
    pub open_window: Option<
        unsafe extern "C" fn(
            host: *const c_void,
            id: SwimbleStr,
            options: SwimbleStr,
        ) -> swimble_status_t,
    >,
    pub close_window:
        Option<unsafe extern "C" fn(host: *const c_void, id: SwimbleStr) -> swimble_status_t>,
}

/// `SwimblePermissionsV1` (`swimble.permissions`): only `query` is used.
#[repr(C)]
#[derive(Debug)]
pub struct SwimblePermissionsV1 {
    pub struct_size: u32,
    pub query: Option<
        unsafe extern "C" fn(host: *const c_void, out_granted: *mut u64) -> swimble_status_t,
    >,
    pub request: Option<
        unsafe extern "C" fn(
            host: *const c_void,
            caps: u64,
            reason: SwimbleStr,
            out_request: *mut u64,
        ) -> swimble_status_t,
    >,
}

/// `swimble_plugin_abi_version_fn`.
pub type swimble_plugin_abi_version_fn = unsafe extern "C" fn() -> u32;
/// `swimble_plugin_attach_fn`.
pub type swimble_plugin_attach_fn =
    unsafe extern "C" fn(host: *const SwimbleHostV1, out: *mut SwimblePluginV1) -> swimble_status_t;

/// `SWIMBLE_HAS(tbl, field)` for a table whose `struct_size` is `size`: the
/// table covers `[offset, offset + len)`.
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
    S(SwimblePluginV1) O(SwimblePluginV1, struct_size) O(SwimblePluginV1, abi)
    O(SwimblePluginV1, requested_caps) O(SwimblePluginV1, user_data)
    O(SwimblePluginV1, on_host_event) O(SwimblePluginV1, on_detach)
    S(SwimbleCoreV1) O(SwimbleCoreV1, struct_size) O(SwimbleCoreV1, get_info) O(SwimbleCoreV1, open_url)
    S(SwimbleUiV1) O(SwimbleUiV1, struct_size) O(SwimbleUiV1, set_tree) O(SwimbleUiV1, patch_tree)
    O(SwimbleUiV1, clear_tree) O(SwimbleUiV1, open_window) O(SwimbleUiV1, close_window)
    S(SwimblePermissionsV1) O(SwimblePermissionsV1, struct_size) O(SwimblePermissionsV1, query)
    O(SwimblePermissionsV1, request)
    C(SWIMBLE_EXT_ABI_MAJOR) C(SWIMBLE_EXT_ABI_MINOR) C(SWIMBLE_EXT_ABI_VERSION)
    C(SWIMBLE_OK) C(SWIMBLE_UNSUPPORTED) C(SWIMBLE_DENIED) C(SWIMBLE_INVALID_ARG)
    C(SWIMBLE_DETACHED) C(SWIMBLE_NOT_FOUND) C(SWIMBLE_INTERNAL)
    C(SWIMBLE_CAP_UI) C(SWIMBLE_CAP_STORAGE) C(SWIMBLE_CAP_SECRETS) C(SWIMBLE_CAP_NOTIFY)
    C(SWIMBLE_CAP_PROMPTS) C(SWIMBLE_CAP_VIDEO) C(SWIMBLE_CAP_CAPTURE_SCREEN)
    C(SWIMBLE_CAP_CAPTURE_CAMERA) C(SWIMBLE_CAP_CAPTURE_AUDIO) C(SWIMBLE_CAP_MULTI_CONNECTION)
    C(SWIMBLE_CAP_ALL_V1)
    C(SWIMBLE_LOG_ERROR) C(SWIMBLE_LOG_WARN) C(SWIMBLE_LOG_INFO)
    C(SWIMBLE_SERVICE_CORE_VERSION) C(SWIMBLE_SERVICE_UI_VERSION)
    C(SWIMBLE_SERVICE_PERMISSIONS_VERSION)
    Q(SWIMBLE_SERVICE_CORE) Q(SWIMBLE_SERVICE_UI) Q(SWIMBLE_SERVICE_PERMISSIONS)
    swimble_plugin_abi_version_fn a = 0; swimble_plugin_attach_fn b = 0; (void) a; (void) b;
    return 0;
}
"##;

    fn header_dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/swimble")
    }

    /// Compile and run `C_PROGRAM` against the vendored header; `None` (with
    /// a notice) when there is no C compiler.
    fn c_layout() -> Option<(BTreeMap<String, i64>, BTreeMap<String, String>)> {
        let dir = std::env::temp_dir().join(format!("mvid-swimble-layout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("layout.c");
        let exe = dir.join("layout");
        std::fs::write(&src, C_PROGRAM).unwrap();
        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
        let status = Command::new(&cc)
            .arg("-std=c11")
            .arg("-Wall")
            .arg("-I")
            .arg(header_dir())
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
        let text = String::from_utf8(out.stdout).unwrap();
        let mut nums = BTreeMap::new();
        let mut strs = BTreeMap::new();
        for l in text.lines() {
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
            SwimblePluginV1 { struct_size, abi, requested_caps, user_data, on_host_event, on_detach }
            SwimbleCoreV1 { struct_size, get_info, open_url }
            SwimbleUiV1 { struct_size, set_tree, patch_tree, clear_tree, open_window, close_window }
            SwimblePermissionsV1 { struct_size, query, request }
        };
        let consts: [(&str, i64); 27] = [
            ("SWIMBLE_EXT_ABI_MAJOR", SWIMBLE_EXT_ABI_MAJOR.into()),
            ("SWIMBLE_EXT_ABI_MINOR", SWIMBLE_EXT_ABI_MINOR.into()),
            ("SWIMBLE_EXT_ABI_VERSION", SWIMBLE_EXT_ABI_VERSION.into()),
            ("SWIMBLE_OK", SWIMBLE_OK.into()),
            ("SWIMBLE_UNSUPPORTED", SWIMBLE_UNSUPPORTED.into()),
            ("SWIMBLE_DENIED", SWIMBLE_DENIED.into()),
            ("SWIMBLE_INVALID_ARG", SWIMBLE_INVALID_ARG.into()),
            ("SWIMBLE_DETACHED", SWIMBLE_DETACHED.into()),
            ("SWIMBLE_NOT_FOUND", SWIMBLE_NOT_FOUND.into()),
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
            (
                "SWIMBLE_CAP_MULTI_CONNECTION",
                SWIMBLE_CAP_MULTI_CONNECTION as i64,
            ),
            ("SWIMBLE_CAP_ALL_V1", SWIMBLE_CAP_ALL_V1 as i64),
            ("SWIMBLE_LOG_ERROR", SWIMBLE_LOG_ERROR.into()),
            ("SWIMBLE_LOG_WARN", SWIMBLE_LOG_WARN.into()),
            ("SWIMBLE_LOG_INFO", SWIMBLE_LOG_INFO.into()),
            (
                "SWIMBLE_SERVICE_CORE_VERSION",
                SWIMBLE_SERVICE_CORE_VERSION.into(),
            ),
            (
                "SWIMBLE_SERVICE_UI_VERSION",
                SWIMBLE_SERVICE_UI_VERSION.into(),
            ),
            (
                "SWIMBLE_SERVICE_PERMISSIONS_VERSION",
                SWIMBLE_SERVICE_PERMISSIONS_VERSION.into(),
            ),
        ];
        for (k, v) in consts {
            rust.insert(format!("#{k}"), v);
        }
        assert_eq!(c, rust);
        let strings: BTreeMap<String, String> = [
            ("SWIMBLE_SERVICE_CORE", SWIMBLE_SERVICE_CORE),
            ("SWIMBLE_SERVICE_UI", SWIMBLE_SERVICE_UI),
            ("SWIMBLE_SERVICE_PERMISSIONS", SWIMBLE_SERVICE_PERMISSIONS),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_str().unwrap().to_owned()))
        .collect();
        assert_eq!(c_strings, strings);
    }

    #[test]
    fn has_field_probes_like_the_macro() {
        let end_of_log = offset_of!(SwimbleHostV1, log) + size_of::<Option<LogFn>>();
        assert_eq!(end_of_log, size_of::<SwimbleHostV1>());
        let ptr = size_of::<usize>();
        assert!(has_field(
            size_of::<SwimbleHostV1>() as u32,
            offset_of!(SwimbleHostV1, log),
            ptr
        ));
        assert!(!has_field(16, offset_of!(SwimbleHostV1, get_service), ptr));
    }
}
