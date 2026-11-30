//! App self-update (docs/design/auto-update.md §4, §5).
//!
//! [`Updater`] is a small state machine owned by the controller
//! ([`crate::core`]): it decides when to check GitHub (at start after a
//! delay, then every 6 hours while `auto_update` is on; "Check now" any
//! time), runs the check and the download/verify/install on tokio tasks, and
//! reports [`UpdateEvent`]s back to the core loop. The view model shows an
//! [`UpdateView`].
//!
//! * [`http`] — the HTTPS policy (host allowlist, size caps) and downloads.
//! * [`install`] — what kind of installation this is ([`InstallKind`]), the
//!   per-platform install step and what runs after the app exited
//!   ([`PostExit`]).
//! * [`macos`], [`linux`], [`windows`] — the platform parts;
//!   [`tar_reader`] — reads one file out of the Linux tarball.
//!
//! Nothing here contacts the network unless the core was started with
//! [`UpdateOptions`] (only `main.rs` does that, and not for headless runs).

pub mod http;
pub mod install;
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod tar_reader;
pub mod windows;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use mvid_proto::release::{self, Asset, Release, Version};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub use install::{InstallKind, PostExit, run_post_exit};

/// First automatic check this long after start.
pub const STARTUP_DELAY: Duration = Duration::from_secs(15);
/// Automatic checks this far apart (wall clock).
pub const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// After a failed automatic check, try again this much later.
pub const RETRY_AFTER_ERROR: Duration = Duration::from_secs(3600);
/// The core re-evaluates the schedule at least this often (the monotonic
/// clock stops while a Mac sleeps; the wall clock does not).
pub const WAKE_EVERY: Duration = Duration::from_secs(15 * 60);

/// How the updater runs (production: [`UpdateOptions::production`]).
#[derive(Clone, Debug)]
pub struct UpdateOptions {
    /// `/releases/latest` ([`release::API_LATEST`] in production).
    pub api_latest: String,
    /// `/releases?per_page=20` (prerelease users).
    pub api_list: String,
    /// Asset URLs must be `<download_base>/<tag>/<name>`
    /// ([`release::DOWNLOAD_BASE`] in production).
    pub download_base: String,
    /// Also allow `http://127.0.0.1` / `http://localhost` (tests, and the
    /// debug-build `MVID_UPDATE_API` override).
    pub allow_loopback_http: bool,
    /// Where and how this copy is installed (detected once in `main.rs`).
    pub install: InstallKind,
    /// The running version (tests pretend to be older).
    pub current: Version,
    /// Downloads go into a new private directory under this
    /// (`None`: the system temp directory).
    pub temp_root: Option<PathBuf>,
    pub startup_delay: Duration,
    pub interval: Duration,
    pub retry_after_error: Duration,
}

impl UpdateOptions {
    /// GitHub, this build's version, the given installation.
    pub fn production(install: InstallKind) -> Self {
        Self {
            api_latest: release::API_LATEST.into(),
            api_list: release::API_LIST.into(),
            download_base: release::DOWNLOAD_BASE.into(),
            allow_loopback_http: false,
            install,
            current: current_version(),
            temp_root: None,
            startup_delay: STARTUP_DELAY,
            interval: CHECK_INTERVAL,
            retry_after_error: RETRY_AFTER_ERROR,
        }
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            startup_delay: self.startup_delay,
            interval: self.interval,
            retry: self.retry_after_error,
        }
    }
}

/// This build's version (0.0.0 if it does not parse: then every release is
/// newer, which only offers an update).
pub fn current_version() -> Version {
    Version::parse(crate::APP_VERSION).unwrap_or(Version::new(0, 0, 0))
}

/// What the UI shows about updates.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct UpdateView {
    pub status: UpdateStatus,
    pub available: Option<AvailableUpdate>,
    /// The banner is hidden: the user dismissed this version.
    pub dismissed: bool,
    /// `false` when the updater is off for this run (headless, tests).
    pub enabled_in_run: bool,
    /// The running version.
    pub current: String,
}

impl UpdateView {
    /// Installed, waiting for the user to restart mvid (something was
    /// shared or watched when the install finished).
    pub fn ready_to_restart(&self) -> bool {
        self.status == UpdateStatus::ReadyToRestart
    }

    /// A download or install is running (or done and restarting).
    pub fn installing(&self) -> bool {
        matches!(
            self.status,
            UpdateStatus::Downloading { .. } | UpdateStatus::Installing | UpdateStatus::Restarting
        )
    }

    /// "Check now" cannot start a check right now.
    pub fn busy(&self) -> bool {
        self.installing() || self.ready_to_restart() || self.status == UpdateStatus::Checking
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum UpdateStatus {
    /// Not checked in this run.
    #[default]
    Idle,
    Checking,
    UpToDate,
    /// See [`UpdateView::available`].
    Available,
    Downloading {
        done: u64,
        total: u64,
    },
    /// Verifying and installing.
    Installing,
    /// Installed while something was shared or watched: mvid restarts when
    /// the user clicks "Restart now" (or finishes it quietly at exit).
    ReadyToRestart,
    /// Installed; mvid quits and starts again.
    Restarting,
    /// Short, user-facing.
    Failed(String),
}

/// A newer release.
#[derive(Clone, Debug, PartialEq)]
pub struct AvailableUpdate {
    /// e.g. `0.3.0`.
    pub version: String,
    /// The release page (validated) for "Release notes".
    pub notes_url: String,
    pub action: UpdateAction,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UpdateAction {
    /// The Update button installs it.
    Install,
    /// No in-place install here: link to the release page, and why.
    Link { why: String },
}

/// A release found by a check, with what installing it would use.
#[derive(Clone, Debug, PartialEq)]
pub struct FoundRelease {
    pub release: Release,
    pub asset: Option<Asset>,
    pub sums: Option<Asset>,
    pub action: UpdateAction,
}

impl FoundRelease {
    fn available(&self) -> AvailableUpdate {
        AvailableUpdate {
            version: self.release.version.to_string(),
            notes_url: self.release.html_url.clone(),
            action: self.action.clone(),
        }
    }
}

/// Results of update tasks, to the core loop.
#[derive(Debug)]
pub enum UpdateEvent {
    Checked(Result<Option<Box<FoundRelease>>, String>),
    Progress { done: u64, total: u64 },
    Installing,
    Staged(Result<PostExit, String>),
}

/// What an install of `rel` would do with `kind`: install (with the asset
/// and the checksum file) or a link, and why.
pub fn decide_action(
    kind: &InstallKind,
    rel: &Release,
    download_base: &str,
) -> (UpdateAction, Option<Asset>, Option<Asset>) {
    let link = |why: &str| (UpdateAction::Link { why: why.into() }, None, None);
    let platform = match kind {
        InstallKind::LinkOnly { why } => return link(why),
        k => match k.platform() {
            Some(p) => p,
            None => return link("Automatic updates are not available on this system."),
        },
    };
    let name = release::app_asset_name(&rel.version, platform);
    let Some(asset) = release::find_asset(rel, download_base, &name) else {
        return link("This release has no download for this computer.");
    };
    let Some(sums) = release::find_asset(rel, download_base, release::SHA256SUMS) else {
        return link("This release has no checksum file, so mvid does not install it itself.");
    };
    if asset.size == 0 || asset.size > http::ASSET_MAX {
        return link("This release's download has an unexpected size.");
    }
    (
        UpdateAction::Install,
        Some(asset.clone()),
        Some(sums.clone()),
    )
}

// ------------------------------------------------------------ scheduling

/// Intervals of automatic checks.
#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    pub startup_delay: Duration,
    pub interval: Duration,
    pub retry: Duration,
}

/// When the last check finished, by both clocks, and whether it failed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LastCheck {
    pub wall: SystemTime,
    pub mono: Instant,
    pub failed: bool,
}

/// Whether an automatic check is due.
///
/// The interval counts by wall clock (a laptop that slept 8 hours checks
/// soon after waking, although `Instant` stood still on macOS) or by
/// `Instant`, whichever passed it first; a wall clock that went backwards
/// only counts by `Instant`.
pub fn auto_check_due(
    s: &Schedule,
    enabled: bool,
    busy: bool,
    since_start: Duration,
    last: Option<LastCheck>,
    now_wall: SystemTime,
    now_mono: Instant,
) -> bool {
    if !enabled || busy || since_start < s.startup_delay {
        return false;
    }
    let Some(l) = last else {
        return true;
    };
    let need = if l.failed { s.retry } else { s.interval };
    let mono_ok = now_mono.saturating_duration_since(l.mono) >= need;
    match now_wall.duration_since(l.wall) {
        Ok(d) => d >= need || mono_ok,
        Err(_) => mono_ok,
    }
}

/// When the core should wake to look at the schedule again (`None`: no
/// automatic check pending).
pub fn next_wake(
    s: &Schedule,
    enabled: bool,
    busy: bool,
    started: Instant,
    last: Option<LastCheck>,
    now_mono: Instant,
) -> Option<Instant> {
    if !enabled || busy {
        return None;
    }
    let first = started + s.startup_delay;
    if now_mono < first {
        return Some(first);
    }
    let Some(l) = last else {
        return Some(now_mono);
    };
    let need = if l.failed { s.retry } else { s.interval };
    let by_mono = l.mono + need;
    let coarse = now_mono + WAKE_EVERY;
    Some(if by_mono <= now_mono {
        now_mono
    } else {
        by_mono.min(coarse)
    })
}

// --------------------------------------------------------------- updater

/// The update state machine (inside the core).
pub struct Updater {
    opts: Option<UpdateOptions>,
    tx: mpsc::UnboundedSender<UpdateEvent>,
    started: Instant,
    last: Option<LastCheck>,
    status: UpdateStatus,
    found: Option<FoundRelease>,
    task: Option<JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    /// The download directory of the running/last install attempt.
    work_dir: Option<PathBuf>,
    /// Installed; what runs after exit owns `work_dir` now.
    staged: bool,
    /// Installed, not restarted yet ([`UpdateStatus::ReadyToRestart`]).
    pending: Option<PostExit>,
    /// The running check was started by "Check now".
    manual_check: bool,
}

impl Updater {
    pub fn new(opts: Option<UpdateOptions>, tx: mpsc::UnboundedSender<UpdateEvent>) -> Self {
        Self {
            opts,
            tx,
            started: Instant::now(),
            last: None,
            status: UpdateStatus::Idle,
            found: None,
            task: None,
            cancel: Arc::new(AtomicBool::new(false)),
            work_dir: None,
            staged: false,
            pending: None,
            manual_check: false,
        }
    }

    /// A task runs, or an install is under way.
    pub fn busy(&self) -> bool {
        matches!(
            self.status,
            UpdateStatus::Checking
                | UpdateStatus::Downloading { .. }
                | UpdateStatus::Installing
                | UpdateStatus::ReadyToRestart
                | UpdateStatus::Restarting
        )
    }

    pub fn view(&self, dismissed_version: &str) -> UpdateView {
        let available = self.found.as_ref().map(FoundRelease::available);
        UpdateView {
            dismissed: available
                .as_ref()
                .is_some_and(|a| !dismissed_version.is_empty() && a.version == dismissed_version),
            available,
            status: self.status.clone(),
            enabled_in_run: self.opts.is_some(),
            current: self
                .opts
                .as_ref()
                .map(|o| o.current.to_string())
                .unwrap_or_else(|| crate::APP_VERSION.to_string()),
        }
    }

    /// When the core should call [`Self::poll`] next.
    pub fn next_wake(&self, auto_update: bool) -> Option<Instant> {
        let o = self.opts.as_ref()?;
        next_wake(
            &o.schedule(),
            auto_update,
            self.busy(),
            self.started,
            self.last,
            Instant::now(),
        )
    }

    /// Start an automatic check if one is due.
    pub fn poll(&mut self, auto_update: bool) {
        let Some(o) = &self.opts else { return };
        let now = Instant::now();
        if auto_check_due(
            &o.schedule(),
            auto_update,
            self.busy(),
            now.saturating_duration_since(self.started),
            self.last,
            SystemTime::now(),
            now,
        ) {
            self.start_check(false);
        }
    }

    /// "Check now": at once (unless busy), whatever `auto_update` says.
    pub fn check_now(&mut self) {
        if self.opts.is_none() {
            self.status = UpdateStatus::Failed("Updates are not available in this run.".into());
            return;
        }
        if !self.busy() {
            self.start_check(true);
        }
    }

    fn start_check(&mut self, manual: bool) {
        let Some(o) = self.opts.clone() else { return };
        self.status = UpdateStatus::Checking;
        self.manual_check = manual;
        let tx = self.tx.clone();
        self.task = Some(tokio::spawn(async move {
            let r = check(&o).await;
            let _ = tx.send(UpdateEvent::Checked(r));
        }));
    }

    /// The Update button: download, verify and install the found release.
    /// Returns a message for the user when it cannot start.
    pub fn install(&mut self) -> Result<(), String> {
        let Some(o) = self.opts.clone() else {
            return Err("Updates are not available in this run.".into());
        };
        let Some(found) = self.found.clone() else {
            return Err("No update to install.".into());
        };
        if found.action != UpdateAction::Install {
            return Err("This update has to be downloaded from the release page.".into());
        }
        if self.status == UpdateStatus::Checking {
            return Err("mvid is checking for updates; try again in a moment.".into());
        }
        if self.busy() {
            // Already downloading, installing or installed.
            return Ok(());
        }
        let root = o.temp_root.clone().unwrap_or_else(std::env::temp_dir);
        let dir = install::create_private_dir(&root, "mvid-update-")
            .map_err(|e| format!("Could not create a download folder: {e}"))?;
        self.work_dir = Some(dir.clone());
        self.cancel = Arc::new(AtomicBool::new(false));
        self.status = UpdateStatus::Downloading {
            done: 0,
            total: found.asset.as_ref().map(|a| a.size).unwrap_or(0),
        };
        let tx = self.tx.clone();
        let cancel = self.cancel.clone();
        self.task = Some(tokio::spawn(async move {
            let r = install_task(&o, &found, &dir, &tx, &cancel).await;
            let _ = tx.send(UpdateEvent::Staged(r));
        }));
        Ok(())
    }

    /// Apply a task's event. Returns `true` when an update was just
    /// installed: the core then restarts at once ([`Self::take_restart`]) or,
    /// while something is shared or watched, leaves it
    /// [`UpdateStatus::ReadyToRestart`] until the user clicks.
    pub fn on_event(&mut self, ev: UpdateEvent) -> bool {
        match ev {
            UpdateEvent::Checked(r) => {
                self.task = None;
                let failed = r.is_err();
                match r {
                    Ok(Some(f)) => {
                        tracing::info!(version = %f.release.version, action = ?f.action, "update available");
                        self.found = Some(*f);
                        self.status = UpdateStatus::Available;
                    }
                    Ok(None) => {
                        self.found = None;
                        self.status = UpdateStatus::UpToDate;
                    }
                    Err(e) => {
                        tracing::info!(error = %e, manual = self.manual_check, "update check failed");
                        // An automatic re-check that failed keeps showing
                        // what an earlier check found (no warning in the
                        // banner for something the user did not start).
                        self.status = if self.found.is_some() && !self.manual_check {
                            UpdateStatus::Available
                        } else {
                            UpdateStatus::Failed(e)
                        };
                    }
                }
                self.manual_check = false;
                self.last = Some(LastCheck {
                    wall: SystemTime::now(),
                    mono: Instant::now(),
                    failed,
                });
                false
            }
            UpdateEvent::Progress { done, total } => {
                if matches!(self.status, UpdateStatus::Downloading { .. }) {
                    self.status = UpdateStatus::Downloading { done, total };
                }
                false
            }
            UpdateEvent::Installing => {
                self.status = UpdateStatus::Installing;
                false
            }
            UpdateEvent::Staged(Ok(p)) => {
                self.task = None;
                tracing::info!(post_exit = ?p, "update installed");
                self.status = UpdateStatus::ReadyToRestart;
                self.staged = true;
                // macOS/Linux replaced the app already: the download is no
                // longer needed. The Windows installer runs from it.
                if matches!(p, PostExit::Relaunch { .. }) {
                    self.remove_work_dir();
                }
                self.pending = Some(p);
                true
            }
            UpdateEvent::Staged(Err(e)) => {
                self.task = None;
                tracing::warn!(error = %e, "update not installed");
                self.status = UpdateStatus::Failed(e);
                self.remove_work_dir();
                false
            }
        }
    }

    /// An installed update waits for a restart.
    pub fn ready_to_restart(&self) -> bool {
        self.pending.is_some()
    }

    /// Restart now: what runs after exit (status becomes `Restarting`).
    pub fn take_restart(&mut self) -> Option<PostExit> {
        let p = self.pending.take()?;
        self.status = UpdateStatus::Restarting;
        Some(p)
    }

    fn remove_work_dir(&mut self) {
        if let Some(d) = self.work_dir.take() {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// The app quits: stop a running task and drop a partial download.
    /// Returns what still has to run after exit when an installed update
    /// was never restarted: the same step without starting mvid again
    /// ([`PostExit::without_relaunch`]).
    pub fn shutdown(&mut self) -> Option<PostExit> {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(t) = self.task.take() {
            t.abort();
        }
        if !self.staged {
            self.remove_work_dir();
        }
        self.pending.take().and_then(PostExit::without_relaunch)
    }
}

async fn check(o: &UpdateOptions) -> Result<Option<Box<FoundRelease>>, String> {
    let client = http::client(o.allow_loopback_http).map_err(|e| e.to_string())?;
    let releases = if o.current.pre.is_empty() {
        match http::fetch_small(
            &client,
            &o.api_latest,
            http::ACCEPT_JSON,
            http::API_MAX,
            o.allow_loopback_http,
        )
        .await
        {
            Ok(body) => vec![release::parse_release(&body).map_err(|e| {
                tracing::info!(error = %e, "unusable release");
                "GitHub answered with an unusable release.".to_string()
            })?],
            // No published release yet.
            Err(http::FetchError::Status(404)) => Vec::new(),
            Err(e) => return Err(e.user_message()),
        }
    } else {
        let body = http::fetch_small(
            &client,
            &o.api_list,
            http::ACCEPT_JSON,
            http::API_MAX,
            o.allow_loopback_http,
        )
        .await
        .map_err(|e| e.user_message())?;
        release::parse_release_list(&body)
            .map_err(|_| "GitHub answered with an unusable release list.".to_string())?
    };
    let Some(rel) = release::pick_update(&o.current, &releases) else {
        return Ok(None);
    };
    let (action, asset, sums) = decide_action(&o.install, rel, &o.download_base);
    Ok(Some(Box::new(FoundRelease {
        release: rel.clone(),
        asset,
        sums,
        action,
    })))
}

async fn install_task(
    o: &UpdateOptions,
    found: &FoundRelease,
    dir: &std::path::Path,
    tx: &mpsc::UnboundedSender<UpdateEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PostExit, String> {
    let (Some(asset), Some(sums_asset)) = (&found.asset, &found.sums) else {
        return Err("This release has no checksum file; not installing.".into());
    };
    let client = http::client(o.allow_loopback_http).map_err(|e| e.to_string())?;
    let sums = http::fetch_small(
        &client,
        &sums_asset.url,
        http::ACCEPT_BINARY,
        http::SUMS_MAX,
        o.allow_loopback_http,
    )
    .await
    .map_err(|e| e.user_message())?;
    let sums = std::str::from_utf8(&sums)
        .ok()
        .and_then(|t| release::parse_sha256sums(t).ok())
        .ok_or("The release's checksum file is unreadable; not installing.")?;
    let want = *sums.get(&asset.name).ok_or_else(|| {
        format!(
            "This release has no checksum for {}; not installing.",
            asset.name
        )
    })?;
    let file = dir.join(&asset.name);
    let progress_tx = tx.clone();
    let got = http::download(
        &client,
        &asset.url,
        asset.size,
        &file,
        o.allow_loopback_http,
        cancel,
        move |done, total| {
            let _ = progress_tx.send(UpdateEvent::Progress { done, total });
        },
    )
    .await
    .map_err(|e| e.user_message())?;
    if got != want {
        let _ = std::fs::remove_file(&file);
        return Err("The download does not match its checksum; not installing.".into());
    }
    let _ = tx.send(UpdateEvent::Installing);
    let kind = o.install.clone();
    let version = found.release.version.clone();
    tokio::task::spawn_blocking(move || install::stage(&kind, &file, &version))
        .await
        .map_err(|e| format!("Installing failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn s() -> Schedule {
        Schedule {
            startup_delay: Duration::from_secs(15),
            interval: Duration::from_secs(6 * 3600),
            retry: Duration::from_secs(3600),
        }
    }

    const H: Duration = Duration::from_secs(3600);

    #[test]
    fn due_rules() {
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let sec = Duration::from_secs;
        // Startup delay.
        assert!(!auto_check_due(&s(), true, false, sec(5), None, w0, t0));
        assert!(auto_check_due(&s(), true, false, sec(15), None, w0, t0));
        // Off or busy.
        assert!(!auto_check_due(&s(), false, false, sec(60), None, w0, t0));
        assert!(!auto_check_due(&s(), true, true, sec(60), None, w0, t0));
        // Interval by wall clock (Instant stood still while asleep).
        let last = Some(LastCheck {
            wall: w0,
            mono: t0,
            failed: false,
        });
        assert!(!auto_check_due(&s(), true, false, H, last, w0 + 5 * H, t0));
        assert!(auto_check_due(&s(), true, false, H, last, w0 + 8 * H, t0));
        // ... or by Instant.
        assert!(auto_check_due(&s(), true, false, H, last, w0, t0 + 6 * H));
        // Clock went backwards: only Instant counts.
        assert!(!auto_check_due(
            &s(),
            true,
            false,
            H,
            last,
            w0 - 10 * H,
            t0 + H
        ));
        assert!(auto_check_due(
            &s(),
            true,
            false,
            H,
            last,
            w0 - 10 * H,
            t0 + 6 * H
        ));
        // Retry after an error sooner.
        let failed = Some(LastCheck {
            wall: w0,
            mono: t0,
            failed: true,
        });
        assert!(!auto_check_due(
            &s(),
            true,
            false,
            H,
            failed,
            w0 + H / 2,
            t0
        ));
        assert!(auto_check_due(&s(), true, false, H, failed, w0 + H, t0));
    }

    #[test]
    fn wake_times() {
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        assert_eq!(next_wake(&s(), false, false, t0, None, t0), None);
        assert_eq!(next_wake(&s(), true, true, t0, None, t0), None);
        assert_eq!(
            next_wake(&s(), true, false, t0, None, t0),
            Some(t0 + sec(15))
        );
        let now = t0 + sec(20);
        assert_eq!(next_wake(&s(), true, false, t0, None, now), Some(now));
        let last = Some(LastCheck {
            wall: SystemTime::now(),
            mono: now,
            failed: false,
        });
        // Coarse wake-ups (wall clock may pass the interval during sleep).
        assert_eq!(
            next_wake(&s(), true, false, t0, last, now),
            Some(now + WAKE_EVERY)
        );
        let late = now + 6 * H - sec(60);
        assert_eq!(
            next_wake(&s(), true, false, t0, last, late),
            Some(now + 6 * H)
        );
        assert_eq!(
            next_wake(&s(), true, false, t0, last, now + 7 * H),
            Some(now + 7 * H)
        );
    }

    fn rel(v: &str, names: &[&str]) -> Release {
        Release {
            version: Version::parse(v).unwrap(),
            tag: format!("v{v}"),
            html_url: release::RELEASES_PAGE.into(),
            prerelease_flag: false,
            assets: names
                .iter()
                .map(|n| Asset {
                    name: n.to_string(),
                    url: release::expected_download_url(
                        release::DOWNLOAD_BASE,
                        &format!("v{v}"),
                        n,
                    ),
                    size: 100,
                })
                .collect(),
        }
    }

    #[test]
    fn actions() {
        let linux = InstallKind::LinuxBinary {
            exe: Path::new("/home/u/bin/mvid-app").into(),
        };
        let full = rel(
            "0.3.0",
            &["mvid-app-0.3.0-linux-x86_64.tar.gz", "SHA256SUMS"],
        );
        let (a, asset, sums) = decide_action(&linux, &full, release::DOWNLOAD_BASE);
        assert_eq!(a, UpdateAction::Install);
        assert_eq!(asset.unwrap().name, "mvid-app-0.3.0-linux-x86_64.tar.gz");
        assert_eq!(sums.unwrap().name, "SHA256SUMS");
        // No checksum file, no asset, link-only installs, foreign base.
        let no_sums = rel("0.3.0", &["mvid-app-0.3.0-linux-x86_64.tar.gz"]);
        assert!(matches!(
            decide_action(&linux, &no_sums, release::DOWNLOAD_BASE).0,
            UpdateAction::Link { .. }
        ));
        let no_asset = rel("0.3.0", &["SHA256SUMS"]);
        assert!(matches!(
            decide_action(&linux, &no_asset, release::DOWNLOAD_BASE).0,
            UpdateAction::Link { .. }
        ));
        let link = InstallKind::LinkOnly {
            why: "because".into(),
        };
        assert_eq!(
            decide_action(&link, &full, release::DOWNLOAD_BASE).0,
            UpdateAction::Link {
                why: "because".into()
            }
        );
        assert!(matches!(
            decide_action(&linux, &full, "http://127.0.0.1:1/dl").0,
            UpdateAction::Link { .. }
        ));
        let mac = InstallKind::MacBundle {
            bundle: "/Applications/mvid.app".into(),
        };
        let m = rel("0.3.0", &["mvid-0.3.0-macos.zip", "SHA256SUMS"]);
        assert_eq!(
            decide_action(&mac, &m, release::DOWNLOAD_BASE).0,
            UpdateAction::Install
        );
    }

    #[test]
    fn view_and_dismiss() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut u = Updater::new(None, tx);
        let v = u.view("");
        assert!(!v.enabled_in_run);
        assert_eq!(v.status, UpdateStatus::Idle);
        u.check_now();
        assert!(matches!(u.view("").status, UpdateStatus::Failed(_)));
        assert!(u.install().is_err());

        let found = FoundRelease {
            release: rel("0.3.0", &[]),
            asset: None,
            sums: None,
            action: UpdateAction::Link { why: "x".into() },
        };
        u.on_event(UpdateEvent::Checked(Ok(Some(Box::new(found)))));
        let v = u.view("");
        assert_eq!(v.status, UpdateStatus::Available);
        assert_eq!(v.available.as_ref().unwrap().version, "0.3.0");
        assert!(!v.dismissed);
        assert!(u.view("0.3.0").dismissed);
        assert!(!u.view("0.2.9").dismissed);
        // A link-only update is not installed in place.
        assert!(u.install().is_err());
        u.on_event(UpdateEvent::Checked(Ok(None)));
        assert_eq!(u.view("").status, UpdateStatus::UpToDate);
        assert!(u.view("").available.is_none());
        u.on_event(UpdateEvent::Checked(Err("nope".into())));
        assert_eq!(u.view("").status, UpdateStatus::Failed("nope".into()));
        assert!(u.last.unwrap().failed);
    }

    fn installable() -> Box<FoundRelease> {
        Box::new(FoundRelease {
            release: rel("0.3.0", &[]),
            asset: None,
            sums: None,
            action: UpdateAction::Install,
        })
    }

    /// A failed automatic re-check keeps the found update (no warning next
    /// to it); a failed "Check now" says so.
    #[test]
    fn background_check_errors_stay_quiet() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut u = Updater::new(None, tx);
        u.on_event(UpdateEvent::Checked(Ok(Some(installable()))));
        // Automatic check fails.
        u.status = UpdateStatus::Checking;
        u.manual_check = false;
        u.on_event(UpdateEvent::Checked(Err("offline".into())));
        let v = u.view("");
        assert_eq!(v.status, UpdateStatus::Available);
        assert_eq!(v.available.unwrap().version, "0.3.0");
        assert!(u.last.unwrap().failed, "retries sooner");
        // "Check now" fails.
        u.status = UpdateStatus::Checking;
        u.manual_check = true;
        u.on_event(UpdateEvent::Checked(Err("offline".into())));
        assert_eq!(u.view("").status, UpdateStatus::Failed("offline".into()));
        assert!(u.view("").available.is_some());
    }

    /// Update during a check is refused with a message, not ignored.
    #[tokio::test]
    async fn update_during_a_check_says_so() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let opts = UpdateOptions::production(InstallKind::LinuxBinary {
            exe: "/nonexistent/mvid-app".into(),
        });
        let mut u = Updater::new(Some(opts), tx);
        u.on_event(UpdateEvent::Checked(Ok(Some(installable()))));
        u.status = UpdateStatus::Checking;
        let e = u.install().unwrap_err();
        assert!(e.contains("checking"), "{e}");
        assert!(u.work_dir.is_none(), "nothing was started");
    }

    #[test]
    fn installed_update_waits_for_restart() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut u = Updater::new(None, tx);
        u.on_event(UpdateEvent::Checked(Ok(Some(installable()))));
        let p = PostExit::Relaunch {
            path: "/nonexistent/mvid.app".into(),
            macos_open: true,
        };
        assert!(u.on_event(UpdateEvent::Staged(Ok(p.clone()))));
        let v = u.view("0.3.0");
        assert_eq!(v.status, UpdateStatus::ReadyToRestart);
        assert!(v.ready_to_restart() && v.busy() && !v.installing());
        assert!(u.busy(), "no new check replaces it");
        assert_eq!(u.take_restart(), Some(p.clone()));
        assert_eq!(u.view("").status, UpdateStatus::Restarting);
        assert_eq!(u.take_restart(), None);
        assert_eq!(u.shutdown(), None);

        // Quit without restarting: macOS/Linux have nothing left to do.
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut u = Updater::new(None, tx);
        u.on_event(UpdateEvent::Staged(Ok(p)));
        assert_eq!(u.shutdown(), None);
        // Windows still runs the installer, without relaunching mvid.
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut u = Updater::new(None, tx);
        let args = windows::installer_args(Path::new("C:\\mvid"), true);
        assert!(args.iter().any(|a| a == windows::RELAUNCH_ARG));
        u.on_event(UpdateEvent::Staged(Ok(PostExit::RunInstaller {
            exe: "setup.exe".into(),
            args: args.clone(),
        })));
        let want: Vec<String> = args
            .into_iter()
            .filter(|a| a != windows::RELAUNCH_ARG)
            .collect();
        assert_eq!(
            u.shutdown(),
            Some(PostExit::RunInstaller {
                exe: "setup.exe".into(),
                args: want
            })
        );
    }
}
