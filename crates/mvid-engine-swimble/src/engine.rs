//! Engine lifecycle: start (asynchronous), host events, stop (bounded).
//!
//! `mvid_engine_start` validates its arguments and spawns the `mvid-engine`
//! thread; everything else happens there, never on Swimble's plugin-main:
//!
//! 1. find the services, route logs to the host, build the engine's own
//!    tokio runtime;
//! 2. load the settings from Swimble ([`crate::store`]);
//! 3. start mvid-app's controller (`core::spawn_with`) with the plugin
//!    worker's launch target, so it connects to the worker's authenticated
//!    IPC socket as "the app" with mvid-app's unchanged `IpcClient` (link
//!    v1), with the [`SurfaceSink`] for video, a view observer, Swimble's
//!    stores and no "start with Mumble";
//! 4. run the host loop: every new view model is rendered into the Swimble
//!    UI ([`UiBridge`]), prompts ([`Prompts`]) and the sharing chip
//!    ([`CaptureChip`]); host events (queued by `mvid_engine_on_host_event`)
//!    become controller commands.
//!
//! `mvid_engine_stop` asks the loop to quit and waits up to its timeout:
//! the controller quits (bounded), surfaces end, trees and chips are
//! removed, a prompt on screen is withdrawn, the runtime shuts down.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mvid_app::config::Config;
use mvid_app::core::{self, CoreHandle, CoreOptions, HostOptions, UiCommand, ViewModel};
use mvid_app::store::{ConfigStore, TokenStore, load_config};
use mvid_engine_abi::{
    MVID_ENGINE_ERR_INTERNAL, MVID_ENGINE_ERR_RUNNING, MVID_ENGINE_ERR_TIMEOUT, MVID_ENGINE_OK,
};
use mvid_proto::launch::LaunchTarget;
use parking_lot::{Condvar, Mutex};
use serde_json::json;

use crate::capture::CaptureChip;
use crate::ffi::*;
use crate::host::HostApi;
use crate::prompts::Prompts;
use crate::store::{SwimbleConfigStore, SwimbleTokenStore};
use crate::surface_sink::SurfaceSink;
use crate::ui_bridge::{Action, HostOp, RenderCtx, UiBridge, UiEvent};

/// Retry interval of refused prompts (rate limit) while idle.
const TICK: Duration = Duration::from_secs(1);
/// `MVID_ENGINE_TEST_PATTERN=1`: share the synthetic test pattern instead of
/// the screen (tests and demos without screen-recording permission).
const TEST_PATTERN_ENV: &str = "MVID_ENGINE_TEST_PATTERN";

/// What `mvid_engine_start` hands the engine thread.
pub struct StartArgs {
    pub launch: LaunchTarget,
    /// The `SwimbleHostV1` (checked with `host::check_host_table`).
    pub host: *const c_void,
    pub host_pid: u32,
    pub plugin_id: u32,
    pub plugin_version: String,
}

// SAFETY: the host table is valid for the life of the process and its
// functions may be called from any thread.
unsafe impl Send for StartArgs {}

/// A host event, copied out of the borrowed `SwimbleEvent`.
#[derive(Clone, Debug, PartialEq)]
pub struct OwnedEvent {
    pub kind: u32,
    pub connection: i32,
    pub id: u64,
    pub value: i64,
    pub json: String,
}

impl OwnedEvent {
    /// # Safety
    /// `ev` must point to a valid `SwimbleEvent` for the duration of the call.
    pub unsafe fn copy(ev: *const SwimbleEvent) -> Option<Self> {
        // SAFETY: see the function docs.
        let e = unsafe { ev.as_ref()? };
        if (e.struct_size as usize) < std::mem::offset_of!(SwimbleEvent, data) {
            return None;
        }
        // SAFETY: the host passes `len` readable bytes.
        let json = String::from_utf8_lossy(unsafe { e.json.as_bytes() }).into_owned();
        Some(Self {
            kind: e.kind,
            connection: e.connection,
            id: e.id,
            value: e.value,
            json,
        })
    }
}

enum Msg {
    /// A new view model is waiting in the slot.
    View,
    Event(OwnedEvent),
    /// A surface was created or ended.
    Surfaces,
    Stop(Instant),
}

/// Set when the engine thread has finished its cleanup.
#[derive(Default)]
struct Done {
    done: Mutex<bool>,
    cv: Condvar,
}

impl Done {
    fn set(&self) {
        *self.done.lock() = true;
        self.cv.notify_all();
    }

    fn is_set(&self) -> bool {
        *self.done.lock()
    }

    fn wait(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        let mut d = self.done.lock();
        while !*d {
            if self.cv.wait_until(&mut d, end).timed_out() {
                return *d;
            }
        }
        true
    }
}

struct SetOnDrop(Arc<Done>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.set();
    }
}

struct Running {
    tx: mpsc::Sender<Msg>,
    thread: JoinHandle<()>,
    done: Arc<Done>,
}

static ENGINE: Mutex<Option<Running>> = Mutex::new(None);
/// An engine thread that outlived its stop timeout, with its cleanup flag.
static LINGERING: Mutex<Option<(JoinHandle<()>, Arc<Done>)>> = Mutex::new(None);

/// Start the engine thread.
pub fn start(args: StartArgs) -> i32 {
    let mut running = ENGINE.lock();
    if running.is_some() {
        return MVID_ENGINE_ERR_RUNNING;
    }
    {
        let mut lingering = LINGERING.lock();
        if let Some((t, done)) = lingering.take() {
            if !done.is_set() {
                // The previous run is still cleaning up: its host calls
                // would race ours. The plugin falls back for this run.
                *lingering = Some((t, done));
                return MVID_ENGINE_ERR_RUNNING;
            }
            // Its cleanup is over (no more host calls); the thread only
            // has to return, which it does at once.
            let _ = t.join();
        }
    }
    let (tx, rx) = mpsc::channel();
    let done = Arc::new(Done::default());
    let thread = {
        let tx = tx.clone();
        let done = done.clone();
        std::thread::Builder::new()
            .name("mvid-engine".into())
            .spawn(move || {
                let _done = SetOnDrop(done);
                let host = args.host;
                let r =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(args, tx, rx)));
                if r.is_err() {
                    // A panic outside the guarded parts of `run` (before
                    // anything was published, so nothing to withdraw).
                    // SAFETY: checked in mvid_engine_start; valid for the
                    // life of the process.
                    let h = unsafe { HostApi::new(host) };
                    show_failure(&h, "mvid's video engine stopped after an internal error.");
                    crate::log::detach();
                }
            })
    };
    match thread {
        Ok(thread) => {
            *running = Some(Running { tx, thread, done });
            MVID_ENGINE_OK
        }
        Err(_) => MVID_ENGINE_ERR_INTERNAL,
    }
}

/// Queue a host event for the engine thread.
pub fn on_event(ev: OwnedEvent) {
    if let Some(r) = ENGINE.lock().as_ref() {
        let _ = r.tx.send(Msg::Event(ev));
    }
}

/// Stop the engine, waiting at most `timeout`.
pub fn stop(timeout: Duration) -> i32 {
    let Some(r) = ENGINE.lock().take() else {
        return MVID_ENGINE_OK;
    };
    let _ = r.tx.send(Msg::Stop(Instant::now() + timeout));
    if r.done.wait(timeout) {
        let _ = r.thread.join();
        MVID_ENGINE_OK
    } else {
        *LINGERING.lock() = Some((r.thread, r.done));
        MVID_ENGINE_ERR_TIMEOUT
    }
}

/// Whether an engine runs (tests).
pub fn is_running() -> bool {
    ENGINE.lock().is_some()
}

/// Host calls that already failed this way (logged once at warn level: a
/// denied capability would otherwise log on every change).
static UI_ERRORS: Mutex<Vec<(String, i32)>> = Mutex::new(Vec::new());

/// Run `ops` on the host; returns those that failed in a way worth
/// retrying (not `UNSUPPORTED`/`INVALID_ARG`/`DETACHED`).
fn apply(host: &HostApi, ops: Vec<HostOp>) -> Vec<HostOp> {
    let mut failed = Vec::new();
    for op in ops {
        let (what, r) = match &op {
            HostOp::SetTree { slot, json } => (slot.as_str(), host.set_tree(slot, json)),
            HostOp::ClearTree(slot) => (slot.as_str(), host.clear_tree(slot)),
            HostOp::OpenWindow { id, options } => (id.as_str(), host.open_window(id, options)),
            HostOp::CloseWindow(id) => (id.as_str(), host.close_window(id)),
        };
        if let Err(e) = r {
            let mut seen = UI_ERRORS.lock();
            let key = (what.to_owned(), e.0);
            if seen.contains(&key) {
                tracing::debug!(what, error = %e, "Swimble UI call failed");
            } else {
                tracing::warn!(what, error = %e, "Swimble UI call failed");
                if seen.len() < 64 {
                    seen.push(key);
                }
            }
            if !matches!(
                e.0,
                SWIMBLE_UNSUPPORTED | SWIMBLE_INVALID_ARG | SWIMBLE_DETACHED
            ) {
                failed.push(op);
            }
        }
    }
    failed
}

/// Make sure libwebrtc never opens the platform audio device module inside
/// Swimble (it would compete with Swimble's own voice processing I/O).
///
/// webrtc-sys (0.3.55) builds the factory with an `AdmProxy` whose default
/// is a *synthetic* device: no Core Audio unit is opened unless
/// `acquire_platform_adm` is called, which only livekit's `PlatformAudio`
/// does and mvid never uses (mvid plays shared computer audio through its
/// own output, `media::audio_playback`). Recording and playout through the
/// platform ADM are off by default; turning them off explicitly keeps them
/// off even if something acquired it.
fn ensure_no_platform_adm() {
    use livekit::rtc_engine::lk_runtime::LkRuntime;
    use livekit::webrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
    let rt = LkRuntime::instance();
    let f = rt.pc_factory();
    f.set_adm_recording_enabled(false);
    f.set_adm_playout_enabled(false);
    if f.is_platform_adm_active() {
        tracing::warn!(
            refs = f.platform_adm_ref_count(),
            "libwebrtc's platform audio device is active inside Swimble"
        );
    } else {
        tracing::info!("libwebrtc uses its synthetic audio device (no platform ADM)");
    }
}

/// Log `text` as an error and put it on the plugin's settings page (the
/// engine no longer runs; the plugin's watchdog falls back to the companion
/// app and replaces the page).
fn show_failure(host: &HostApi, text: &str) {
    host.log(SWIMBLE_LOG_ERROR, &format!("mvid: {text}"));
    let _ = host.set_tree(
        "settings",
        &json!({"v":"sui/1","root":{"type":"label","id":"engine.failed",
            "symbol":"exclamationmark.triangle","text":text}})
        .to_string(),
    );
}

fn names(vm: &ViewModel) -> HashMap<u32, String> {
    vm.users
        .iter()
        .map(|u| (u.session, u.name.clone()))
        .collect()
}

fn run(args: StartArgs, tx: mpsc::Sender<Msg>, rx: mpsc::Receiver<Msg>) {
    // SAFETY: checked in mvid_engine_start; valid for the life of the process.
    let host = unsafe { HostApi::new(args.host) };
    crate::log::attach(host, "");
    let own_pid = std::process::id();
    tracing::info!(
        plugin = %args.plugin_version,
        plugin_id = args.plugin_id,
        host_pid = args.host_pid,
        "mvid video engine starting inside Swimble"
    );
    if args.host_pid != own_pid {
        tracing::warn!(
            host_pid = args.host_pid,
            own_pid,
            "the host PID is not this process: computer audio leaves out the PID the plugin reports"
        );
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("mvid-engine-rt")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "no tokio runtime");
            show_failure(&host, &format!("mvid's video engine could not start: {e}"));
            crate::log::detach();
            return;
        }
    };

    // Settings and secrets in Swimble.
    let caps = host.granted_caps();
    let config_store: Arc<dyn ConfigStore> = Arc::new(SwimbleConfigStore { host });
    let token_store: Option<Arc<dyn TokenStore>> = (caps & SWIMBLE_CAP_SECRETS != 0)
        .then(|| Arc::new(SwimbleTokenStore { host }) as Arc<dyn TokenStore>);
    let config = load_config(config_store.as_ref(), token_store.as_deref()).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "saved settings not readable; using defaults");
        Config::default()
    });
    let _ = mvid_app::logging::apply_level(&config.log_level);

    // Video surfaces and view models, both waking the host loop.
    let sink = {
        let tx = tx.clone();
        Arc::new(SurfaceSink::new(
            Arc::new(host),
            Box::new(move || {
                let _ = tx.send(Msg::Surfaces);
            }),
        ))
    };
    let latest: Arc<Mutex<Option<ViewModel>>> = Arc::default();
    let pending = Arc::new(AtomicBool::new(false));
    let on_view: core::ViewObserver = {
        let (latest, pending, tx) = (latest.clone(), pending.clone(), tx.clone());
        Arc::new(move |vm: &ViewModel| {
            *latest.lock() = Some(vm.clone());
            if !pending.swap(true, Ordering::AcqRel) {
                let _ = tx.send(Msg::View);
            }
        })
    };
    drop(tx);

    let test_pattern = std::env::var(TEST_PATTERN_ENV).is_ok_and(|v| v == "1");
    let mut ui = UiBridge::new();
    let mut prompts = Prompts::new();
    let mut chip = CaptureChip::new();

    // From here on a panic must not skip the cleanup below (published
    // trees, the sharing chip, a prompt on screen) nor drop the runtime
    // (its `Drop` waits without limit for blocking tasks): the controller
    // start and the host loop run under `catch_unwind`.
    let spawned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _rt = rt.enter();
        let h = core::spawn_with(
            CoreOptions {
                launch: Some(args.launch),
                forwarded: None,
                config,
                config_path: None,
                discovery_dir: None,
                test_pattern,
                test_tone: false,
                share_on_start: false,
                log_stats: false,
                headless: false,
                updates: None,
            },
            HostOptions {
                frame_sink: Some(sink.clone()),
                on_view: Some(on_view),
                config_store: Some(config_store),
                token_store,
                autostart: false,
            },
        );
        ensure_no_platform_adm();
        h
    }));
    let handle: CoreHandle = match spawned {
        Ok(h) => h,
        Err(_) => {
            sink.end_all();
            drop(sink);
            rt.shutdown_background();
            show_failure(
                &host,
                "mvid's video engine could not start (internal error).",
            );
            crate::log::detach();
            return;
        }
    };

    let mut conn: Option<i32> = host.bound_connection().ok().filter(|c| *c >= 0);
    // swimble.ui v2: native video player, LIVE badges, stage viewer.
    let ui_v2 = host.ui_v2();
    tracing::info!(ui_version = host.ui_version(), "Swimble UI service version");
    let mut vm = handle.shared.vm.lock().clone();
    let send = |c: UiCommand| {
        let _ = handle.cmd.send(c);
    };
    let mut refresh = true;
    // When to render again because the host rejected a tree or the viewer
    // window (sent again until it takes them).
    let mut retry_at: Option<Instant> = None;
    let looped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            if retry_at.is_some_and(|t| Instant::now() >= t) {
                refresh = true;
            }
            if refresh {
                refresh = false;
                sink.set_connection(conn);
                sink.set_names(names(&vm));
                sink.set_remote_allowed(crate::ui_bridge::live_remote_tiles(&vm));
                let ctx = RenderCtx {
                    conn,
                    surfaces: sink.surfaces(),
                    video_denied: sink.denied(),
                    ui_v2,
                    stats: if ui_v2 && ui.wants_stats() {
                        handle.shared.stats.lock().clone()
                    } else {
                        HashMap::new()
                    },
                };
                let failed = apply(&host, ui.render(&vm, &ctx));
                retry_at = ui.failed(&failed).then(|| Instant::now() + TICK);
                if let Some(tiles) = ui.take_stats_wanted() {
                    send(UiCommand::SetStatsWanted(tiles));
                }
                prompts.sync(&host, &vm);
                chip.sync(&host, &vm);
            }
            let msg = match rx.recv_timeout(TICK) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    prompts.sync(&host, &vm);
                    // The players' debug info: the controller's latest
                    // statistics (only changed trees are sent).
                    refresh = ui.wants_stats();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    break Instant::now() + Duration::from_secs(1);
                }
            };
            match msg {
                Msg::Stop(deadline) => break deadline,
                Msg::View => {
                    pending.store(false, Ordering::Release);
                    if let Some(v) = latest.lock().take() {
                        vm = v;
                        refresh = true;
                    }
                }
                Msg::Surfaces => refresh = true,
                Msg::Event(e) => match e.kind {
                    SWIMBLE_EV_UI => {
                        let Some(ev) = UiEvent::parse(&e.json) else {
                            continue;
                        };
                        for a in ui.on_event(&ev, &vm) {
                            match a {
                                Action::Cmd(c) => send(c),
                                Action::OpenViewer => {
                                    let failed = apply(&host, vec![ui.open_viewer()]);
                                    ui.failed(&failed);
                                }
                                Action::Notify(text) => {
                                    let j = json!({"title":"mvid","body":text}).to_string();
                                    if host.notify(&j).is_err() {
                                        tracing::info!("{text}");
                                    }
                                }
                            }
                        }
                        refresh = true;
                    }
                    SWIMBLE_EV_PROMPT_RESULT => {
                        for c in prompts.on_result(&vm, e.id, &e.json) {
                            send(c);
                        }
                        refresh = true;
                    }
                    SWIMBLE_EV_SURFACE_VISIBILITY => sink.set_visible(e.id, e.value != 0),
                    SWIMBLE_EV_CAPTURE_ENDED if e.id == 0 => {
                        if let Some(c) = chip.on_stop(&e.json) {
                            send(c);
                        }
                    }
                    SWIMBLE_EV_CONNECTION_STATE => {
                        match e.value {
                            SWIMBLE_CONN_CONNECTED | SWIMBLE_CONN_SYNCHRONIZED => {
                                conn = Some(e.connection).filter(|c| *c >= 0);
                            }
                            SWIMBLE_CONN_DISCONNECTED if conn == Some(e.connection) => conn = None,
                            _ => {}
                        }
                        refresh = true;
                    }
                    SWIMBLE_EV_BINDING_CHANGED => {
                        conn = Some(e.connection).filter(|c| *c >= 0);
                        refresh = true;
                    }
                    SWIMBLE_EV_PERMISSION | SWIMBLE_EV_SETTINGS_CHANGED => {
                        sink.retry_failed();
                        refresh = true;
                    }
                    _ => {}
                },
            }
        }
    }));
    let (deadline, panicked) = match looped {
        Ok(deadline) => (deadline, false),
        Err(_) => (Instant::now() + Duration::from_secs(1), true),
    };

    // Stop: the controller first (it says goodbye to peers over the
    // plugin, which still runs), bounded by the caller's timeout.
    let _ = handle.cmd.send(UiCommand::Quit);
    let left = deadline.saturating_duration_since(Instant::now());
    let task = handle.task;
    let quit = rt.block_on(async { tokio::time::timeout(left.mul_f32(0.6), task).await });
    if quit.is_err() {
        tracing::warn!("the controller did not quit in time");
    }
    let cleaned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        sink.end_all();
        chip.clear(&host);
        if let Some(req) = prompts.take_shown() {
            let _ = host.prompt_cancel(req);
        }
        let _ = apply(&host, ui.clear_all());
    }));
    drop(sink);
    if panicked || cleaned.is_err() {
        // Never a plain drop: it would wait for blocking tasks without limit.
        rt.shutdown_background();
        show_failure(
            &host,
            "mvid's video engine stopped after an internal error.",
        );
    } else {
        let left = deadline.saturating_duration_since(Instant::now());
        rt.shutdown_timeout(left.min(Duration::from_millis(300)));
    }
    tracing::info!("mvid video engine stopped");
    crate::log::detach();
}
