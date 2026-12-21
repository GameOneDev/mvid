//! The worker thread: owns the [`Core`], the IPC listener, timers and app
//! launches, on a single-threaded tokio runtime.
//!
//! Callbacks push [`Input`]s through [`Worker::input_sender`] (never blocking).
//! The worker calls the Mumble API (`sendData`, `log`, root description
//! polls); those calls block on Mumble's main thread for up to ~800 ms, which
//! is why [`Worker::shutdown`] never waits longer than its timeout: the FFI
//! layer first disables the API (calls fail fast), then signals the worker and
//! waits a bounded time, so `mumble_shutdown` cannot deadlock with it.
//!
//! The shutdown signal carries the caller's deadline. Once the loop sees it,
//! everything left (telling the app, flushing its writer, stopping the
//! runtime) is bounded by the time remaining, so a worker that was stuck in
//! one cross-thread API call still finishes before `mumble_shutdown` returns.

use std::io;
use std::path::PathBuf;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mvid_proto::ipc::PluginToApp;
use mvid_proto::launch::LaunchTarget;
use tokio::sync::{mpsc, oneshot};

use crate::api::MumbleApi;
use crate::callbacks::Input;
use crate::core::{Action, Core, CoreConfig, LaunchOutcome};
use crate::discovery;
use crate::ipc::{self, IpcEvent};
use crate::launcher;
use crate::util::random_token;

/// Max wait between loop iterations when nothing is scheduled.
const IDLE: Duration = Duration::from_secs(5);
/// How often launched helper processes (`open`, `sh`) are polled.
const CHILD_POLL: Duration = Duration::from_millis(100);
/// Give up watching a helper process after this long.
const CHILD_MAX: Duration = Duration::from_secs(15);
/// Longest wait for the app writer to flush `Shutdown`.
const WRITER_FLUSH: Duration = Duration::from_millis(150);
/// Part of the shutdown budget kept free for joining the thread and for the
/// caller.
const SHUTDOWN_MARGIN: Duration = Duration::from_millis(50);

/// Worker configuration.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Core configuration.
    pub core: CoreConfig,
    /// User part of the IPC socket name.
    pub socket_user: String,
    /// Number of socket instance names to try (`mumble --multiple`).
    pub max_instances: u32,
    /// Time an IPC client has to authenticate.
    pub auth_timeout: Duration,
    /// Explicit app location (`MVID_APP`).
    pub app_path: Option<PathBuf>,
    /// Where to keep the discovery file (see [`crate::discovery`]); `None`
    /// disables it.
    pub discovery_dir: Option<PathBuf>,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            core: CoreConfig::default(),
            socket_user: "user".into(),
            max_instances: 8,
            auth_timeout: Duration::from_secs(5),
            app_path: None,
            discovery_dir: None,
        }
    }
}

/// Handle to the running worker thread.
pub struct Worker {
    inputs: mpsc::UnboundedSender<Input>,
    shutdown: Option<oneshot::Sender<Instant>>,
    done: std_mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
    launch: Option<LaunchTarget>,
    app_up: Arc<AtomicBool>,
}

impl Worker {
    /// Start the worker. Returns once the IPC socket is bound (or binding
    /// failed, in which case signalling still works but no app can connect).
    pub fn spawn<A: MumbleApi>(api: A, cfg: WorkerConfig) -> io::Result<Self> {
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (sd_tx, sd_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Option<LaunchTarget>>(1);
        let (done_tx, done_rx) = std_mpsc::sync_channel::<()>(1);
        let app_up = Arc::new(AtomicBool::new(false));
        let up = Arc::clone(&app_up);
        let thread = std::thread::Builder::new()
            .name("mvid-worker".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        tracing::error!(error = %e, "could not create runtime");
                        let _ = done_tx.send(());
                        return;
                    }
                };
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rt.block_on(run(api, cfg, in_rx, sd_rx, ready_tx, &up))
                }));
                let deadline = match res {
                    Ok(d) => d,
                    Err(_) => {
                        tracing::error!("worker panicked");
                        None
                    }
                };
                // Only async tasks run on this runtime, so this normally
                // returns at once; never exceed the caller's budget anyway.
                let budget = deadline.map_or(Duration::from_millis(100), |d| {
                    d.saturating_duration_since(Instant::now())
                        .saturating_sub(SHUTDOWN_MARGIN)
                        .min(Duration::from_millis(100))
                });
                rt.shutdown_timeout(budget);
                tracing::debug!("worker stopped");
                let _ = done_tx.send(());
            })?;
        let launch = ready_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap_or(None);
        Ok(Self {
            inputs: in_tx,
            shutdown: Some(sd_tx),
            done: done_rx,
            thread: Some(thread),
            launch,
            app_up,
        })
    }

    /// Set while an authenticated app is connected over IPC (read by the
    /// Swimble engine watchdog in `exports`).
    pub fn app_connected_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.app_up)
    }

    /// Sender for callback events.
    pub fn input_sender(&self) -> mpsc::UnboundedSender<Input> {
        self.inputs.clone()
    }

    /// The IPC endpoint and token, if the socket could be bound.
    pub fn launch_target(&self) -> Option<&LaunchTarget> {
        self.launch.as_ref()
    }

    /// Stop the worker, waiting at most `timeout`. Returns whether it stopped
    /// in time (otherwise the thread is detached).
    pub fn shutdown(&mut self, timeout: Duration) -> bool {
        let Some(thread) = self.thread.take() else {
            return true;
        };
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(Instant::now() + timeout);
        }
        match self.done.recv_timeout(timeout) {
            Ok(()) | Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
                true
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                tracing::warn!("worker did not stop in time; detaching");
                false
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown(Duration::from_secs(1));
    }
}

struct AppConn {
    id: u64,
    tx: mpsc::Sender<PluginToApp>,
    _close: oneshot::Sender<()>,
    writer: tokio::task::JoinHandle<()>,
}

struct Launched {
    child: Child,
    started: Instant,
    /// A failing exit status means "not installed".
    not_installed_on_failure: bool,
}

/// The worker loop. Returns the shutdown deadline it was given, if any.
async fn run<A: MumbleApi>(
    api: A,
    cfg: WorkerConfig,
    mut inputs: mpsc::UnboundedReceiver<Input>,
    mut shutdown: oneshot::Receiver<Instant>,
    ready: std_mpsc::SyncSender<Option<LaunchTarget>>,
    app_up: &AtomicBool,
) -> Option<Instant> {
    let mut core = Core::new(api, cfg.core.clone(), Instant::now());
    let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel::<IpcEvent>();

    let token = match random_token() {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::error!(error = %e, "no randomness for IPC token; IPC disabled");
            None
        }
    };
    let bound = match &token {
        Some(_) => ipc::bind(&cfg.socket_user, cfg.max_instances).await,
        None => None,
    };
    let launch = match (&bound, &token) {
        (Some((_, name)), Some(token)) => Some(LaunchTarget {
            ipc: name.clone(),
            token: token.clone(),
            watch: None,
        }),
        _ => None,
    };
    if launch.is_none() {
        tracing::warn!("IPC unavailable: mvid-app cannot connect");
    }
    let discovery_file = match (&launch, &cfg.discovery_dir) {
        (Some(t), Some(dir)) => match discovery::write(dir, t) {
            Ok(p) => {
                tracing::info!(path = %p.display(), "discovery file written");
                Some(p)
            }
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "could not write discovery file");
                None
            }
        },
        _ => None,
    };
    core.set_launch_target(launch.clone());
    let _ = ready.send(launch);
    let accept_task = match (bound, token) {
        (Some((listener, _)), Some(token)) => Some(tokio::spawn(ipc::accept_loop(
            listener,
            token,
            cfg.auth_timeout,
            ipc_tx.clone(),
        ))),
        _ => None,
    };

    let mut active: Option<AppConn> = None;
    let mut launched: Vec<Launched> = Vec::new();
    let mut deadline_given = None;

    loop {
        let now = Instant::now();
        let mut deadline = core.poll_timeout(now).unwrap_or(now + IDLE).min(now + IDLE);
        if !launched.is_empty() {
            deadline = deadline.min(now + CHILD_POLL);
        }
        tokio::select! {
            biased;
            d = &mut shutdown => {
                deadline_given = d.ok();
                break;
            }
            input = inputs.recv() => match input {
                Some(input) => core.handle_input(input, Instant::now()),
                None => break,
            },
            Some(ev) = ipc_rx.recv() => handle_ipc(ev, &mut core, &mut active),
            _ = tokio::time::sleep_until(deadline.into()) => {}
        }
        core.handle_timeout(Instant::now());
        deliver(&mut core, &mut active);
        for action in core.take_actions() {
            match action {
                Action::LaunchApp(target) => start_launch(&cfg, &target, &mut core, &mut launched),
            }
        }
        poll_launched(&mut core, &mut launched);
        deliver(&mut core, &mut active);
        app_up.store(active.is_some(), Ordering::Release);
    }
    app_up.store(false, Ordering::Release);

    // Shutdown: tell the app, stop accepting (drops the listener, which
    // unlinks the socket), give the writer a moment to flush, within the
    // budget the caller gave us.
    tracing::info!("worker shutting down");
    if let Some(p) = &discovery_file {
        discovery::remove(p);
    }
    if let Some(conn) = active.take() {
        let _ = conn.tx.try_send(PluginToApp::Shutdown);
        drop(conn.tx);
        let wait = deadline_given.map_or(WRITER_FLUSH, |d| {
            d.saturating_duration_since(Instant::now())
                .saturating_sub(SHUTDOWN_MARGIN * 2)
                .min(WRITER_FLUSH)
        });
        if !wait.is_zero() {
            let _ = tokio::time::timeout(wait, conn.writer).await;
        }
    }
    if let Some(task) = accept_task {
        task.abort();
        let _ = task.await;
    }
    deadline_given
}

fn handle_ipc<A: MumbleApi>(ev: IpcEvent, core: &mut Core<A>, active: &mut Option<AppConn>) {
    let now = Instant::now();
    match ev {
        IpcEvent::Authenticated {
            id,
            caps,
            app_version,
            tx,
            close,
            writer,
        } => {
            if let Some(old) = active.replace(AppConn {
                id,
                tx,
                _close: close,
                writer,
            }) {
                tracing::info!(
                    old = old.id,
                    new = id,
                    "new app connection replaces the old one"
                );
                // Tell the old app it is no longer connected (its writer
                // flushes this, then the connection closes).
                let _ = old.tx.try_send(PluginToApp::Shutdown);
            }
            tracing::info!(id, app_version, "app connected");
            core.app_connected(caps, now);
        }
        IpcEvent::Message { id, msg } => {
            if active.as_ref().is_some_and(|a| a.id == id) {
                if matches!(msg, mvid_proto::ipc::AppToPlugin::Bye) {
                    *active = None;
                }
                core.app_message(msg, now);
            }
        }
        IpcEvent::Closed { id } => {
            if active.as_ref().is_some_and(|a| a.id == id) {
                *active = None;
                core.app_disconnected(now);
            }
        }
    }
}

fn deliver<A: MumbleApi>(core: &mut Core<A>, active: &mut Option<AppConn>) {
    let msgs = core.take_app_messages();
    if msgs.is_empty() {
        return;
    }
    let Some(conn) = active.as_ref() else {
        return;
    };
    for m in msgs {
        if let Err(e) = conn.tx.try_send(m) {
            tracing::warn!(error = %e, "app connection stuck; dropping it");
            *active = None;
            core.app_disconnected(Instant::now());
            // Messages queued by app_disconnected are discarded (no app).
            let _ = core.take_app_messages();
            return;
        }
    }
}

/// Which app to start: `MVID_APP`, else where the app recorded itself in
/// its autostart marker (a copy outside the standard locations), else
/// `None` (the launcher searches the standard locations).
fn launch_app_path(cfg: &WorkerConfig) -> Option<PathBuf> {
    cfg.app_path.clone().or_else(|| {
        cfg.core
            .autostart_flag
            .as_deref()
            .and_then(crate::config::recorded_app_path)
    })
}

fn start_launch<A: MumbleApi>(
    cfg: &WorkerConfig,
    target: &LaunchTarget,
    core: &mut Core<A>,
    launched: &mut Vec<Launched>,
) {
    let app = launch_app_path(cfg);
    let Some(plan) = launcher::plan(app.as_deref(), target, &launcher::Env::system()) else {
        core.on_launch_result(LaunchOutcome::NotInstalled);
        return;
    };
    tracing::info!(?plan, "launching app");
    match launcher::spawn(&plan) {
        Ok(child) if plan.wait_for_exit() => launched.push(Launched {
            child,
            started: Instant::now(),
            not_installed_on_failure: plan.failure_means_not_installed(),
        }),
        Ok(_) => core.on_launch_result(LaunchOutcome::Started),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            core.on_launch_result(LaunchOutcome::NotInstalled)
        }
        Err(e) => core.on_launch_result(LaunchOutcome::Failed(e.to_string())),
    }
}

fn poll_launched<A: MumbleApi>(core: &mut Core<A>, launched: &mut Vec<Launched>) {
    launched.retain_mut(|l| match l.child.try_wait() {
        Ok(Some(status)) => {
            let outcome = if status.success() {
                LaunchOutcome::Started
            } else if l.not_installed_on_failure {
                // `open -a mvid` fails when LaunchServices knows no such app.
                LaunchOutcome::NotInstalled
            } else {
                LaunchOutcome::Failed(format!("launcher exited with {status}"))
            };
            core.on_launch_result(outcome);
            false
        }
        Ok(None) => {
            if l.started.elapsed() > CHILD_MAX {
                tracing::warn!("launcher still running; no longer watching it");
                false
            } else {
                true
            }
        }
        Err(e) => {
            core.on_launch_result(LaunchOutcome::Failed(e.to_string()));
            false
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `MVID_APP` first, then the location the app recorded in its
    /// autostart marker (if it still exists), else the standard search.
    #[test]
    fn launch_location_order() {
        let dir = std::env::temp_dir().join(format!("mvid-launch-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = dir.join("dist").join("mvid.app");
        std::fs::create_dir_all(&app).unwrap();
        let flag = dir.join(crate::config::AUTOSTART_FILE);
        std::fs::write(&flag, format!("# on\napp={}\n", app.display())).unwrap();

        let mut cfg = WorkerConfig::default();
        assert_eq!(launch_app_path(&cfg), None);
        cfg.core.autostart_flag = Some(flag.clone());
        assert_eq!(launch_app_path(&cfg), Some(app.clone()));
        cfg.app_path = Some(PathBuf::from("/opt/mvid/mvid-app"));
        assert_eq!(
            launch_app_path(&cfg),
            Some(PathBuf::from("/opt/mvid/mvid-app"))
        );
        cfg.app_path = None;
        std::fs::remove_dir_all(&app).unwrap();
        assert_eq!(launch_app_path(&cfg), None, "moved away: standard search");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
