//! Mumble callback handlers, independent of FFI.
//!
//! The `#[no_mangle]` exports in [`crate::exports`] forward to [`Callbacks`].
//! Rules (see the plugin threading notes in the design):
//!
//! * Main-thread callbacks (`onServerSynchronized`, channel/user callbacks,
//!   `onReceiveData`) may call the API — such calls run inline — so they
//!   gather whatever the worker needs (names, hashes, roster) right here and
//!   push an owned [`Input`] to the worker. They never block or wait on it.
//! * Network-thread callbacks (`onServerConnected` / `onServerDisconnected`)
//!   only flip an atomic and push an event; no API calls.
//! * Events before `onServerSynchronized` are ignored; the full state is
//!   re-queried at sync.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use tokio::sync::mpsc::UnboundedSender;

use crate::api::{ApiError, ChannelId, ConnectionId, MumbleApi, ROOT_CHANNEL, UserId};

/// A user as seen at gather time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserInfo {
    /// Session id.
    pub session: UserId,
    /// Display name.
    pub name: String,
    /// Certificate hash (may be empty).
    pub hash: String,
}

/// The local user's channel and its members (including the local user).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterSnapshot {
    /// Connection the snapshot belongs to.
    pub conn: ConnectionId,
    /// Local session id.
    pub local_session: UserId,
    /// Local user's channel.
    pub channel_id: ChannelId,
    /// That channel's name.
    pub channel_name: String,
    /// Everyone in the channel, local user included.
    pub users: Vec<UserInfo>,
}

/// Everything read at `onServerSynchronized`.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSnapshot {
    /// Local user name.
    pub local_name: String,
    /// Local certificate hash.
    pub local_hash: String,
    /// `getServerHash`.
    pub server_hash: String,
    /// Current channel.
    pub roster: RosterSnapshot,
    /// Root channel description (or why it could not be read).
    pub root_description: Result<String, ApiError>,
}

/// One received plugin message, with the sender's identity read at receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPacket {
    /// Connection.
    pub conn: ConnectionId,
    /// Sender session (stamped by the server).
    pub sender: UserId,
    /// Data id (starts with `mvid/`).
    pub data_id: String,
    /// Payload.
    pub data: Vec<u8>,
    /// `getUserHash(sender)` at receipt time (empty if unavailable).
    pub sender_hash: String,
    /// `getUserName(sender)` at receipt time (empty if unavailable).
    pub sender_name: String,
}

/// Events pushed from Mumble callbacks to the worker.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// Connecting (network thread). Connection APIs are not usable yet.
    ServerConnected(ConnectionId),
    /// Synchronized: full state.
    ServerSynchronized(Box<ServerSnapshot>),
    /// Synchronized, but reading the server state failed; the worker retries
    /// the gather itself (cross-thread API calls).
    SyncFailed(ConnectionId),
    /// Disconnected (network thread).
    ServerDisconnected(ConnectionId),
    /// The local channel or its membership may have changed.
    Roster(RosterSnapshot),
    /// A user left the server.
    UserRemoved {
        /// Connection.
        conn: ConnectionId,
        /// Session that left.
        session: UserId,
    },
    /// Plugin data for us.
    Data(DataPacket),
}

/// Read the local user's channel and its members. Main thread only (inline).
pub fn gather_roster<A: MumbleApi>(
    api: &A,
    conn: ConnectionId,
) -> Result<RosterSnapshot, ApiError> {
    let local = api.local_user_id(conn)?;
    let channel_id = api.channel_of_user(conn, local)?;
    let channel_name = api.channel_name(conn, channel_id).unwrap_or_default();
    let mut users = Vec::new();
    for session in api.users_in_channel(conn, channel_id)? {
        users.push(UserInfo {
            session,
            name: api.user_name(conn, session).unwrap_or_default(),
            hash: api.user_hash(conn, session).unwrap_or_default(),
        });
    }
    Ok(RosterSnapshot {
        conn,
        local_session: local,
        channel_id,
        channel_name,
        users,
    })
}

/// Read everything needed after sync. Main thread only (inline).
pub fn gather_server<A: MumbleApi>(
    api: &A,
    conn: ConnectionId,
) -> Result<ServerSnapshot, ApiError> {
    let roster = gather_roster(api, conn)?;
    let local = roster.local_session;
    Ok(ServerSnapshot {
        local_name: api.user_name(conn, local).unwrap_or_default(),
        local_hash: api.user_hash(conn, local).unwrap_or_default(),
        server_hash: api.server_hash(conn).unwrap_or_default(),
        root_description: api.channel_description(conn, ROOT_CHANNEL),
        roster,
    })
}

/// Callback handlers. One instance per plugin activation.
pub struct Callbacks<A: MumbleApi> {
    api: A,
    tx: UnboundedSender<Input>,
    synced: AtomicBool,
    conn: AtomicI32,
}

impl<A: MumbleApi> Callbacks<A> {
    /// Handlers that push to `tx` (the worker's input channel).
    pub fn new(api: A, tx: UnboundedSender<Input>) -> Self {
        Self {
            api,
            tx,
            synced: AtomicBool::new(false),
            conn: AtomicI32::new(-1),
        }
    }

    fn push(&self, input: Input) {
        if self.tx.send(input).is_err() {
            tracing::debug!("worker gone; dropping callback event");
        }
    }

    /// Whether we consider the current connection synchronized.
    pub fn is_synced(&self) -> bool {
        self.synced.load(Ordering::SeqCst)
    }

    /// Called from `mumble_init` (main thread): if the plugin is enabled while
    /// already connected, behave as if `onServerSynchronized` just fired.
    pub fn check_already_synced(&self) {
        let Ok(conn) = self.api.active_server_connection() else {
            return;
        };
        if matches!(self.api.is_connection_synchronized(conn), Ok(true)) {
            tracing::info!(conn, "plugin started on an already synchronized connection");
            self.on_server_synchronized(conn);
        }
    }

    /// `mumble_onServerConnected` (network thread).
    pub fn on_server_connected(&self, conn: ConnectionId) {
        self.synced.store(false, Ordering::SeqCst);
        self.conn.store(conn, Ordering::SeqCst);
        self.push(Input::ServerConnected(conn));
    }

    /// `mumble_onServerDisconnected` (network thread).
    pub fn on_server_disconnected(&self, conn: ConnectionId) {
        if self.conn.load(Ordering::SeqCst) == conn {
            self.synced.store(false, Ordering::SeqCst);
        }
        self.push(Input::ServerDisconnected(conn));
    }

    /// `mumble_onServerSynchronized` (main thread).
    pub fn on_server_synchronized(&self, conn: ConnectionId) {
        self.conn.store(conn, Ordering::SeqCst);
        self.synced.store(true, Ordering::SeqCst);
        match gather_server(&self.api, conn) {
            Ok(snap) => self.push(Input::ServerSynchronized(Box::new(snap))),
            Err(e) => {
                tracing::warn!(conn, error = %e, "could not read server state at sync");
                self.push(Input::SyncFailed(conn));
            }
        }
    }

    fn relevant(&self, conn: ConnectionId) -> bool {
        self.is_synced() && self.conn.load(Ordering::SeqCst) == conn
    }

    fn local_channel(&self, conn: ConnectionId) -> Option<(UserId, ChannelId)> {
        let local = self.api.local_user_id(conn).ok()?;
        let ch = self.api.channel_of_user(conn, local).ok()?;
        Some((local, ch))
    }

    fn push_roster(&self, conn: ConnectionId) {
        match gather_roster(&self.api, conn) {
            Ok(r) => self.push(Input::Roster(r)),
            Err(e) => tracing::debug!(error = %e, "roster read failed"),
        }
    }

    /// `mumble_onChannelEntered` (main thread).
    pub fn on_channel_entered(
        &self,
        conn: ConnectionId,
        user: UserId,
        previous: ChannelId,
        new: ChannelId,
    ) {
        if !self.relevant(conn) {
            return;
        }
        let Some((local, mine)) = self.local_channel(conn) else {
            return;
        };
        if user == local || previous == mine || new == mine {
            self.push_roster(conn);
        }
    }

    /// `mumble_onChannelExited` (main thread).
    pub fn on_channel_exited(&self, conn: ConnectionId, user: UserId, channel: ChannelId) {
        if !self.relevant(conn) {
            return;
        }
        let Some((local, mine)) = self.local_channel(conn) else {
            return;
        };
        if user != local && channel == mine {
            self.push_roster(conn);
        }
    }

    /// `mumble_onUserAdded` (main thread). New users show up through
    /// `onChannelEntered`; nothing to do here.
    pub fn on_user_added(&self, _conn: ConnectionId, _user: UserId) {}

    /// `mumble_onUserRemoved` (main thread).
    pub fn on_user_removed(&self, conn: ConnectionId, user: UserId) {
        if self.relevant(conn) {
            self.push(Input::UserRemoved {
                conn,
                session: user,
            });
        }
    }

    /// `mumble_onReceiveData` (main thread). Returns whether the data is ours
    /// (its id starts with `mvid/`), which stops Mumble offering it to other
    /// plugins.
    pub fn on_receive_data(
        &self,
        conn: ConnectionId,
        sender: UserId,
        data: &[u8],
        data_id: &str,
    ) -> bool {
        if !data_id.starts_with(mvid_proto::DATA_ID_PREFIX) {
            return false;
        }
        if !self.relevant(conn) {
            return true;
        }
        if data.len() > mvid_proto::MUMBLE_MAX_DATA_LENGTH {
            tracing::debug!(sender, len = data.len(), "oversized plugin data dropped");
            return true;
        }
        let sender_hash = self.api.user_hash(conn, sender).unwrap_or_default();
        let sender_name = self.api.user_name(conn, sender).unwrap_or_default();
        self.push(Input::Data(DataPacket {
            conn,
            sender,
            data_id: data_id.to_owned(),
            data: data.to_vec(),
            sender_hash,
            sender_name,
        }));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi;
    use crate::mock::MockApi;
    use tokio::sync::mpsc;

    fn setup() -> (MockApi, Callbacks<MockApi>, mpsc::UnboundedReceiver<Input>) {
        let api = MockApi::new(1, "alice");
        api.add_channel(5, "Games");
        api.add_user(2, "bob", "bobhash", 0);
        api.add_user(3, "carol", "carolhash", 5);
        let (tx, rx) = mpsc::unbounded_channel();
        (api.clone(), Callbacks::new(api, tx), rx)
    }

    #[test]
    fn ignores_events_before_sync_and_gathers_at_sync() {
        let (api, cb, mut rx) = setup();
        let conn = api.conn();
        cb.on_server_connected(conn);
        assert_eq!(rx.try_recv().unwrap(), Input::ServerConnected(conn));
        cb.on_channel_entered(conn, 2, -1, 0);
        assert!(rx.try_recv().is_err(), "pre-sync events ignored");
        assert!(cb.on_receive_data(conn, 2, b"x", "mvid/hello"));
        assert!(rx.try_recv().is_err());

        cb.on_server_synchronized(conn);
        let Input::ServerSynchronized(snap) = rx.try_recv().unwrap() else {
            panic!("expected snapshot")
        };
        assert_eq!(snap.local_name, "alice");
        assert_eq!(snap.roster.channel_id, 0);
        let sessions: Vec<_> = snap.roster.users.iter().map(|u| u.session).collect();
        assert_eq!(sessions, vec![1, 2]);
        assert_eq!(snap.root_description, Ok(String::new()));
    }

    #[test]
    fn channel_events_only_for_our_channel() {
        let (api, cb, mut rx) = setup();
        let conn = api.conn();
        cb.on_server_synchronized(conn);
        let _ = rx.try_recv();
        // carol moves around elsewhere: irrelevant.
        cb.on_channel_entered(conn, 3, 5, 6);
        assert!(rx.try_recv().is_err());
        // carol joins us.
        api.move_user(3, 0);
        cb.on_channel_entered(conn, 3, 5, 0);
        let Input::Roster(r) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(r.users.len(), 3);
        // we move.
        api.move_user(1, 5);
        cb.on_channel_entered(conn, 1, 0, 5);
        let Input::Roster(r) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(r.channel_id, 5);
        assert_eq!(r.channel_name, "Games");
    }

    #[test]
    fn receive_data_filters_prefix_and_reads_identity() {
        let (api, cb, mut rx) = setup();
        let conn = api.conn();
        cb.on_server_synchronized(conn);
        let _ = rx.try_recv();
        assert!(!cb.on_receive_data(conn, 2, b"x", "other/thing"));
        assert!(rx.try_recv().is_err());
        assert!(cb.on_receive_data(conn, 2, b"abc", "mvid/sig"));
        let Input::Data(p) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(p.sender_hash, "bobhash");
        assert_eq!(p.sender_name, "bob");
        assert_eq!(p.data, b"abc");
    }

    #[test]
    fn failed_gather_at_sync_is_reported() {
        let (api, cb, mut rx) = setup();
        api.state().synced = false;
        cb.on_server_synchronized(api.conn());
        assert_eq!(rx.try_recv().unwrap(), Input::SyncFailed(api.conn()));
    }

    #[test]
    fn unsynchronized_blob_is_reported() {
        let (api, cb, mut rx) = setup();
        api.set_description(0, Err(ffi::MUMBLE_EC_UNSYNCHRONIZED_BLOB));
        cb.on_server_synchronized(api.conn());
        let Input::ServerSynchronized(snap) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(snap.root_description.unwrap_err().is_unsynchronized_blob());
    }
}
