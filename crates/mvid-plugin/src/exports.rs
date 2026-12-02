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
//!
//! Swimble additionally calls `swimble_plugin_attach` ([`crate::swimble`])
//! between `mumble_registerAPIFunctions` and `mumble_init`. Then
//! `mumble_init` loads the in-process video engine
//! ([`crate::engine_loader`]) and points it at the worker's IPC endpoint
//! instead of preparing the companion app (no discovery file, no app
//! launches); if that fails it continues exactly as in Mumble and says so on
//! the plugin's Swimble settings page. Without attach (stock Mumble) nothing
//! of this runs.

use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::callbacks::Callbacks;
use crate::config::Config;
use crate::core::CoreConfig;
use crate::engine_loader::{self, Engine, LoadError};
use crate::ffi::{self, MumbleStringWrapper, mumble_version_t};
use crate::ffi_api::{self, FfiApi};
use crate::ffi_swimble as sw;
use crate::swimble::{self, HostRef};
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

/// How long `mumble_shutdown` waits for the Swimble engine (before the
/// worker). The engine's image is never unloaded, so threads it leaves
/// running past this point cannot lose their code.
pub const ENGINE_STOP_WAIT: Duration = Duration::from_millis(1000);

/// How long the running engine may be without an authenticated IPC
/// connection to the worker (after its start, or after losing it) before
/// the plugin gives up on it and falls back to the companion app: the
/// engine's own failures (no runtime, IPC refused, a panic) are
/// asynchronous and only show as a missing connection.
/// `MVID_ENGINE_CONNECT_GRACE_MS` overrides it (tests).
pub const ENGINE_CONNECT_GRACE: Duration = Duration::from_secs(10);
/// See [`ENGINE_CONNECT_GRACE`].
pub const ENGINE_CONNECT_GRACE_ENV: &str = "MVID_ENGINE_CONNECT_GRACE_MS";
/// How often the engine watchdog looks at the connection.
const WATCHDOG_POLL: Duration = Duration::from_millis(250);
/// Enabled inside Swimble while already connected: how long the
/// already-synchronized catch-up waits for the engine's IPC connection, so
/// the Core's server-sync chat line reports "ready" instead of telling the
/// user to start the companion app (the engine normally connects within
/// milliseconds of `mumble_init`).
pub const ENGINE_CATCH_UP_WAIT: Duration = Duration::from_secs(2);
/// How often the watchdog looks while that catch-up is pending.
const CATCH_UP_POLL: Duration = Duration::from_millis(10);

/// How the plugin runs.
#[derive(Debug, Clone, Copy)]
pub enum Mode {
    /// Stock Mumble (no attach): IPC + companion app, as always.
    Mumble,
    /// Swimble, engine running in-process.
    SwimbleEngine {
        /// The attached host.
        host: HostRef,
        /// The running engine.
        engine: Engine,
    },
    /// Swimble, but the engine is unavailable: companion app, as in Mumble.
    SwimbleFallback {
        /// The attached host.
        host: HostRef,
    },
}

struct PluginState {
    worker: Worker,
    callbacks: Arc<Callbacks<FfiApi>>,
    mode: Mode,
}

static STATE: Mutex<Option<PluginState>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<PluginState>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run `f`, converting a panic into `default` (never unwind into C).
pub(crate) fn guard<R>(name: &'static str, default: R, f: impl FnOnce() -> R) -> R {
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

/// Initialize: start logging and the worker (and, inside Swimble, the
/// engine). Called on Mumble's main thread after
/// `mumble_registerAPIFunctions`.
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
            let (worker, mode) = match swimble::attached_host() {
                None => match Worker::spawn(FfiApi, stock_worker_config(&config)) {
                    Ok(w) => (w, Mode::Mumble),
                    Err(e) => {
                        tracing::error!(error = %e, "could not start worker");
                        return ffi::MUMBLE_EC_GENERIC_ERROR;
                    }
                },
                Some(host) => match init_swimble(host, plugin_id, &config) {
                    Some(started) => started,
                    None => return ffi::MUMBLE_EC_GENERIC_ERROR,
                },
            };
            let callbacks = Arc::new(Callbacks::new(FfiApi, worker.input_sender()));
            // Inside Swimble with the engine, the watchdog runs the
            // already-synchronized catch-up once the engine is connected
            // (see ENGINE_CATCH_UP_WAIT).
            let deferred = matches!(mode, Mode::SwimbleEngine { .. })
                && start_watchdog(
                    worker.app_connected_flag(),
                    config,
                    Some(Arc::clone(&callbacks)),
                );
            *g = Some(PluginState {
                worker,
                callbacks: Arc::clone(&callbacks),
                mode,
            });
            (!deferred).then_some(callbacks)
        };
        // Enabled while already connected: catch up (main thread, inline API).
        if let Some(callbacks) = callbacks {
            callbacks.check_already_synced();
        }
        ffi::MUMBLE_STATUS_OK
    })
}

/// The worker configuration of stock Mumble (unchanged): discovery file,
/// `MVID_APP`, the app's autostart marker.
pub fn stock_worker_config(config: &Config) -> WorkerConfig {
    let defaults = CoreConfig::default();
    WorkerConfig {
        core: CoreConfig {
            autostart: config.autostart,
            autostart_flag: crate::config::autostart_flag_path(),
            seed: clock_seed(),
            initial_state_seq: unix_secs(),
            install_url: config.install_url.clone().or(defaults.install_url.clone()),
            ..defaults
        },
        socket_user: config.socket_user.clone(),
        app_path: config.app_path.clone(),
        discovery_dir: crate::discovery::default_dir(),
        ..WorkerConfig::default()
    }
}

/// The worker configuration when the Swimble engine is "the app": the same
/// IPC server, but no discovery file, no app path and never an app launch.
pub fn engine_worker_config(config: &Config) -> WorkerConfig {
    let mut cfg = stock_worker_config(config);
    cfg.core.autostart = Some(false);
    cfg.core.autostart_flag = None;
    cfg.app_path = None;
    cfg.discovery_dir = None;
    cfg
}

/// Inside Swimble: start the worker for the engine and the engine, or fall
/// back to the stock path (with the settings page). `None` only if no
/// worker could be started at all.
fn init_swimble(host: HostRef, plugin_id: u32, config: &Config) -> Option<(Worker, Mode)> {
    let loaded = missing_caps(host.granted_caps())
        .map_or_else(|| find_engine(host), |c| Err(LoadError::CapsNotGranted(c)));
    let reason = match loaded {
        Ok(engine) => match Worker::spawn(FfiApi, engine_worker_config(config)) {
            Ok(mut worker) => match start_engine(&engine, &worker, host, plugin_id) {
                Ok(()) => {
                    tracing::info!(
                        abi = format_args!("{:#x}", engine.abi()),
                        "Swimble engine started"
                    );
                    host.log(sw::SWIMBLE_LOG_INFO, "mvid: native video engine started");
                    return Some((worker, Mode::SwimbleEngine { host, engine }));
                }
                Err(e) => {
                    // Nothing has connected yet: this returns at once.
                    if !worker.shutdown(SHUTDOWN_WAIT) {
                        pin_library();
                    }
                    e
                }
            },
            Err(e) => {
                tracing::error!(error = %e, "could not start worker");
                return None;
            }
        },
        Err(e) => e,
    };
    tracing::warn!(reason = %reason, "native video unavailable; using the companion app");
    host.log(
        sw::SWIMBLE_LOG_WARN,
        &format!("mvid: native video unavailable: {reason}; using the mvid companion app"),
    );
    let status = host.show_fallback_page(&reason.to_string());
    if status != sw::SWIMBLE_OK {
        tracing::warn!(status, "could not show the fallback settings page");
    }
    match Worker::spawn(FfiApi, stock_worker_config(config)) {
        Ok(w) => Some((w, Mode::SwimbleFallback { host })),
        Err(e) => {
            tracing::error!(error = %e, "could not start worker");
            None
        }
    }
}

/// The engine draws everything through `swimble.ui` and `swimble.video`:
/// without both grants it would start but show nothing, so the companion
/// app takes over. `None` when both are granted.
pub fn missing_caps(granted: u64) -> Option<&'static str> {
    let ui = granted & sw::SWIMBLE_CAP_UI != 0;
    let video = granted & sw::SWIMBLE_CAP_VIDEO != 0;
    match (ui, video) {
        (true, true) => None,
        (false, true) => Some("ui"),
        (true, false) => Some("video"),
        (false, false) => Some("ui and video"),
    }
}

/// Whether the engine has been without an app connection for too long.
#[derive(Debug)]
pub struct ConnWatch {
    grace: Duration,
    last_up: Instant,
    ever: bool,
}

impl ConnWatch {
    /// Watch from `now` (the engine start).
    pub fn new(grace: Duration, now: Instant) -> Self {
        Self {
            grace,
            last_up: now,
            ever: false,
        }
    }

    /// One look at the connection; `Some(reason)` once the engine has to be
    /// given up.
    pub fn check(&mut self, up: bool, now: Instant) -> Option<&'static str> {
        if up {
            self.last_up = now;
            self.ever = true;
            return None;
        }
        (now.saturating_duration_since(self.last_up) >= self.grace).then_some(if self.ever {
            "the video engine stopped"
        } else {
            "the video engine did not connect"
        })
    }
}

struct Watchdog {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: JoinHandle<()>,
}

static WATCHDOG: Mutex<Option<Watchdog>> = Mutex::new(None);

fn watchdog_slot() -> MutexGuard<'static, Option<Watchdog>> {
    WATCHDOG.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the deferred already-synchronized catch-up should run now: the
/// engine is connected, or it has had [`ENGINE_CATCH_UP_WAIT`].
pub fn catch_up_due(app_up: bool, waited: Duration) -> bool {
    app_up || waited >= ENGINE_CATCH_UP_WAIT
}

/// Watch the engine's IPC connection; see [`ENGINE_CONNECT_GRACE`]. With
/// `catch_up`, also run its `check_already_synced` once [`catch_up_due`].
/// Returns whether the watchdog runs (else the caller catches up itself).
fn start_watchdog(
    app_up: Arc<AtomicBool>,
    config: Config,
    catch_up: Option<Arc<Callbacks<FfiApi>>>,
) -> bool {
    let grace = std::env::var(ENGINE_CONNECT_GRACE_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(ENGINE_CONNECT_GRACE, Duration::from_millis);
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let flag = Arc::clone(&stop);
    let spawned = std::thread::Builder::new()
        .name("mvid-engine-watch".into())
        .spawn(move || {
            let started = Instant::now();
            let mut watch = ConnWatch::new(grace, started);
            let mut catch_up = catch_up;
            loop {
                {
                    let poll = if catch_up.is_some() {
                        CATCH_UP_POLL
                    } else {
                        WATCHDOG_POLL
                    };
                    let (m, cv) = &*flag;
                    let g = m.lock().unwrap_or_else(|e| e.into_inner());
                    let (g, _) = cv
                        .wait_timeout_while(g, poll, |stopped| !*stopped)
                        .unwrap_or_else(|e| e.into_inner());
                    if *g {
                        return;
                    }
                }
                let up = app_up.load(Ordering::Acquire);
                if catch_up_due(up, started.elapsed())
                    && let Some(callbacks) = catch_up.take()
                {
                    guard("engine catch-up", (), || callbacks.check_already_synced());
                }
                if let Some(reason) = watch.check(up, Instant::now()) {
                    guard("engine watchdog", (), || engine_failed(&config, reason));
                    return;
                }
            }
        });
    match spawned {
        Ok(thread) => {
            *watchdog_slot() = Some(Watchdog { stop, thread });
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not start the engine watchdog");
            false
        }
    }
}

/// Stop the watchdog; waits for a fallback it is in the middle of.
fn stop_watchdog() {
    let Some(w) = watchdog_slot().take() else {
        return;
    };
    {
        let (m, cv) = &*w.stop;
        *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }
    let _ = w.thread.join();
}

/// The running engine failed after its start: stop it and switch to the
/// stock path (companion app, discovery file, autostart as configured) with
/// the fallback page, as if it had never loaded. Runs on the watchdog
/// thread; no lock is held while waiting. Events from Mumble while the
/// state is empty are dropped; the new worker catches up from a snapshot
/// like a plugin enabled while connected.
fn engine_failed(config: &Config, reason: &str) {
    let old = {
        let mut g = state();
        if !matches!(g.as_ref().map(|s| s.mode), Some(Mode::SwimbleEngine { .. })) {
            return;
        }
        g.take()
    };
    let Some(mut old) = old else { return };
    let Mode::SwimbleEngine { host, engine } = old.mode else {
        return;
    };
    tracing::warn!(
        reason,
        "native video failed; switching to the companion app"
    );
    drop(old.callbacks);
    if !engine.stop(ENGINE_STOP_WAIT) {
        tracing::warn!("Swimble engine did not stop in time; detached");
    }
    if !old.worker.shutdown(SHUTDOWN_WAIT) {
        pin_library();
    }
    host.log(
        sw::SWIMBLE_LOG_WARN,
        &format!("mvid: native video unavailable: {reason}; using the mvid companion app"),
    );
    let status = host.show_fallback_page(reason);
    if status != sw::SWIMBLE_OK {
        tracing::warn!(status, "could not show the fallback settings page");
    }
    let worker = match Worker::spawn(FfiApi, stock_worker_config(config)) {
        Ok(w) => w,
        Err(e) => {
            tracing::error!(error = %e, "could not start worker");
            return;
        }
    };
    let callbacks = Arc::new(Callbacks::new(FfiApi, worker.input_sender()));
    *state() = Some(PluginState {
        worker,
        callbacks: Arc::clone(&callbacks),
        mode: Mode::SwimbleFallback { host },
    });
    callbacks.check_already_synced();
}

/// Locate and load the engine for `host`.
fn find_engine(host: HostRef) -> Result<Engine, LoadError> {
    let over = std::env::var(engine_loader::ENGINE_ENV).ok();
    let bundle = host.bundle_dir();
    let image = engine_loader::plugin_image_path();
    let path = engine_loader::locate(over.as_deref(), bundle.as_deref(), image.as_deref())?;
    tracing::info!(path = %path.display(), "loading Swimble engine");
    engine_loader::load(&path)
}

/// Hand the worker's launch target (what the companion app would get) to
/// the engine. Asynchronous: the engine connects on its own threads.
fn start_engine(
    engine: &Engine,
    worker: &Worker,
    host: HostRef,
    plugin_id: u32,
) -> Result<(), LoadError> {
    let target = worker.launch_target().ok_or(LoadError::NoIpc)?;
    let url = CString::new(target.to_url()).map_err(|_| LoadError::NoIpc)?;
    let version = CString::new(env!("CARGO_PKG_VERSION")).unwrap_or_default();
    let init = mvid_engine_abi::MvidEngineInit {
        struct_size: mvid_engine_abi::MvidEngineInit::SIZE,
        abi: mvid_engine_abi::MVID_ENGINE_ABI_VERSION,
        launch_url: url.as_ptr(),
        host: host.as_ptr().cast(),
        host_pid: std::process::id(),
        plugin_id,
        plugin_version: version.as_ptr(),
    };
    engine.start(&init)
}

/// A Swimble event (on plugin-main) for the running engine, if any.
///
/// # Safety
/// `event` is the host's `const SwimbleEvent *`, within `on_host_event`.
pub(crate) unsafe fn forward_host_event(event: *const c_void) {
    let engine = match state().as_ref().map(|s| s.mode) {
        Some(Mode::SwimbleEngine { engine, .. }) => engine,
        _ => return,
    };
    // SAFETY: see the function docs.
    unsafe { engine.on_host_event(event) };
}

/// The current mode (`None` before `mumble_init` / after `mumble_shutdown`).
pub fn current_mode() -> Option<Mode> {
    state().as_ref().map(|s| s.mode)
}

/// Stop the worker (bounded wait) and release everything.
#[unsafe(no_mangle)]
pub extern "C" fn mumble_shutdown() {
    guard("mumble_shutdown", (), || {
        tracing::info!("mvid-plugin shutdown");
        // From here on the worker's API calls fail fast instead of queueing to
        // the main thread (which is busy running this function).
        ffi_api::set_enabled(false);
        // Before taking the state: a fallback in progress finishes first.
        stop_watchdog();
        let taken = state().take();
        if let Some(mut s) = taken {
            drop(s.callbacks);
            match s.mode {
                Mode::Mumble => {}
                Mode::SwimbleEngine { engine, .. } => {
                    // First, so the engine says Bye to the still running worker.
                    if engine.stop(ENGINE_STOP_WAIT) {
                        tracing::info!("Swimble engine stopped");
                    } else {
                        tracing::warn!("Swimble engine did not stop in time; detached");
                    }
                }
                Mode::SwimbleFallback { host } => host.clear_fallback_page(),
            }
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

    #[test]
    fn catch_up_waits_for_the_engine_briefly() {
        assert!(!catch_up_due(false, Duration::ZERO));
        assert!(catch_up_due(true, Duration::ZERO));
        assert!(!catch_up_due(
            false,
            ENGINE_CATCH_UP_WAIT - Duration::from_millis(1)
        ));
        assert!(catch_up_due(false, ENGINE_CATCH_UP_WAIT));
        // Well inside the watchdog's grace: the fallback never races it.
        assert!(ENGINE_CATCH_UP_WAIT < ENGINE_CONNECT_GRACE);
    }

    #[test]
    fn conn_watch_gives_up_after_the_grace() {
        let t0 = Instant::now();
        let g = Duration::from_secs(10);
        let mut w = ConnWatch::new(g, t0);
        assert_eq!(w.check(false, t0 + Duration::from_secs(9)), None);
        assert_eq!(
            w.check(false, t0 + g),
            Some("the video engine did not connect")
        );
        let mut w = ConnWatch::new(g, t0);
        assert_eq!(w.check(true, t0 + Duration::from_secs(5)), None);
        // Measured from the last time it was up.
        assert_eq!(w.check(false, t0 + Duration::from_secs(14)), None);
        assert_eq!(w.check(true, t0 + Duration::from_secs(60)), None);
        assert_eq!(
            w.check(false, t0 + Duration::from_secs(70)),
            Some("the video engine stopped")
        );
    }

    fn wrapper_str(w: MumbleStringWrapper) -> String {
        // SAFETY: static strings with the given size.
        let bytes = unsafe { std::slice::from_raw_parts(w.data as *const u8, w.size) };
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn engine_needs_ui_and_video_grants() {
        let both = sw::SWIMBLE_CAP_UI | sw::SWIMBLE_CAP_VIDEO;
        assert_eq!(missing_caps(both), None);
        assert_eq!(missing_caps(sw::SWIMBLE_CAP_ALL_V1), None);
        assert_eq!(missing_caps(sw::SWIMBLE_CAP_VIDEO), Some("ui"));
        assert_eq!(missing_caps(sw::SWIMBLE_CAP_UI), Some("video"));
        assert_eq!(missing_caps(0), Some("ui and video"));
        assert_eq!(
            missing_caps(sw::SWIMBLE_CAP_ALL_V1 & !sw::SWIMBLE_CAP_UI),
            Some("ui")
        );
    }

    #[test]
    fn engine_config_differs_from_stock_only_where_intended() {
        let config = Config::from_lookup(|k| match k {
            "MVID_AUTOSTART" => Some("1".into()),
            "MVID_APP" => Some("/x/mvid-app".into()),
            "USER" => Some("bob".into()),
            "MVID_INSTALL_URL" => Some("https://example.org/mvid".into()),
            _ => None,
        });
        let stock = stock_worker_config(&config);
        assert_eq!(stock.core.autostart, Some(true));
        assert_eq!(
            stock.app_path.as_deref(),
            Some(std::path::Path::new("/x/mvid-app"))
        );
        assert_eq!(stock.socket_user, "bob");
        assert_eq!(stock.discovery_dir, crate::discovery::default_dir());
        assert_eq!(
            stock.core.autostart_flag,
            crate::config::autostart_flag_path()
        );
        let engine = engine_worker_config(&config);
        assert_eq!(engine.core.autostart, Some(false), "never launch the app");
        assert_eq!(engine.core.autostart_flag, None);
        assert_eq!(engine.app_path, None);
        assert_eq!(engine.discovery_dir, None, "no discovery file");
        assert_eq!(engine.socket_user, stock.socket_user);
        assert_eq!(engine.max_instances, stock.max_instances);
        assert_eq!(engine.auth_timeout, stock.auth_timeout);
        assert_eq!(engine.core.install_url, stock.core.install_url);
        assert_eq!(engine.core.mumble_pid, std::process::id());
    }

    #[test]
    fn swimble_exports_have_the_header_signatures() {
        let _: crate::ffi_swimble::swimble_plugin_abi_version_fn = {
            unsafe extern "C" fn f() -> u32 {
                crate::swimble::swimble_plugin_abi_version()
            }
            f
        };
        let _: crate::ffi_swimble::swimble_plugin_attach_fn = crate::swimble::swimble_plugin_attach;
        assert_eq!(
            crate::swimble::swimble_plugin_abi_version(),
            crate::ffi_swimble::SWIMBLE_EXT_ABI_VERSION
        );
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
