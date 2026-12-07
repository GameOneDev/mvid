//! Self-update, built without the `updater` feature: the names the
//! controller ([`crate::core`]) and the UI use, with nothing behind them.
//! [`Updater`] never checks, downloads or installs anything, and
//! [`UpdateOptions`] and [`PostExit`] have no values, so an update can
//! neither be configured nor be pending.

use std::time::Instant;

use tokio::sync::mpsc;

#[path = "view.rs"]
mod view;

pub use view::{AvailableUpdate, UpdateAction, UpdateStatus, UpdateView};

/// No updater in this build: there are no options to start one with.
#[derive(Clone, Debug)]
pub enum UpdateOptions {}

/// No updater in this build: nothing ever runs after exit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostExit {}

/// No updater in this build: no update task reports anything.
#[derive(Debug)]
pub enum UpdateEvent {}

/// Never called with a value ([`PostExit`] has none).
pub fn run_post_exit(p: PostExit) {
    match p {}
}

/// The update state machine of a build without updates: always idle.
pub struct Updater;

impl Updater {
    pub fn new(opts: Option<UpdateOptions>, _tx: mpsc::UnboundedSender<UpdateEvent>) -> Self {
        if let Some(o) = opts {
            match o {}
        }
        Self
    }

    pub fn busy(&self) -> bool {
        false
    }

    pub fn view(&self, _dismissed_version: &str) -> UpdateView {
        UpdateView {
            enabled_in_run: false,
            current: crate::APP_VERSION.to_string(),
            ..Default::default()
        }
    }

    pub fn next_wake(&self, _auto_update: bool) -> Option<Instant> {
        None
    }

    pub fn poll(&mut self, _auto_update: bool) {}

    pub fn check_now(&mut self) {}

    pub fn install(&mut self) -> Result<(), String> {
        Err("This build of mvid does not update itself.".into())
    }

    pub fn on_event(&mut self, ev: UpdateEvent) -> bool {
        match ev {}
    }

    pub fn ready_to_restart(&self) -> bool {
        false
    }

    pub fn take_restart(&mut self) -> Option<PostExit> {
        None
    }

    pub fn shutdown(&mut self) -> Option<PostExit> {
        None
    }
}
