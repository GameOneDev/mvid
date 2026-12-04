//! mvid's video engine for Swimble (`swimble/libmvid_engine.dylib`).
//!
//! Stock Mumble never loads this library: there the mvid plugin talks to the
//! separate companion app (`mvid-app`) over its local IPC socket. Inside
//! Swimble the plugin detects the Swimble host (`swimble_plugin_attach`
//! before `mumble_init`), loads this engine from its bundle and calls
//! [`mvid_engine_start`] with the launch URL the companion app would have
//! received. The engine then runs mvid-app's controller in-process
//! (`mvid-app` without its `gui`/`updater` features), connected to the
//! plugin's worker as "the app" over the same authenticated IPC, so every
//! wire message, the plugin core and interop with stock mvid users (P2P and
//! through `mvid-bridge`) are unchanged.
//!
//! Everything the companion app shows is in Swimble instead:
//! * settings, the HUD's Share Screen / Camera / Stop and viewer count, the
//!   user menu's Watch screen / Watch camera, the viewer window with per-tile
//!   volume, a status chip ([`ui_bridge`], `sui/1` trees through
//!   `swimble.ui`);
//! * direct-connection consent, bridge trust and relaying questions
//!   ([`prompts`], `swimble.prompts`);
//! * decoded video on Swimble's video surfaces ([`surface_sink`],
//!   `swimble.video`); hidden surfaces pause decoding;
//! * settings in `swimble.storage`, the TURN password in Swimble's Keychain
//!   ([`store`]);
//! * the sharing chip while mvid captures ([`capture`],
//!   `swimble.capture` `declare_capture_active`).
//!
//! The C ABI is `crates/mvid-engine-abi/mvid_engine.h`; only its four
//! `mvid_engine_*` functions are exported (`build.rs`). There is exactly one
//! libwebrtc in the process: this library's (Swimble never links one, and
//! the plugin refuses to load the engine when an `RTCPeerConnectionFactory`
//! class already exists).

pub mod capture;
pub mod engine;
pub mod ffi;
pub mod host;
pub mod log;
pub mod prompts;
pub mod store;
pub mod sui;
pub mod surface_sink;
pub mod ui_bridge;

use std::ffi::{CStr, c_char, c_void};
use std::time::Duration;

use mvid_engine_abi::{
    MVID_ENGINE_ABI_MAJOR, MVID_ENGINE_ABI_VERSION, MVID_ENGINE_ERR_ABI, MVID_ENGINE_ERR_INTERNAL,
    MVID_ENGINE_ERR_INVALID_ARG, MvidEngineInit, abi_major_of,
};
use mvid_proto::launch::LaunchTarget;

/// Run `f`, turning a panic into `on_panic` (nothing unwinds into C).
fn guard<T>(on_panic: T, f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(on_panic)
}

/// `MVID_ENGINE_ABI_VERSION`.
#[unsafe(no_mangle)]
pub extern "C" fn mvid_engine_abi() -> u32 {
    MVID_ENGINE_ABI_VERSION
}

/// Start the engine; returns once its thread runs (see `mvid_engine.h`).
///
/// # Safety
/// `init` must be NULL or point to a valid `MvidEngineInit` whose strings are
/// NUL-terminated and whose `host` is the `SwimbleHostV1` from attach.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mvid_engine_start(init: *const MvidEngineInit) -> i32 {
    guard(MVID_ENGINE_ERR_INTERNAL, || {
        // SAFETY: see the function docs.
        let Some(init) = (unsafe { init.as_ref() }) else {
            return MVID_ENGINE_ERR_INVALID_ARG;
        };
        if abi_major_of(init.abi) != MVID_ENGINE_ABI_MAJOR
            || (init.struct_size as usize) < std::mem::size_of::<MvidEngineInit>()
        {
            return MVID_ENGINE_ERR_ABI;
        }
        let cstr = |p: *const c_char| -> Option<String> {
            // SAFETY: NUL-terminated per the header, borrowed for the call.
            (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
        };
        let Some(launch) = cstr(init.launch_url)
            .as_deref()
            .and_then(LaunchTarget::parse_url)
        else {
            return MVID_ENGINE_ERR_INVALID_ARG;
        };
        if host::check_host_table(init.host).is_err() {
            return MVID_ENGINE_ERR_INVALID_ARG;
        }
        engine::start(engine::StartArgs {
            launch,
            host: init.host,
            host_pid: init.host_pid,
            plugin_id: init.plugin_id,
            plugin_version: cstr(init.plugin_version).unwrap_or_default(),
        })
    })
}

/// Queue a Swimble event for the engine (never blocks).
///
/// # Safety
/// `event` must be NULL or a valid `SwimbleEvent` for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mvid_engine_on_host_event(event: *const c_void) {
    guard((), || {
        // SAFETY: see the function docs.
        if let Some(ev) = unsafe { engine::OwnedEvent::copy(event.cast()) } {
            engine::on_event(ev);
        }
    })
}

/// Stop the engine, waiting at most `timeout_ms`.
#[unsafe(no_mangle)]
pub extern "C" fn mvid_engine_stop(timeout_ms: u32) -> i32 {
    guard(MVID_ENGINE_ERR_INTERNAL, || {
        engine::stop(Duration::from_millis(u64::from(timeout_ms)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mvid_engine_abi as abi;

    /// The exports have exactly the types the plugin loads them as.
    #[test]
    fn exports_match_the_abi() {
        let _: abi::mvid_engine_abi_fn = mvid_engine_abi;
        let _: abi::mvid_engine_start_fn = mvid_engine_start;
        let _: abi::mvid_engine_on_host_event_fn = mvid_engine_on_host_event;
        let _: abi::mvid_engine_stop_fn = mvid_engine_stop;
        assert!(abi::compatible(mvid_engine_abi()));
    }

    #[test]
    fn start_rejects_bad_arguments() {
        // SAFETY: NULL and well-formed structs only.
        unsafe {
            assert_eq!(
                mvid_engine_start(std::ptr::null()),
                MVID_ENGINE_ERR_INVALID_ARG
            );
            let mut init = MvidEngineInit {
                struct_size: MvidEngineInit::SIZE,
                abi: 2 << 16,
                launch_url: c"mvid://x".as_ptr(),
                host: std::ptr::null(),
                host_pid: 1,
                plugin_id: 1,
                plugin_version: std::ptr::null(),
            };
            assert_eq!(mvid_engine_start(&init), MVID_ENGINE_ERR_ABI);
            init.abi = MVID_ENGINE_ABI_VERSION;
            assert_eq!(mvid_engine_start(&init), MVID_ENGINE_ERR_INVALID_ARG);
        }
        assert_eq!(
            mvid_engine_stop(10),
            abi::MVID_ENGINE_OK,
            "stop without start"
        );
    }
}
