//! The C ABI Mumble loads: `mumble_*` exports.
//!
//! Every export wraps its body in `catch_unwind` so a panic never unwinds into
//! Mumble; bodies only forward to [`Callbacks`] / [`Worker`].
//!
//! Plugin lifecycle (Mumble 1.4+): `mumble_setMumbleInfo` →
//! `mumble_getAPIVersion` → `mumble_registerAPIFunctions` → `mumble_init` …
//! callbacks … `mumble_shutdown`. Disabling and re-enabling the plugin calls
//! `mumble_shutdown` / `mumble_init` again on the same loaded library, so all
//! global state is re-creatable.

use std::ffi::{CStr, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::callbacks::Callbacks;
use crate::config::Config;
use crate::core::CoreConfig;
use crate::ffi::{self, MumbleStringWrapper, mumble_version_t};
use crate::ffi_api::{self, FfiApi};
use crate::util::{clock_seed, pin_library, unix_secs};
use crate::worker::{Worker, WorkerConfig};
use crate::{logging, plugin_version};

/// How long `mumble_shutdown` waits for the worker before detaching it.
///
/// Budget: an in-flight cross-thread API call cannot be served while this
/// function occupies Mumble's main thread, so it blocks until Mumble's
/// ~800 ms request timeout. The worker's shutdown tail (telling the app,
/// flushing, stopping the runtime) is bounded by the deadline passed with the
/// shutdown signal, so it fits in the remainder. Should the worker still miss
/// the deadline (e.g. starved of CPU), the library is pinned so unloading it
/// cannot pull code out from under the detached thread.
const SHUTDOWN_WAIT: Duration = Duration::from_millis(900);

struct PluginState {
    worker: Worker,
    callbacks: Arc<Callbacks<FfiApi>>,
}

static STATE: Mutex<Option<PluginState>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<PluginState>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run `f`, converting a panic into `default` (never unwind into C).
fn guard<R>(name: &'static str, default: R, f: impl FnOnce() -> R) -> R {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(_) => {
            tracing::error!(export = name, "panic caught at the FFI boundary");
            default
        }
    }
}

/// Run `f` with the active callbacks (cloned out of the lock first).
fn with_callbacks<R: Copy>(
    name: &'static str,
    default: R,
    f: impl FnOnce(&Callbacks<FfiApi>) -> R,
) -> R {
    guard(name, default, || {
        let cb = state().as_ref().map(|s| Arc::clone(&s.callbacks));
        match cb {
            Some(cb) => f(&cb),
            None => default,
        }
    })
}

const fn static_string(s: &'static CStr) -> MumbleStringWrapper {
    MumbleStringWrapper {
        data: s.as_ptr(),
        size: s.count_bytes(),
        needsReleasing: false,
    }
}

// ------------------------------------------------------------------ mandatory

/// Initialize: start logging and the worker. Called on Mumble's main thread
/// after `mumble_registerAPIFunctions`.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_init(plugin_id: ffi::mumble_plugin_id_t) -> ffi::mumble_error_t {
    guard("mumble_init", ffi::MUMBLE_EC_GENERIC_ERROR, || {
        let log = logging::init();
        tracing::info!(
            plugin_id,
            version = env!("CARGO_PKG_VERSION"),
            ?log,
            "mvid-plugin init"
        );
        ffi_api::set_plugin_id(plugin_id);
        ffi_api::set_enabled(true);
        if !ffi_api::has_table() {
            tracing::warn!("no API table registered before init");
        }
        let callbacks = {
            let mut g = state();
            if g.is_some() {
                tracing::warn!("mumble_init called while already initialized");
                return ffi::MUMBLE_STATUS_OK;
            }
            let config = Config::from_env();
            let defaults = CoreConfig::default();
            let cfg = WorkerConfig {
                core: CoreConfig {
                    autostart: config.autostart,
                    autostart_flag: crate::config::autostart_flag_path(),
                    seed: clock_seed(),
                    initial_state_seq: unix_secs(),
                    install_url: config.install_url.or(defaults.install_url.clone()),
                    ..defaults
                },
                socket_user: config.socket_user,
                app_path: config.app_path,
                discovery_dir: crate::discovery::default_dir(),
                ..WorkerConfig::default()
            };
            let worker = match Worker::spawn(FfiApi, cfg) {
                Ok(w) => w,
                Err(e) => {
                    tracing::error!(error = %e, "could not start worker");
                    return ffi::MUMBLE_EC_GENERIC_ERROR;
                }
            };
            let callbacks = Arc::new(Callbacks::new(FfiApi, worker.input_sender()));
            *g = Some(PluginState {
                worker,
                callbacks: Arc::clone(&callbacks),
            });
            callbacks
        };
        // Enabled while already connected: catch up (main thread, inline API).
        callbacks.check_already_synced();
        ffi::MUMBLE_STATUS_OK
    })
}

/// Stop the worker (bounded wait) and release everything.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_shutdown() {
    guard("mumble_shutdown", (), || {
        tracing::info!("mvid-plugin shutdown");
        // From here on the worker's API calls fail fast instead of queueing to
        // the main thread (which is busy running this function).
        ffi_api::set_enabled(false);
        let taken = state().take();
        if let Some(mut s) = taken {
            drop(s.callbacks);
            let stopped = s.worker.shutdown(SHUTDOWN_WAIT);
            if stopped {
                tracing::info!("worker shutdown complete");
            } else {
                // The detached thread still executes code from this image.
                let pinned = pin_library();
                tracing::warn!(pinned, "worker detached; library pinned in memory");
            }
        }
    })
}

/// Plugin name (static).
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getName() -> MumbleStringWrapper {
    static_string(c"mvid")
}

/// Plugin API version this plugin is written against: 1.2.0.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getAPIVersion() -> mumble_version_t {
    ffi::MUMBLE_PLUGIN_API_VERSION
}

/// Copy Mumble's API function table (the pointer must not be kept).
///
/// # Safety
/// Mumble passes a pointer to a `MumbleAPI_v_1_2_x` (we returned API 1.2.0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mumble_registerAPIFunctions(api: *mut c_void) {
    guard("mumble_registerAPIFunctions", (), || {
        // SAFETY: see function docs.
        unsafe { ffi_api::register_table(api) };
    })
}

/// Frees a string handed out with `needsReleasing` (only
/// `mumble_getUpdateDownloadURL` does); any other pointer is ignored.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_releaseResource(pointer: *const c_void) {
    guard("mumble_releaseResource", (), || {
        crate::update::release(pointer)
    })
}

// -------------------------------------------------------------------- general

/// Informational: the Mumble client's versions.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_setMumbleInfo(
    mumble_version: mumble_version_t,
    mumble_api_version: mumble_version_t,
    minimum_expected_api_version: mumble_version_t,
) {
    guard("mumble_setMumbleInfo", (), || {
        logging::init();
        tracing::info!(
            mumble = %fmt_version(mumble_version),
            api = %fmt_version(mumble_api_version),
            min_api = %fmt_version(minimum_expected_api_version),
            "Mumble info"
        );
    })
}

/// Plugin version (from Cargo).
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getVersion() -> mumble_version_t {
    plugin_version()
}

/// Plugin author.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getAuthor() -> MumbleStringWrapper {
    static_string(c"mvid contributors")
}

/// Plugin description.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getDescription() -> MumbleStringWrapper {
    static_string(
        c"Camera video and screen sharing for people in the same Mumble channel (companion app: mvid).",
    )
}

/// No positional audio, no audio processing.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getFeatures() -> u32 {
    ffi::MUMBLE_FEATURE_NONE
}

/// Nothing to deactivate.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_deactivateFeatures(_features: u32) -> u32 {
    ffi::MUMBLE_FEATURE_NONE
}

/// Plugin-functions interface version (what the C header's default
/// implementation returns: 1.1.0).
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getPluginFunctionsVersion() -> mumble_version_t {
    ffi::MUMBLE_PLUGIN_FUNCTIONS_VERSION
}

// ------------------------------------------------------------------ callbacks

/// Network thread: flips state only.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_onServerConnected(connection: ffi::mumble_connection_t) {
    with_callbacks("mumble_onServerConnected", (), |cb| {
        cb.on_server_connected(connection)
    })
}

/// Network thread: flips state only.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_onServerDisconnected(connection: ffi::mumble_connection_t) {
    with_callbacks("mumble_onServerDisconnected", (), |cb| {
        cb.on_server_disconnected(connection)
    })
}

/// Main thread: gathers the server state.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_onServerSynchronized(connection: ffi::mumble_connection_t) {
    with_callbacks("mumble_onServerSynchronized", (), |cb| {
        cb.on_server_synchronized(connection)
    })
}

/// Main thread.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_onChannelEntered(
    connection: ffi::mumble_connection_t,
    user_id: ffi::mumble_userid_t,
    previous_channel_id: ffi::mumble_channelid_t,
    new_channel_id: ffi::mumble_channelid_t,
) {
    with_callbacks("mumble_onChannelEntered", (), |cb| {
        cb.on_channel_entered(connection, user_id, previous_channel_id, new_channel_id)
    })
}

/// Main thread.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_onChannelExited(
    connection: ffi::mumble_connection_t,
    user_id: ffi::mumble_userid_t,
    channel_id: ffi::mumble_channelid_t,
) {
    with_callbacks("mumble_onChannelExited", (), |cb| {
        cb.on_channel_exited(connection, user_id, channel_id)
    })
}

/// Main thread.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_onUserAdded(
    connection: ffi::mumble_connection_t,
    user_id: ffi::mumble_userid_t,
) {
    with_callbacks("mumble_onUserAdded", (), |cb| {
        cb.on_user_added(connection, user_id)
    })
}

/// Main thread.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_onUserRemoved(
    connection: ffi::mumble_connection_t,
    user_id: ffi::mumble_userid_t,
) {
    with_callbacks("mumble_onUserRemoved", (), |cb| {
        cb.on_user_removed(connection, user_id)
    })
}

/// Main thread. Returns `true` only for `mvid/` data ids.
///
/// # Safety
/// Mumble passes `data_length` readable bytes at `data` (or null with length
/// 0) and a NUL-terminated `data_id`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mumble_onReceiveData(
    connection: ffi::mumble_connection_t,
    sender: ffi::mumble_userid_t,
    data: *const u8,
    data_length: usize,
    data_id: *const c_char,
) -> bool {
    guard("mumble_onReceiveData", false, || {
        if data_id.is_null() || (data.is_null() && data_length > 0) {
            return false;
        }
        // SAFETY: Mumble passes a NUL-terminated id.
        let Ok(id) = unsafe { CStr::from_ptr(data_id) }.to_str() else {
            return false;
        };
        if !id.starts_with(mvid_proto::DATA_ID_PREFIX) {
            return false;
        }
        let bytes: &[u8] = if data_length == 0 {
            &[]
        } else {
            // SAFETY: Mumble guarantees `data_length` readable bytes.
            unsafe { std::slice::from_raw_parts(data, data_length) }
        };
        with_callbacks("mumble_onReceiveData", true, |cb| {
            cb.on_receive_data(connection, sender, bytes, id)
        })
    })
}

// ---------------------------------------------------------------- updates

/// Whether a newer plugin release exists on GitHub. Called by Mumble's plugin
/// updater (only with "Automatically download and install plugin updates"
/// on), possibly without `mumble_init`: touches no plugin state. Blocks at
/// most a few seconds (`update::CHECK_TIMEOUT`).
#[unsafe(no_mangle)]
pub extern "C" fn mumble_hasUpdate() -> bool {
    guard("mumble_hasUpdate", false, crate::update::has_update)
}

/// The `.mumble_plugin` URL found by `mumble_hasUpdate` (released through
/// `mumble_releaseResource`), or an empty string.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getUpdateDownloadURL() -> MumbleStringWrapper {
    guard(
        "mumble_getUpdateDownloadURL",
        static_string(c""),
        crate::update::download_url_wrapper,
    )
}

fn fmt_version(v: mumble_version_t) -> String {
    format!("{}.{}.{}", v.major, v.minor, v.patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrapper_str(w: MumbleStringWrapper) -> String {
        // SAFETY: static strings with the given size.
        let bytes = unsafe { std::slice::from_raw_parts(w.data as *const u8, w.size) };
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn static_metadata() {
        let n = mumble_getName();
        assert!(!n.needsReleasing);
        assert_eq!(wrapper_str(n), "mvid");
        assert!(wrapper_str(mumble_getDescription()).contains("screen sharing"));
        assert!(!wrapper_str(mumble_getAuthor()).is_empty());
        let v = mumble_getAPIVersion();
        assert_eq!((v.major, v.minor, v.patch), (1, 2, 0));
        assert_eq!(mumble_getFeatures(), ffi::MUMBLE_FEATURE_NONE);
        let pv = mumble_getVersion();
        assert_eq!(fmt_version(pv), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn update_exports_have_the_header_signatures() {
        // MumblePlugin.h: `bool mumble_hasUpdate()`,
        // `struct MumbleStringWrapper mumble_getUpdateDownloadURL()`,
        // `void mumble_releaseResource(const void *)`.
        let _: extern "C" fn() -> bool = mumble_hasUpdate;
        let _: extern "C" fn() -> MumbleStringWrapper = mumble_getUpdateDownloadURL;
        let _: extern "C" fn(*const c_void) = mumble_releaseResource;
    }

    #[test]
    fn update_url_export_without_init() {
        let _g = crate::update::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(state().is_none());
        // No check ran: empty static string, nothing to release.
        crate::update::clear_cache_for_test();
        let w = mumble_getUpdateDownloadURL();
        assert!(!w.needsReleasing);
        assert_eq!(w.size, 0);
        mumble_releaseResource(w.data as *const c_void);

        // A cached "no update" answers without the network.
        crate::update::set_cache_for_test(None);
        assert!(!mumble_hasUpdate());

        let url =
            "https://github.com/GameOneDev/mvid/releases/download/v9.9.9/mvid-9.9.9.mumble_plugin";
        crate::update::set_cache_for_test(Some(url));
        assert!(mumble_hasUpdate());
        let before = crate::update::owned_count_for_test();
        let w = mumble_getUpdateDownloadURL();
        assert!(w.needsReleasing);
        assert_eq!(wrapper_str(w), url);
        mumble_releaseResource(w.data as *const c_void);
        mumble_releaseResource(w.data as *const c_void);
        assert_eq!(crate::update::owned_count_for_test(), before);
        crate::update::clear_cache_for_test();
    }

    #[test]
    fn receive_data_filters_without_state() {
        let id = c"mvid/hello";
        let other = c"other/x";
        // SAFETY: valid pointers.
        unsafe {
            assert!(!mumble_onReceiveData(
                1,
                2,
                [1u8].as_ptr(),
                1,
                other.as_ptr()
            ));
            // No plugin state: mvid data is still claimed (it is ours).
            assert!(mumble_onReceiveData(1, 2, [1u8].as_ptr(), 1, id.as_ptr()));
            assert!(!mumble_onReceiveData(
                1,
                2,
                std::ptr::null(),
                4,
                id.as_ptr()
            ));
            assert!(!mumble_onReceiveData(
                1,
                2,
                std::ptr::null(),
                0,
                std::ptr::null()
            ));
        }
    }
}
