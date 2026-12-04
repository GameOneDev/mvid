//! Swimble detection: the optional Swimble Extension ABI v1 exports
//! (`vendor/swimble/swimble_plugin.h`).
//!
//! Swimble calls `swimble_plugin_abi_version` and `swimble_plugin_attach`
//! after `mumble_registerAPIFunctions` and **before** `mumble_init`, and only
//! when both symbols exist. Stock Mumble never looks them up, so there the
//! plugin behaves exactly as before. A plugin therefore runs inside Swimble
//! exactly when attach was called before `mumble_init` ([`attached_host`]).
//!
//! `attach` only checks versions and sizes, keeps the host table and fills
//! the plugin table; it never calls a service. Everything else happens in
//! `mumble_init` ([`crate::exports`]): load the engine
//! ([`crate::engine_loader`]) and hand it the worker's launch target, or fall
//! back to the companion app with a small settings page saying why
//! ([`HostRef::show_fallback_page`]).

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use crate::exports::{forward_host_event, guard};
use crate::ffi_swimble::{self as sw, SwimbleBuf, SwimbleHostV1, SwimblePluginV1, SwimbleStr};
use crate::logging;

/// Capabilities mvid asks the user to grant (the engine uses them):
///
/// * `UI`: settings page, HUD buttons, user-menu items, viewer window.
/// * `STORAGE`, `SECRETS`: configuration and bridge tokens.
/// * `VIDEO`: remote video tiles on `swimble.video` surfaces.
/// * `NOTIFY`: "X started sharing" notifications.
/// * `PROMPTS`: P2P consent and bridge trust (TOFU) questions.
/// * `CAPTURE_SCREEN`/`CAMERA`/`AUDIO`: the engine captures with mvid's own
///   code and declares it (`capture->declare_capture_active`, one capability
///   per kind) so Swimble shows its sharing chip.
///
/// Never `MULTI_CONNECTION`: mvid's core follows one server connection.
pub const REQUESTED_CAPS: u64 = sw::SWIMBLE_CAP_UI
    | sw::SWIMBLE_CAP_STORAGE
    | sw::SWIMBLE_CAP_SECRETS
    | sw::SWIMBLE_CAP_VIDEO
    | sw::SWIMBLE_CAP_NOTIFY
    | sw::SWIMBLE_CAP_PROMPTS
    | sw::SWIMBLE_CAP_CAPTURE_SCREEN
    | sw::SWIMBLE_CAP_CAPTURE_CAMERA
    | sw::SWIMBLE_CAP_CAPTURE_AUDIO;

/// The settings slot the fallback page lives in.
pub const SETTINGS_SLOT: &str = "settings";

/// The host table from the last successful attach (valid for the life of the
/// process; never copied).
static HOST: AtomicPtr<SwimbleHostV1> = AtomicPtr::new(std::ptr::null_mut());
/// Attach succeeded and `on_detach` has not been called since.
static ATTACHED: AtomicBool = AtomicBool::new(false);

/// A borrowed `const SwimbleHostV1 *`. Every host and service function may
/// be called from any thread and never blocks.
#[derive(Debug, Clone, Copy)]
pub struct HostRef(*const SwimbleHostV1);

// SAFETY: the table is immutable and valid for the life of the process, and
// the ABI allows calls from any thread.
unsafe impl Send for HostRef {}
// SAFETY: see above.
unsafe impl Sync for HostRef {}

impl HostRef {
    /// The raw pointer (passed on to the engine).
    pub fn as_ptr(&self) -> *const SwimbleHostV1 {
        self.0
    }

    fn table(&self) -> &SwimbleHostV1 {
        // SAFETY: checked non-null at attach; valid for the process lifetime.
        unsafe { &*self.0 }
    }

    fn host_arg(&self) -> *const c_void {
        self.0.cast()
    }

    /// Write a line to Swimble's plugin log (also mirrored to our log).
    pub fn log(&self, level: i32, msg: &str) {
        if let Some(log) = self.table().log {
            // SAFETY: valid host pointer; the string is borrowed for the call.
            unsafe { log(self.host_arg(), level, SwimbleStr::new(msg)) };
        }
    }

    /// Look up a service vtable of type `T` (whose first field is
    /// `struct_size`); `None` if missing or smaller than the v1 table.
    fn service<T>(&self, name: &std::ffi::CStr, version: u32) -> Option<&'static T> {
        let get = self.table().get_service?;
        let mut vt: *const c_void = std::ptr::null();
        let mut v = 0u32;
        // SAFETY: valid host pointer, NUL-terminated name, valid out pointers.
        let st = unsafe { get(self.host_arg(), name.as_ptr(), version, &mut vt, &mut v) };
        if st != sw::SWIMBLE_OK || vt.is_null() {
            return None;
        }
        // SAFETY: every service vtable starts with `uint32_t struct_size`
        // and is static.
        let size = unsafe { *vt.cast::<u32>() } as usize;
        // SAFETY: as above; the size check makes every v1 field readable.
        (size >= std::mem::size_of::<T>()).then(|| unsafe { &*vt.cast::<T>() })
    }

    /// Take ownership of a host buffer's text and release it.
    fn take_text(&self, mut buf: SwimbleBuf) -> String {
        let text = if buf.ptr.is_null() {
            String::new()
        } else {
            // SAFETY: on SWIMBLE_OK the host hands out `len` readable bytes.
            String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(buf.ptr, buf.len) })
                .into_owned()
        };
        if let Some(release) = self.table().release {
            // SAFETY: a buffer the host returned with SWIMBLE_OK, released once.
            unsafe { release(self.host_arg(), &mut buf) };
        }
        text
    }

    /// `swimble.core` `get_info` → `bundle_dir` (the extracted bundle root),
    /// if the host reports one.
    pub fn bundle_dir(&self) -> Option<PathBuf> {
        let core: &sw::SwimbleCoreV1 =
            self.service(sw::SWIMBLE_SERVICE_CORE, sw::SWIMBLE_SERVICE_CORE_VERSION)?;
        let get_info = core.get_info?;
        let mut buf = SwimbleBuf::ZERO;
        // SAFETY: valid host pointer and out buffer.
        if unsafe { get_info(self.host_arg(), &mut buf) } != sw::SWIMBLE_OK {
            return None;
        }
        let json = self.take_text(buf);
        json_top_level_string(&json, "bundle_dir")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    /// The capabilities granted right now: `swimble.permissions` `query`
    /// (the user can switch capabilities off in Swimble's settings), else
    /// the attach-time snapshot `SwimbleHostV1.granted_caps`.
    pub fn granted_caps(&self) -> u64 {
        let perms: Option<&sw::SwimblePermissionsV1> = self.service(
            sw::SWIMBLE_SERVICE_PERMISSIONS,
            sw::SWIMBLE_SERVICE_PERMISSIONS_VERSION,
        );
        if let Some(query) = perms.and_then(|p| p.query) {
            let mut caps = 0u64;
            // SAFETY: valid host pointer and out pointer.
            if unsafe { query(self.host_arg(), &mut caps) } == sw::SWIMBLE_OK {
                return caps;
            }
        }
        self.table().granted_caps
    }

    fn ui(&self) -> Option<&'static sw::SwimbleUiV1> {
        self.service(sw::SWIMBLE_SERVICE_UI, sw::SWIMBLE_SERVICE_UI_MIN_VERSION)
    }

    /// Show "Native video unavailable: `reason`; using the mvid companion
    /// app" on the plugin's settings page. Returns the host status.
    pub fn show_fallback_page(&self, reason: &str) -> i32 {
        let Some(set_tree) = self.ui().and_then(|ui| ui.set_tree) else {
            return sw::SWIMBLE_NOT_FOUND;
        };
        let json = fallback_page_json(reason);
        // SAFETY: valid host pointer; strings borrowed for the call.
        unsafe {
            set_tree(
                self.host_arg(),
                SwimbleStr::new(SETTINGS_SLOT),
                SwimbleStr::new(&json),
            )
        }
    }

    /// Remove the fallback page (while still attached).
    pub fn clear_fallback_page(&self) {
        if let Some(clear) = self.ui().and_then(|ui| ui.clear_tree) {
            // SAFETY: valid host pointer; string borrowed for the call.
            unsafe { clear(self.host_arg(), SwimbleStr::new(SETTINGS_SLOT)) };
        }
    }
}

/// The host, if Swimble attached the plugin (and has not detached it since).
/// `None` in stock Mumble.
pub fn attached_host() -> Option<HostRef> {
    if !ATTACHED.load(Ordering::Acquire) {
        return None;
    }
    let p = HOST.load(Ordering::Acquire);
    (!p.is_null()).then_some(HostRef(p))
}

/// The settings page shown when native video is not available.
pub fn fallback_page_json(reason: &str) -> String {
    let line = format!("Native video unavailable: {reason}; using the mvid companion app.");
    format!(
        concat!(
            r#"{{"v":"sui/1","root":{{"type":"form","children":[{{"type":"section","title":"mvid","children":["#,
            r#"{{"type":"label","id":"fallback","symbol":"exclamationmark.triangle","text":{}}},"#,
            r#"{{"type":"label","style":"caption","text":{}}}]}}]}}}}"#
        ),
        json_string(&line),
        json_string(
            "Camera video and screen sharing run in the separate mvid app, as they do with \
             Mumble. Start the mvid app, or tick \"Start mvid automatically\" in it."
        ),
    )
}

/// `s` as a JSON string literal.
pub fn json_string(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// The string value of `key` in a top-level JSON object (no JSON library in
/// the plugin; enough for `get_info`). `None` if absent, not a string, or
/// the document is malformed.
pub fn json_top_level_string(json: &str, key: &str) -> Option<String> {
    let mut p = JsonCursor {
        b: json.as_bytes(),
        i: 0,
    };
    p.ws();
    p.eat(b'{')?;
    loop {
        p.ws();
        if p.peek()? == b'}' {
            return None;
        }
        let k = p.string()?;
        p.ws();
        p.eat(b':')?;
        p.ws();
        if k == key {
            return if p.peek()? == b'"' { p.string() } else { None };
        }
        p.skip_value()?;
        p.ws();
        match p.peek()? {
            b',' => p.i += 1,
            _ => return None,
        }
    }
}

struct JsonCursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl JsonCursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> Option<()> {
        (self.peek()? == c).then(|| self.i += 1)
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let s = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
        self.i += 4;
        u32::from_str_radix(s, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        self.eat(b'"')?;
        let mut out = Vec::new();
        loop {
            let c = self.peek()?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = self.peek()?;
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                self.eat(b'\\')?;
                                self.eat(b'u')?;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return None;
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else {
                                hi
                            };
                            char::from_u32(cp)?
                        }
                        _ => return None,
                    };
                    let mut tmp = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                }
                c => out.push(c),
            }
        }
    }

    fn skip_value(&mut self) -> Option<()> {
        match self.peek()? {
            b'"' => self.string().map(drop),
            b'{' | b'[' => {
                let mut depth = 0usize;
                loop {
                    match self.peek()? {
                        b'"' => {
                            self.string()?;
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                self.i += 1;
                                return Some(());
                            }
                        }
                        _ => {}
                    }
                    self.i += 1;
                }
            }
            _ => {
                while !matches!(self.peek()?, b',' | b'}' | b']') {
                    self.i += 1;
                }
                Some(())
            }
        }
    }
}

/// Validate the host table and the plugin table size given by the host.
fn check_attach(host: &SwimbleHostV1, out_size: u32) -> Result<(), (i32, &'static str)> {
    if sw::abi_major_of(host.abi) != sw::SWIMBLE_EXT_ABI_MAJOR {
        return Err((sw::SWIMBLE_UNSUPPORTED, "host ABI major differs"));
    }
    if (host.struct_size as usize) < std::mem::size_of::<SwimbleHostV1>() {
        return Err((sw::SWIMBLE_UNSUPPORTED, "host table too small"));
    }
    if host.get_service.is_none() || host.release.is_none() {
        return Err((
            sw::SWIMBLE_INVALID_ARG,
            "host table lacks get_service/release",
        ));
    }
    if (out_size as usize) < std::mem::size_of::<SwimblePluginV1>() {
        return Err((sw::SWIMBLE_UNSUPPORTED, "plugin table too small"));
    }
    Ok(())
}

// ------------------------------------------------------------------ exports

/// `SWIMBLE_EXT_ABI_VERSION`. Pure.
#[unsafe(no_mangle)]
pub extern "C" fn swimble_plugin_abi_version() -> u32 {
    guard("swimble_plugin_abi_version", 0, || {
        sw::SWIMBLE_EXT_ABI_VERSION
    })
}

/// Swimble's attach handshake (before `mumble_init`, on plugin-main): check
/// versions and sizes, keep `host`, fill `out`. Calls no service.
///
/// # Safety
/// `host` and `out` are NULL or point to the ABI's tables; `out` was zeroed
/// by the host with `struct_size` set to what it accepts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn swimble_plugin_attach(
    host: *const SwimbleHostV1,
    out: *mut SwimblePluginV1,
) -> sw::swimble_status_t {
    guard("swimble_plugin_attach", sw::SWIMBLE_INTERNAL, || {
        logging::init();
        if host.is_null() || out.is_null() {
            return sw::SWIMBLE_INVALID_ARG;
        }
        // SAFETY: non-null; the host passes valid tables (see docs).
        let (h, out) = unsafe { (&*host, &mut *out) };
        if let Err((status, why)) = check_attach(h, out.struct_size) {
            tracing::warn!(
                why,
                abi = format_args!("{:#x}", h.abi),
                host_size = h.struct_size,
                plugin_size = out.struct_size,
                "Swimble attach refused; running as a plain Mumble plugin"
            );
            return status;
        }
        out.struct_size = std::mem::size_of::<SwimblePluginV1>() as u32;
        out.abi = sw::SWIMBLE_EXT_ABI_VERSION;
        out.requested_caps = REQUESTED_CAPS;
        out.user_data = std::ptr::null_mut();
        out.on_host_event = Some(on_host_event);
        out.on_detach = Some(on_detach);
        HOST.store(host.cast_mut(), Ordering::Release);
        ATTACHED.store(true, Ordering::Release);
        tracing::info!(
            host_version = format_args!(
                "{}.{}.{}",
                h.host_version >> 16,
                (h.host_version >> 8) & 0xff,
                h.host_version & 0xff
            ),
            abi = format_args!("{:#x}", h.abi),
            plugin_id = h.plugin_id,
            granted_caps = format_args!("{:#x}", h.granted_caps),
            "attached to Swimble"
        );
        sw::SWIMBLE_OK
    })
}

/// Every Swimble event, on plugin-main: forwarded to the engine if it runs.
unsafe extern "C" fn on_host_event(_user_data: *mut c_void, event: *const sw::SwimbleEvent) {
    guard("swimble on_host_event", (), || {
        if !event.is_null() {
            // SAFETY: the host's event, valid during this callback.
            unsafe { forward_host_event(event.cast()) };
        }
    })
}

/// After `mumble_shutdown` (or a failed `mumble_init`): the host is detached.
unsafe extern "C" fn on_detach(_user_data: *mut c_void) {
    guard("swimble on_detach", (), || {
        ATTACHED.store(false, Ordering::Release);
        tracing::info!("detached from Swimble");
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_are_what_the_engine_needs_and_never_multi_connection() {
        assert_eq!(REQUESTED_CAPS & sw::SWIMBLE_CAP_MULTI_CONNECTION, 0);
        for c in [
            sw::SWIMBLE_CAP_UI,
            sw::SWIMBLE_CAP_STORAGE,
            sw::SWIMBLE_CAP_SECRETS,
            sw::SWIMBLE_CAP_VIDEO,
            sw::SWIMBLE_CAP_NOTIFY,
        ] {
            assert_ne!(REQUESTED_CAPS & c, 0);
        }
        assert_eq!(REQUESTED_CAPS & !sw::SWIMBLE_CAP_ALL_V1, 0);
    }

    #[test]
    fn json_helpers() {
        assert_eq!(json_string("a\"b\\c\n\u{1}"), r#""a\"b\\c\n\u0001""#);
        let info = r#"{"app_version":"1.4.0","abi":"1.0","nested":{"bundle_dir":"no","x":[1,"}"]},
            "plugin_id":3,"ok":true,"bundle_dir":"/Users/a \"b\"/Päth/😀","data_dir":"/d"}"#;
        assert_eq!(
            json_top_level_string(info, "bundle_dir").as_deref(),
            Some("/Users/a \"b\"/P\u{e4}th/\u{1f600}")
        );
        assert_eq!(
            json_top_level_string(info, "data_dir").as_deref(),
            Some("/d")
        );
        assert_eq!(
            json_top_level_string(info, "plugin_id"),
            None,
            "not a string"
        );
        assert_eq!(json_top_level_string(info, "missing"), None);
        assert_eq!(json_top_level_string("{}", "bundle_dir"), None);
        assert_eq!(json_top_level_string("[1]", "bundle_dir"), None);
        assert_eq!(
            json_top_level_string(r#"{"bundle_dir":"#, "bundle_dir"),
            None
        );
        assert_eq!(
            json_top_level_string(r#"{"bundle_dir":"\ud83d"}"#, "bundle_dir"),
            None,
            "lone surrogate"
        );
    }

    #[test]
    fn fallback_page_is_valid_sui() {
        let j = fallback_page_json("the video engine (\"x\") is not installed");
        assert!(j.starts_with(r#"{"v":"sui/1","root":{"type":"form""#));
        assert!(j.contains(
            r#"Native video unavailable: the video engine (\"x\") is not installed; using the mvid companion app."#
        ));
        // Balanced braces/brackets outside strings: a cheap well-formedness check.
        assert_eq!(
            json_top_level_string(&format!("{{\"k\":1,\"d\":{j},\"s\":\"ok\"}}"), "s").as_deref(),
            Some("ok")
        );
    }

    #[test]
    fn attach_checks() {
        let host = SwimbleHostV1 {
            struct_size: std::mem::size_of::<SwimbleHostV1>() as u32,
            abi: sw::SWIMBLE_EXT_ABI_VERSION,
            host_version: 0,
            plugin_id: 1,
            granted_caps: 0,
            get_service: None,
            release: None,
            log: None,
        };
        let full = std::mem::size_of::<SwimblePluginV1>() as u32;
        assert_eq!(
            check_attach(&host, full).unwrap_err().0,
            sw::SWIMBLE_INVALID_ARG
        );
        let h2 = SwimbleHostV1 {
            abi: 2 << 16,
            ..host
        };
        assert_eq!(
            check_attach(&h2, full).unwrap_err().0,
            sw::SWIMBLE_UNSUPPORTED
        );
        let h3 = SwimbleHostV1 {
            struct_size: 16,
            ..host
        };
        assert_eq!(
            check_attach(&h3, full).unwrap_err().0,
            sw::SWIMBLE_UNSUPPORTED
        );
    }
}
