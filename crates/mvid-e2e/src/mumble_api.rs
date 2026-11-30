//! [`MumbleApi`] over a real Mumble connection ([`mvid_mumble::Client`]).
//!
//! This stands in for the Mumble desktop client: [`ClientApi`] answers the
//! plugin's API calls from a model of the server state, and [`pump`] feeds the
//! connection's events into that model and then into the plugin's
//! [`Callbacks`] in the same order and with the same arguments the FFI layer
//! (`exports.rs`) would see them from Mumble:
//!
//! | `ClientEvent` | model update, then callback |
//! |---|---|
//! | `Connected` | new connection id; `onServerConnected` |
//! | `UserUpdated` (new) | add user; `onUserAdded`, `onChannelEntered(prev = -1)` |
//! | `UserUpdated` (moved) | move user; `onChannelExited(old)`, `onChannelEntered(old, new)` |
//! | `UserRemoved` | remove user; `onChannelExited`, `onUserRemoved` |
//! | `ChannelUpdated` / `ChannelRemoved` | channel name / description (no callback in API 1.2) |
//! | `Synced` | synchronized, local session known; `onServerSynchronized` |
//! | `PluginData` | `onReceiveData` |
//! | `Disconnected` | connection gone; `onServerDisconnected` |
//!
//! The model is updated by the pump *before* the callback runs, and only by
//! the pump, so an API call made from inside a callback sees exactly the
//! state that callback is about (as on Mumble's main thread). Calls from the
//! plugin worker thread see the latest processed state.
//!
//! Mumble's API rules that the plugin depends on are reproduced:
//!
//! * connection functions fail with `MUMBLE_EC_CONNECTION_UNSYNCHRONIZED`
//!   before `ServerSync` and `MUMBLE_EC_CONNECTION_NOT_FOUND` for an old id;
//! * `getChannelDescription` fails with `MUMBLE_EC_UNSYNCHRONIZED_BLOB` when
//!   the server sent only the description hash (≥ 128 UTF-16 units) and the
//!   text is not cached;
//! * `sendData` checks Mumble's size limits and that every receiver exists,
//!   then sends one `PluginDataTransmission` (in call order);
//! * `log` is recorded (for assertions) instead of shown in a chat window;
//! * after [`ClientApi::set_enabled`]`(false)` (what `mumble_shutdown` does)
//!   every call fails with [`ApiError::ShuttingDown`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use mvid_mumble::{ClientEvent, ClientHandle};
use mvid_plugin::api::{ApiError, ChannelId, ConnectionId, MumbleApi, UserId};
use mvid_plugin::callbacks::Callbacks;
use mvid_plugin::ffi;
use tokio::sync::mpsc;

/// A user as the simulated Mumble client knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUser {
    /// Name.
    pub name: String,
    /// Certificate hash (empty if none).
    pub hash: String,
    /// Current channel.
    pub channel: ChannelId,
}

/// A channel as the simulated Mumble client knows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelChannel {
    /// Name.
    pub name: String,
    /// Description text, if the server sent (or we fetched) it.
    pub description: Option<String>,
    /// Description hash, if the server sent only that.
    pub description_hash: Option<Vec<u8>>,
}

/// What the simulated client knows about its server connection.
#[derive(Debug, Default)]
pub struct Model {
    /// Current connection id (incremented per connection, like Mumble).
    pub conn: ConnectionId,
    /// TLS up / handshake sent.
    pub connected: bool,
    /// `ServerSync` received.
    pub synced: bool,
    /// Local session.
    pub local: Option<UserId>,
    /// Users by session.
    pub users: BTreeMap<UserId, ModelUser>,
    /// Channels by id.
    pub channels: BTreeMap<ChannelId, ModelChannel>,
}

/// One outgoing `sendData` call.
#[derive(Debug, Clone)]
struct Outgoing {
    receivers: Vec<u32>,
    data_id: String,
    data: Vec<u8>,
}

struct Inner {
    model: Mutex<Model>,
    server_hash: String,
    out: mpsc::UnboundedSender<Outgoing>,
    logs: Mutex<Vec<String>>,
    sent: Mutex<Vec<(Vec<u32>, String, usize)>>,
    enabled: AtomicBool,
}

/// The adapter. Cheap to clone; clones share state.
#[derive(Clone)]
pub struct ClientApi {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ClientApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientApi")
            .field("model", &*self.model())
            .finish_non_exhaustive()
    }
}

fn code(c: i32) -> ApiError {
    ApiError::Code(c)
}

impl ClientApi {
    /// An adapter for `handle`. `server_hash` is what `getServerHash` returns
    /// (Mumble: SHA-1 of the server certificate). Spawns the task that
    /// performs `sendData` calls on the current tokio runtime, in order.
    pub fn new(handle: ClientHandle, server_hash: &str) -> Self {
        let (out, mut rx) = mpsc::unbounded_channel::<Outgoing>();
        tokio::spawn(async move {
            while let Some(o) = rx.recv().await {
                if let Err(e) = handle
                    .send_plugin_data(o.receivers, o.data_id, o.data)
                    .await
                {
                    tracing::debug!(error = %e, "sendData: connection closed");
                }
            }
        });
        Self {
            inner: Arc::new(Inner {
                model: Mutex::new(Model::default()),
                server_hash: server_hash.to_owned(),
                out,
                logs: Mutex::new(Vec::new()),
                sent: Mutex::new(Vec::new()),
                enabled: AtomicBool::new(true),
            }),
        }
    }

    /// Lock the model (inspection in tests).
    pub fn model(&self) -> MutexGuard<'_, Model> {
        self.inner.model.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lines the plugin posted to the "chat log".
    pub fn logs(&self) -> Vec<String> {
        self.inner
            .logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Every successful `sendData` call as (receivers, data id, length).
    pub fn sent(&self) -> Vec<(Vec<u32>, String, usize)> {
        self.inner
            .sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Allow or refuse API calls (`mumble_shutdown` disables the API first).
    pub fn set_enabled(&self, enabled: bool) {
        self.inner.enabled.store(enabled, Ordering::SeqCst);
    }

    fn check_enabled(&self) -> Result<(), ApiError> {
        if self.inner.enabled.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(ApiError::ShuttingDown)
        }
    }

    /// The model, if `conn` is the current, synchronized connection.
    fn synced(&self, conn: ConnectionId) -> Result<MutexGuard<'_, Model>, ApiError> {
        self.check_enabled()?;
        let m = self.model();
        if !m.connected || conn != m.conn {
            return Err(code(ffi::MUMBLE_EC_CONNECTION_NOT_FOUND));
        }
        if !m.synced {
            return Err(code(ffi::MUMBLE_EC_CONNECTION_UNSYNCHRONIZED));
        }
        Ok(m)
    }
}

impl MumbleApi for ClientApi {
    fn active_server_connection(&self) -> Result<ConnectionId, ApiError> {
        self.check_enabled()?;
        let m = self.model();
        if m.connected {
            Ok(m.conn)
        } else {
            Err(code(ffi::MUMBLE_EC_NO_ACTIVE_CONNECTION))
        }
    }

    fn is_connection_synchronized(&self, conn: ConnectionId) -> Result<bool, ApiError> {
        self.check_enabled()?;
        let m = self.model();
        if !m.connected || conn != m.conn {
            return Err(code(ffi::MUMBLE_EC_CONNECTION_NOT_FOUND));
        }
        Ok(m.synced)
    }

    fn local_user_id(&self, conn: ConnectionId) -> Result<UserId, ApiError> {
        self.synced(conn)?
            .local
            .ok_or(code(ffi::MUMBLE_EC_CONNECTION_UNSYNCHRONIZED))
    }

    fn user_name(&self, conn: ConnectionId, user: UserId) -> Result<String, ApiError> {
        let m = self.synced(conn)?;
        m.users
            .get(&user)
            .map(|u| u.name.clone())
            .ok_or(code(ffi::MUMBLE_EC_USER_NOT_FOUND))
    }

    fn user_hash(&self, conn: ConnectionId, user: UserId) -> Result<String, ApiError> {
        let m = self.synced(conn)?;
        m.users
            .get(&user)
            .map(|u| u.hash.clone())
            .ok_or(code(ffi::MUMBLE_EC_USER_NOT_FOUND))
    }

    fn server_hash(&self, conn: ConnectionId) -> Result<String, ApiError> {
        drop(self.synced(conn)?);
        Ok(self.inner.server_hash.clone())
    }

    fn channel_of_user(&self, conn: ConnectionId, user: UserId) -> Result<ChannelId, ApiError> {
        let m = self.synced(conn)?;
        m.users
            .get(&user)
            .map(|u| u.channel)
            .ok_or(code(ffi::MUMBLE_EC_USER_NOT_FOUND))
    }

    fn users_in_channel(
        &self,
        conn: ConnectionId,
        channel: ChannelId,
    ) -> Result<Vec<UserId>, ApiError> {
        let m = self.synced(conn)?;
        if !m.channels.contains_key(&channel) {
            return Err(code(ffi::MUMBLE_EC_CHANNEL_NOT_FOUND));
        }
        Ok(m.users
            .iter()
            .filter(|(_, u)| u.channel == channel)
            .map(|(s, _)| *s)
            .collect())
    }

    fn channel_name(&self, conn: ConnectionId, channel: ChannelId) -> Result<String, ApiError> {
        let m = self.synced(conn)?;
        m.channels
            .get(&channel)
            .map(|c| c.name.clone())
            .ok_or(code(ffi::MUMBLE_EC_CHANNEL_NOT_FOUND))
    }

    fn channel_description(
        &self,
        conn: ConnectionId,
        channel: ChannelId,
    ) -> Result<String, ApiError> {
        let m = self.synced(conn)?;
        let c = m
            .channels
            .get(&channel)
            .ok_or(code(ffi::MUMBLE_EC_CHANNEL_NOT_FOUND))?;
        match (&c.description, &c.description_hash) {
            (Some(d), _) => Ok(d.clone()),
            (None, Some(_)) => Err(code(ffi::MUMBLE_EC_UNSYNCHRONIZED_BLOB)),
            (None, None) => Ok(String::new()),
        }
    }

    fn send_data(
        &self,
        conn: ConnectionId,
        receivers: &[UserId],
        data: &[u8],
        data_id: &str,
    ) -> Result<(), ApiError> {
        let m = self.synced(conn)?;
        if data.len() > mvid_proto::MUMBLE_MAX_DATA_LENGTH {
            return Err(code(ffi::MUMBLE_EC_DATA_TOO_BIG));
        }
        if data_id.len() > mvid_proto::MUMBLE_MAX_DATA_ID_LENGTH {
            return Err(code(ffi::MUMBLE_EC_DATA_ID_TOO_LONG));
        }
        if receivers.iter().any(|r| !m.users.contains_key(r)) {
            return Err(code(ffi::MUMBLE_EC_USER_NOT_FOUND));
        }
        drop(m);
        if receivers.is_empty() {
            // Mumble accepts and sends nothing.
            return Ok(());
        }
        self.inner
            .out
            .send(Outgoing {
                receivers: receivers.to_vec(),
                data_id: data_id.to_owned(),
                data: data.to_vec(),
            })
            .map_err(|_| code(ffi::MUMBLE_EC_NO_ACTIVE_CONNECTION))?;
        self.inner
            .sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((receivers.to_vec(), data_id.to_owned(), data.len()));
        Ok(())
    }

    fn log(&self, message: &str) -> Result<(), ApiError> {
        self.check_enabled()?;
        tracing::info!(target: "mvid_e2e::chat", "{message}");
        self.inner
            .logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(message.to_owned());
        Ok(())
    }
}

/// Simulated latency of Mumble's main thread per callback (none by default).
#[derive(Debug, Clone, Copy, Default)]
pub struct PumpOptions {
    /// Sleep this long before each callback.
    pub callback_delay: Option<Duration>,
}

fn ch(id: u32) -> ChannelId {
    ChannelId::try_from(id).unwrap_or(ChannelId::MAX)
}

/// Feed `events` into `api`'s model and into `callbacks`, until the
/// connection ends. Mirrors what Mumble does on its main / network threads.
pub async fn pump(
    api: ClientApi,
    callbacks: Arc<Callbacks<ClientApi>>,
    mut events: mpsc::Receiver<ClientEvent>,
    opts: PumpOptions,
) {
    while let Some(ev) = events.recv().await {
        if let Some(d) = opts.callback_delay {
            tokio::time::sleep(d).await;
        }
        let conn = api.model().conn;
        match ev {
            ClientEvent::Connected => {
                let conn = {
                    let mut m = api.model();
                    m.conn += 1;
                    m.connected = true;
                    m.synced = false;
                    m.local = None;
                    m.users.clear();
                    m.channels.clear();
                    m.conn
                };
                callbacks.on_server_connected(conn);
            }
            ClientEvent::Synced { session, .. } => {
                {
                    let mut m = api.model();
                    m.synced = true;
                    m.local = Some(session);
                }
                callbacks.on_server_synchronized(conn);
            }
            ClientEvent::UserUpdated {
                user,
                previous_channel,
                is_new,
            } => {
                let old = {
                    let mut m = api.model();
                    m.users
                        .insert(
                            user.session,
                            ModelUser {
                                name: user.name.clone(),
                                hash: user.hash.clone().unwrap_or_default(),
                                channel: ch(user.channel_id),
                            },
                        )
                        .map(|u| u.channel)
                };
                let new = ch(user.channel_id);
                if is_new || old.is_none() {
                    callbacks.on_user_added(conn, user.session);
                    callbacks.on_channel_entered(conn, user.session, -1, new);
                } else {
                    let prev = previous_channel.map(ch).or(old).unwrap_or(new);
                    if prev != new {
                        callbacks.on_channel_exited(conn, user.session, prev);
                        callbacks.on_channel_entered(conn, user.session, prev, new);
                    }
                }
            }
            ClientEvent::UserRemoved { session, .. } => {
                let old = api.model().users.remove(&session);
                if let Some(u) = old {
                    callbacks.on_channel_exited(conn, session, u.channel);
                }
                callbacks.on_user_removed(conn, session);
            }
            ClientEvent::ChannelUpdated { channel, .. } => {
                api.model().channels.insert(
                    ch(channel.id),
                    ModelChannel {
                        name: channel.name.clone(),
                        description: channel.description.clone(),
                        description_hash: channel.description_hash.clone(),
                    },
                );
            }
            ClientEvent::ChannelRemoved { id, .. } => {
                api.model().channels.remove(&ch(id));
            }
            ClientEvent::PluginData {
                sender,
                data_id,
                data,
                ..
            } => {
                callbacks.on_receive_data(conn, sender, &data, &data_id);
            }
            ClientEvent::Disconnected { reason } => {
                tracing::info!(%reason, "simulated Mumble client disconnected");
                {
                    let mut m = api.model();
                    m.connected = false;
                    m.synced = false;
                }
                callbacks.on_server_disconnected(conn);
            }
            ClientEvent::TextMessage { .. }
            | ClientEvent::PermissionDenied(_)
            | ClientEvent::Rejected { .. } => {}
        }
    }
}
