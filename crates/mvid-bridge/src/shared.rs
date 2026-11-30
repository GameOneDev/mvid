//! State shared between the Mumble connection loop and the HTTP server.

use std::sync::{Mutex, MutexGuard, RwLock};

use mvid_mumble::{SharedState, State};
use serde::Serialize;

use crate::request::ChannelPolicy;
use crate::rooms::RoomTracker;

/// Shared bridge state. Cheap to access; never hold a guard across `.await`.
#[derive(Debug)]
pub struct Shared {
    server_key: String,
    policy: ChannelPolicy,
    mirror: RwLock<Option<SharedState>>,
    tracker: Mutex<RoomTracker>,
}

/// Body of `GET /healthz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    /// Always `"ok"` while the process serves requests.
    pub status: &'static str,
    /// Connected and synced to Mumble.
    pub mumble_connected: bool,
    /// Users on the Mumble server (excluding the bridge).
    pub users: usize,
    /// LiveKit rooms with tracked participants or issued tokens.
    pub rooms: usize,
    /// Tracked (identity, room) pairs.
    pub participants: usize,
    /// Server key used in room names.
    pub server_key: String,
}

impl Shared {
    /// New shared state with no Mumble connection.
    pub fn new(server_key: impl Into<String>, policy: ChannelPolicy) -> Self {
        Self {
            server_key: server_key.into(),
            policy,
            mirror: RwLock::new(None),
            tracker: Mutex::new(RoomTracker::new()),
        }
    }

    /// Room-name server key.
    pub fn server_key(&self) -> &str {
        &self.server_key
    }

    /// Channel allow-list.
    pub fn policy(&self) -> &ChannelPolicy {
        &self.policy
    }

    /// Installs (or clears, on disconnect) the current connection's mirror.
    pub fn set_mirror(&self, mirror: Option<SharedState>) {
        *self.mirror.write().unwrap_or_else(|e| e.into_inner()) = mirror;
    }

    /// Runs `f` with the Mumble mirror if connected and synced, else `None`.
    pub fn with_state<R>(&self, f: impl FnOnce(Option<&State>) -> R) -> R {
        let guard = self.mirror.read().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(shared) => {
                let st = shared.read().unwrap_or_else(|e| e.into_inner());
                if st.synced { f(Some(&st)) } else { f(None) }
            }
            None => f(None),
        }
    }

    /// Locks the room tracker.
    pub fn tracker(&self) -> MutexGuard<'_, RoomTracker> {
        self.tracker.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Health/status snapshot.
    pub fn status(&self) -> Status {
        let (connected, users) = self.with_state(|st| match st {
            Some(st) => (
                true,
                st.users.keys().filter(|s| Some(**s) != st.session).count(),
            ),
            None => (false, 0),
        });
        let tracker = self.tracker();
        Status {
            status: "ok",
            mumble_connected: connected,
            users,
            rooms: tracker.room_count(),
            participants: tracker.len(),
            server_key: self.server_key.clone(),
        }
    }
}
