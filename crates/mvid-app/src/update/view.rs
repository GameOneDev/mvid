//! What the UI shows about updates. Plain data, also built without the
//! `updater` feature (then updates are always off: [`UpdateView::enabled_in_run`]
//! is `false`).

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
