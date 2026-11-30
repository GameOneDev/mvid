//! In-memory [`MumbleApi`] for tests (and for other crates' test harnesses).
//!
//! Models one server connection: users with names/hashes/channels, channels
//! with names/descriptions, and records every `sendData` and `log` call.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::api::{ApiError, ChannelId, ConnectionId, MumbleApi, UserId};
use crate::ffi;

/// One recorded `sendData` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentData {
    /// Connection id passed.
    pub conn: ConnectionId,
    /// Receivers passed.
    pub receivers: Vec<UserId>,
    /// Payload.
    pub data: Vec<u8>,
    /// Data id.
    pub data_id: String,
}

/// A simulated user.
#[derive(Debug, Clone)]
pub struct MockUser {
    /// Display name.
    pub name: String,
    /// Certificate hash.
    pub hash: String,
    /// Current channel.
    pub channel: ChannelId,
}

/// A simulated channel.
#[derive(Debug, Clone)]
pub struct MockChannel {
    /// Name.
    pub name: String,
    /// Description, or the Mumble error code returned for it
    /// (e.g. `MUMBLE_EC_UNSYNCHRONIZED_BLOB`).
    pub description: Result<String, i32>,
}

/// Mutable state behind a [`MockApi`].
#[derive(Debug)]
pub struct MockState {
    /// The connection id.
    pub conn: ConnectionId,
    /// Whether the connection is synchronized; connection calls fail otherwise.
    pub synced: bool,
    /// Local user's session.
    pub local: UserId,
    /// Server hash.
    pub server_hash: String,
    /// Users by session.
    pub users: BTreeMap<UserId, MockUser>,
    /// Channels by id.
    pub channels: BTreeMap<ChannelId, MockChannel>,
    /// Recorded `sendData` calls.
    pub sent: Vec<SentData>,
    /// Recorded `log` calls.
    pub logs: Vec<String>,
    /// Error codes returned by the next `sendData` calls (front first).
    pub send_failures: VecDeque<i32>,
    /// Number of API calls made (all functions).
    pub calls: usize,
}

/// Cloneable handle to a simulated Mumble client. Clones share state.
#[derive(Debug, Clone)]
pub struct MockApi {
    inner: Arc<Mutex<MockState>>,
}

impl MockApi {
    /// A synchronized connection with `local` (named `local_name`) in the root
    /// channel.
    pub fn new(local: UserId, local_name: &str) -> Self {
        let mut users = BTreeMap::new();
        users.insert(
            local,
            MockUser {
                name: local_name.into(),
                hash: format!("{:040x}", local as u128 * 0x1234_5678_9abc_def1),
                channel: 0,
            },
        );
        let mut channels = BTreeMap::new();
        channels.insert(
            0,
            MockChannel {
                name: "Root".into(),
                description: Ok(String::new()),
            },
        );
        Self {
            inner: Arc::new(Mutex::new(MockState {
                conn: 1,
                synced: true,
                local,
                server_hash: "serverhash".into(),
                users,
                channels,
                sent: Vec::new(),
                logs: Vec::new(),
                send_failures: VecDeque::new(),
                calls: 0,
            })),
        }
    }

    /// Lock the state for direct inspection / mutation.
    pub fn state(&self) -> MutexGuard<'_, MockState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Add (or replace) a user.
    pub fn add_user(&self, session: UserId, name: &str, hash: &str, channel: ChannelId) {
        self.state().users.insert(
            session,
            MockUser {
                name: name.into(),
                hash: hash.into(),
                channel,
            },
        );
    }

    /// Remove a user.
    pub fn remove_user(&self, session: UserId) {
        self.state().users.remove(&session);
    }

    /// Move a user to `channel`.
    pub fn move_user(&self, session: UserId, channel: ChannelId) {
        if let Some(u) = self.state().users.get_mut(&session) {
            u.channel = channel;
        }
    }

    /// Add (or replace) a channel.
    pub fn add_channel(&self, id: ChannelId, name: &str) {
        self.state().channels.insert(
            id,
            MockChannel {
                name: name.into(),
                description: Ok(String::new()),
            },
        );
    }

    /// Set a channel's description result.
    pub fn set_description(&self, id: ChannelId, description: Result<String, i32>) {
        if let Some(c) = self.state().channels.get_mut(&id) {
            c.description = description;
        }
    }

    /// Make the next `n` `sendData` calls fail with `code`.
    pub fn fail_next_sends(&self, code: i32, n: usize) {
        let mut s = self.state();
        for _ in 0..n {
            s.send_failures.push_back(code);
        }
    }

    /// Drain recorded `sendData` calls.
    pub fn take_sent(&self) -> Vec<SentData> {
        std::mem::take(&mut self.state().sent)
    }

    /// Copy of recorded log lines.
    pub fn logs(&self) -> Vec<String> {
        self.state().logs.clone()
    }

    /// Connection id.
    pub fn conn(&self) -> ConnectionId {
        self.state().conn
    }

    fn connected(&self, conn: ConnectionId) -> Result<MutexGuard<'_, MockState>, ApiError> {
        let mut s = self.state();
        s.calls += 1;
        if conn != s.conn {
            return Err(ApiError::Code(ffi::MUMBLE_EC_CONNECTION_NOT_FOUND));
        }
        if !s.synced {
            return Err(ApiError::Code(ffi::MUMBLE_EC_CONNECTION_UNSYNCHRONIZED));
        }
        Ok(s)
    }
}

impl MumbleApi for MockApi {
    fn active_server_connection(&self) -> Result<ConnectionId, ApiError> {
        let mut s = self.state();
        s.calls += 1;
        Ok(s.conn)
    }

    fn is_connection_synchronized(&self, conn: ConnectionId) -> Result<bool, ApiError> {
        let mut s = self.state();
        s.calls += 1;
        if conn != s.conn {
            return Err(ApiError::Code(ffi::MUMBLE_EC_CONNECTION_NOT_FOUND));
        }
        Ok(s.synced)
    }

    fn local_user_id(&self, conn: ConnectionId) -> Result<UserId, ApiError> {
        Ok(self.connected(conn)?.local)
    }

    fn user_name(&self, conn: ConnectionId, user: UserId) -> Result<String, ApiError> {
        let s = self.connected(conn)?;
        s.users
            .get(&user)
            .map(|u| u.name.clone())
            .ok_or(ApiError::Code(ffi::MUMBLE_EC_USER_NOT_FOUND))
    }

    fn user_hash(&self, conn: ConnectionId, user: UserId) -> Result<String, ApiError> {
        let s = self.connected(conn)?;
        s.users
            .get(&user)
            .map(|u| u.hash.clone())
            .ok_or(ApiError::Code(ffi::MUMBLE_EC_USER_NOT_FOUND))
    }

    fn server_hash(&self, conn: ConnectionId) -> Result<String, ApiError> {
        Ok(self.connected(conn)?.server_hash.clone())
    }

    fn channel_of_user(&self, conn: ConnectionId, user: UserId) -> Result<ChannelId, ApiError> {
        let s = self.connected(conn)?;
        s.users
            .get(&user)
            .map(|u| u.channel)
            .ok_or(ApiError::Code(ffi::MUMBLE_EC_USER_NOT_FOUND))
    }

    fn users_in_channel(
        &self,
        conn: ConnectionId,
        channel: ChannelId,
    ) -> Result<Vec<UserId>, ApiError> {
        let s = self.connected(conn)?;
        if !s.channels.contains_key(&channel) {
            return Err(ApiError::Code(ffi::MUMBLE_EC_CHANNEL_NOT_FOUND));
        }
        Ok(s.users
            .iter()
            .filter(|(_, u)| u.channel == channel)
            .map(|(id, _)| *id)
            .collect())
    }

    fn channel_name(&self, conn: ConnectionId, channel: ChannelId) -> Result<String, ApiError> {
        let s = self.connected(conn)?;
        s.channels
            .get(&channel)
            .map(|c| c.name.clone())
            .ok_or(ApiError::Code(ffi::MUMBLE_EC_CHANNEL_NOT_FOUND))
    }

    fn channel_description(
        &self,
        conn: ConnectionId,
        channel: ChannelId,
    ) -> Result<String, ApiError> {
        let s = self.connected(conn)?;
        match s.channels.get(&channel) {
            Some(c) => c.description.clone().map_err(ApiError::Code),
            None => Err(ApiError::Code(ffi::MUMBLE_EC_CHANNEL_NOT_FOUND)),
        }
    }

    fn send_data(
        &self,
        conn: ConnectionId,
        receivers: &[UserId],
        data: &[u8],
        data_id: &str,
    ) -> Result<(), ApiError> {
        let mut s = self.connected(conn)?;
        if let Some(code) = s.send_failures.pop_front() {
            return Err(ApiError::Code(code));
        }
        if data.len() > mvid_proto::MUMBLE_MAX_DATA_LENGTH {
            return Err(ApiError::Code(ffi::MUMBLE_EC_DATA_TOO_BIG));
        }
        if data_id.len() > mvid_proto::MUMBLE_MAX_DATA_ID_LENGTH {
            return Err(ApiError::Code(ffi::MUMBLE_EC_DATA_ID_TOO_LONG));
        }
        if receivers.iter().any(|r| !s.users.contains_key(r)) {
            return Err(ApiError::Code(ffi::MUMBLE_EC_USER_NOT_FOUND));
        }
        s.sent.push(SentData {
            conn,
            receivers: receivers.to_vec(),
            data: data.to_vec(),
            data_id: data_id.into(),
        });
        Ok(())
    }

    fn log(&self, message: &str) -> Result<(), ApiError> {
        let mut s = self.state();
        s.calls += 1;
        s.logs.push(message.into());
        Ok(())
    }
}
