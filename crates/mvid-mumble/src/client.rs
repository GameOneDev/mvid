//! Async Mumble control-channel client (bot).
//!
//! [`Client::connect`] performs TCP + TLS, sends `Version` and `Authenticate`,
//! and spawns a background task that
//! * keeps the [`State`] mirror up to date (shared with every [`ClientHandle`]),
//! * emits [`ClientEvent`]s on the returned channel,
//! * sends a `Ping` every [`Timeouts::ping_interval`] and disconnects when
//!   nothing was received for [`Timeouts::idle`],
//! * ignores `UDPTunnel` (voice) and other irrelevant messages.
//!
//! The event channel is bounded ([`EVENT_CHANNEL_CAPACITY`]). A consumer that
//! stops draining it applies backpressure: the connection stops reading from
//! the server until there is room again. Keepalive pings are sent by the
//! writer task, so they continue meanwhile (the server does not time us out),
//! and [`ClientHandle::disconnect`] / dropping the handles still take effect
//! promptly; events not yet queued are then discarded.
//!
//! The task ends (and [`ClientEvent::Disconnected`] is emitted last) when the
//! server closes the connection, rejects or kicks us, times out, on any I/O/TLS
//! error, when [`ClientHandle::disconnect`] is called, or when every
//! `ClientHandle` clone has been dropped. Reconnecting is the caller's job.

use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::codec::Framed;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{debug, info, trace, warn};

use crate::cert::Identity;
use crate::codec::{FrameCodec, RawFrame};
use crate::error::{Error, Result};
use crate::msg::{Message, version_message};
use crate::proto;
use crate::state::{Channel, State, User};
use crate::tls::{ServerVerification, client_config, server_name};

/// Default Mumble port.
pub const DEFAULT_PORT: u16 = 64738;

/// Capacity of the event channel returned by [`Client::connect`].
pub const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Capacity of the outbound message queue.
const OUTBOUND_CAPACITY: usize = 512;

/// Timing parameters of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Bound on TCP connect and on the TLS handshake (each). Default 10 s.
    pub connect: Duration,
    /// Interval between keepalive pings. Default 5 s.
    pub ping_interval: Duration,
    /// Disconnect if nothing was received for this long. Default 30 s.
    pub idle: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            ping_interval: Duration::from_secs(5),
            idle: Duration::from_secs(30),
        }
    }
}

/// Connection parameters.
#[derive(Clone)]
pub struct ClientConfig {
    /// Server host name or IP literal.
    pub host: String,
    /// Server port (usually [`DEFAULT_PORT`]).
    pub port: u16,
    /// User name to authenticate with.
    pub username: String,
    /// Server password, if any.
    pub password: Option<String>,
    /// Access tokens.
    pub tokens: Vec<String>,
    /// Our client certificate and key (determines our user hash).
    pub identity: Identity,
    /// Expected server certificate SHA-1 (hex). Takes precedence over
    /// `accept_invalid_server_cert`.
    pub server_pin: Option<String>,
    /// Accept any server certificate if no pin is set (development only).
    /// If both this is false and `server_pin` is `None`, normal WebPKI
    /// validation (Mozilla roots + hostname) is used.
    pub accept_invalid_server_cert: bool,
    /// Authenticate as a bot (`client_type = 1`): not counted as a user.
    pub client_type_bot: bool,
    /// Release string sent in `Version` (e.g. `"mvid-bridge 0.1.0"`).
    pub version: String,
    /// Timing parameters.
    pub timeouts: Timeouts,
}

impl std::fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("tokens", &self.tokens.len())
            .field("identity", &self.identity)
            .field("server_pin", &self.server_pin)
            .field(
                "accept_invalid_server_cert",
                &self.accept_invalid_server_cert,
            )
            .field("client_type_bot", &self.client_type_bot)
            .field("version", &self.version)
            .field("timeouts", &self.timeouts)
            .finish()
    }
}

impl ClientConfig {
    /// A config with defaults: no password/tokens, WebPKI server validation,
    /// bot client type, release `"mvid-mumble <version>"`, default timeouts.
    pub fn new(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        identity: Identity,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            username: username.into(),
            password: None,
            tokens: Vec::new(),
            identity,
            server_pin: None,
            accept_invalid_server_cert: false,
            client_type_bot: true,
            version: format!("mvid-mumble {}", env!("CARGO_PKG_VERSION")),
            timeouts: Timeouts::default(),
        }
    }

    /// The server verification mode implied by `server_pin` /
    /// `accept_invalid_server_cert`.
    pub fn server_verification(&self) -> ServerVerification {
        match (&self.server_pin, self.accept_invalid_server_cert) {
            (Some(pin), _) => ServerVerification::Pinned(pin.clone()),
            (None, true) => ServerVerification::AcceptAny,
            (None, false) => ServerVerification::WebPki,
        }
    }
}

/// Why a connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReason {
    /// [`ClientHandle::disconnect`] was called or every handle was dropped.
    Local,
    /// The server rejected the authentication.
    Rejected {
        /// Reason text from the server.
        reason: String,
        /// Reject type, if sent.
        kind: Option<proto::reject::RejectType>,
    },
    /// The server removed us (kick or ban).
    Kicked {
        /// Reason text, if any.
        reason: Option<String>,
        /// Session of the admin who did it, if any.
        actor: Option<u32>,
        /// True for a ban.
        ban: bool,
    },
    /// Nothing was received for [`Timeouts::idle`].
    Timeout,
    /// The server closed the connection.
    ServerClosed,
    /// I/O, TLS or framing error.
    Error(String),
}

impl std::fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DisconnectReason::Local => f.write_str("disconnected locally"),
            DisconnectReason::Rejected { reason, kind } => {
                write!(f, "rejected by server ({kind:?}): {reason}")
            }
            DisconnectReason::Kicked { reason, ban, .. } => {
                write!(
                    f,
                    "{} by server: {}",
                    if *ban { "banned" } else { "kicked" },
                    reason.as_deref().unwrap_or("")
                )
            }
            DisconnectReason::Timeout => f.write_str("connection timed out"),
            DisconnectReason::ServerClosed => f.write_str("server closed the connection"),
            DisconnectReason::Error(e) => write!(f, "connection error: {e}"),
        }
    }
}

/// Events emitted by a connection, in wire order.
///
/// State events (`UserUpdated`, `ChannelUpdated`, ...) are emitted for the
/// initial state too; [`ClientEvent::Synced`] marks the point where the initial
/// state is complete. The mirror ([`ClientHandle::state`]) is already updated
/// when an event is received.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// TLS is up and `Version`/`Authenticate` were sent. Always the first event.
    Connected,
    /// `ServerSync` received: we are authenticated and the initial state is
    /// complete.
    Synced {
        /// Our session id.
        session: u32,
        /// Server welcome text, if any.
        welcome_text: Option<String>,
    },
    /// A user appeared or changed.
    UserUpdated {
        /// The user after the update.
        user: User,
        /// Previous channel, if this update moved an existing user.
        previous_channel: Option<u32>,
        /// True if the session was not known before.
        is_new: bool,
    },
    /// A user left (or was kicked/banned).
    UserRemoved {
        /// Session that left.
        session: u32,
        /// Last known state of the user.
        user: Option<User>,
        /// Kick/ban reason, if any.
        reason: Option<String>,
        /// Admin session who kicked/banned, if any.
        actor: Option<u32>,
        /// True for a ban.
        ban: bool,
    },
    /// A channel appeared or changed.
    ChannelUpdated {
        /// The channel after the update.
        channel: Channel,
        /// True if the channel was not known before.
        is_new: bool,
        /// True if the description (text or hash) changed.
        description_changed: bool,
    },
    /// A channel was removed.
    ChannelRemoved {
        /// Channel id.
        id: u32,
        /// Last known state.
        channel: Option<Channel>,
    },
    /// Plugin data from another client (`sender` is stamped by the server).
    PluginData {
        /// Sender session.
        sender: u32,
        /// Receiver sessions as listed by the server (usually just us).
        receivers: Vec<u32>,
        /// Data id (e.g. `"mvid/tok-req"`).
        data_id: String,
        /// Payload.
        data: Vec<u8>,
    },
    /// A text message.
    TextMessage {
        /// Sender session; `None` for server messages.
        actor: Option<u32>,
        /// Message text (may be HTML).
        message: String,
        /// Channel targets.
        channels: Vec<u32>,
        /// User targets.
        sessions: Vec<u32>,
        /// Tree targets.
        trees: Vec<u32>,
    },
    /// The server denied an operation.
    PermissionDenied(proto::PermissionDenied),
    /// Authentication was rejected. `Disconnected` follows.
    Rejected {
        /// Reason text.
        reason: String,
        /// Reject type, if sent.
        kind: Option<proto::reject::RejectType>,
    },
    /// The connection ended. Always the last event.
    Disconnected {
        /// Why.
        reason: DisconnectReason,
    },
}

/// Targets of a text message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextTarget {
    /// Channels (non-recursive).
    pub channels: Vec<u32>,
    /// Users by session (private messages).
    pub sessions: Vec<u32>,
    /// Channel trees (recursive).
    pub trees: Vec<u32>,
}

impl TextTarget {
    /// A single channel.
    pub fn channel(id: u32) -> Self {
        Self {
            channels: vec![id],
            ..Default::default()
        }
    }

    /// A single user.
    pub fn user(session: u32) -> Self {
        Self {
            sessions: vec![session],
            ..Default::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.channels.is_empty() && self.sessions.is_empty() && self.trees.is_empty()
    }
}

/// Shared, read-mostly state mirror.
pub type SharedState = Arc<RwLock<State>>;

struct Shared {
    out_tx: mpsc::Sender<Message>,
    state: SharedState,
    cancel: CancellationToken,
    finished: CancellationToken,
    /// Cancels `cancel` when the last handle is dropped.
    _guard: DropGuard,
}

/// Cheap-to-clone handle to a running connection.
#[derive(Clone)]
pub struct ClientHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ClientHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientHandle")
            .field("session", &self.session())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// Entry point; see the [module docs](self).
#[derive(Debug)]
pub struct Client;

impl Client {
    /// Connects, sends `Version` + `Authenticate`, and spawns the connection
    /// task. Must be called within a tokio runtime.
    ///
    /// Returns once the TLS handshake finished and the handshake messages were
    /// written; authentication success is signalled by
    /// [`ClientEvent::Synced`], failure by [`ClientEvent::Rejected`].
    pub async fn connect(
        config: ClientConfig,
    ) -> Result<(ClientHandle, mpsc::Receiver<ClientEvent>)> {
        if config.username.is_empty() {
            return Err(Error::InvalidArgument("username must not be empty".into()));
        }
        let tls = client_config(&config.identity, config.server_verification())?;
        let name = server_name(&config.host)?;
        let host = config
            .host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let to = config.timeouts.connect;

        debug!(host = %host, port = config.port, "connecting");
        let tcp = tokio::time::timeout(to, TcpStream::connect((host.as_str(), config.port)))
            .await
            .map_err(|_| Error::Timeout("TCP connect"))??;
        if let Err(e) = tcp.set_nodelay(true) {
            debug!(error = %e, "set_nodelay failed");
        }
        let tls_stream = tokio::time::timeout(to, TlsConnector::from(tls).connect(name, tcp))
            .await
            .map_err(|_| Error::Timeout("TLS handshake"))??;
        info!(host = %host, port = config.port, user = %config.username, hash = %config.identity.hash(), "TLS connected");

        let mut framed = Framed::new(tls_stream, FrameCodec::new());
        framed
            .send(RawFrame::from(Message::Version(version_message(
                &config.version,
            ))))
            .await?;
        framed
            .send(RawFrame::from(Message::Authenticate(proto::Authenticate {
                username: Some(config.username.clone()),
                password: config.password.clone(),
                tokens: config.tokens.clone(),
                celt_versions: Vec::new(),
                opus: Some(true),
                client_type: Some(if config.client_type_bot { 1 } else { 0 }),
            })))
            .await?;

        let (sink, stream) = framed.split();
        let (out_tx, out_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let state: SharedState = Arc::new(RwLock::new(State::default()));
        let cancel = CancellationToken::new();
        let finished = CancellationToken::new();
        let writer_stop = CancellationToken::new();

        // Cannot fail: the receiver is alive and the channel is empty.
        let _ = event_tx.try_send(ClientEvent::Connected);

        let started = Instant::now();
        let writer = tokio::spawn(writer_task(
            sink,
            out_rx,
            writer_stop.clone(),
            config.timeouts.ping_interval,
            started,
        ));
        let conn = Connection {
            stream,
            _out_tx: out_tx.clone(),
            events: event_tx,
            state: state.clone(),
            cancel: cancel.clone(),
            timeouts: config.timeouts,
            started,
        };
        tokio::spawn(conn.run(writer, writer_stop, finished.clone()));

        let shared = Shared {
            out_tx,
            state,
            cancel: cancel.clone(),
            finished,
            _guard: cancel.drop_guard(),
        };
        Ok((
            ClientHandle {
                shared: Arc::new(shared),
            },
            event_rx,
        ))
    }
}

impl ClientHandle {
    /// Queues a raw message for sending. Fails with [`Error::Closed`] after the
    /// connection ended.
    pub async fn send(&self, msg: impl Into<Message>) -> Result<()> {
        if self.shared.cancel.is_cancelled() || self.shared.finished.is_cancelled() {
            return Err(Error::Closed);
        }
        self.shared
            .out_tx
            .send(msg.into())
            .await
            .map_err(|_| Error::Closed)
    }

    /// Sends plugin data to `receivers` (sessions). Enforces Mumble's limits:
    /// `data` ≤ 1000 bytes, `data_id` ≤ 100 bytes, at least one receiver.
    ///
    /// Note that Murmur rate-limits plugin messages per client and drops
    /// excess messages silently; pace with `mvid_proto::pacer`.
    pub async fn send_plugin_data(
        &self,
        receivers: Vec<u32>,
        data_id: impl Into<String>,
        data: impl Into<Vec<u8>>,
    ) -> Result<()> {
        let data_id = data_id.into();
        let data = data.into();
        validate_plugin_data(&receivers, &data_id, &data)?;
        self.send(proto::PluginDataTransmission {
            sender_session: None,
            receiver_sessions: receivers,
            data: Some(data),
            data_id: Some(data_id),
        })
        .await
    }

    /// Sets our self-mute / self-deaf flags. (The server forces mute when
    /// deafened.) A deafened bot receives no tunnelled voice.
    pub async fn set_self_mute_deaf(&self, mute: bool, deaf: bool) -> Result<()> {
        self.send(proto::UserState {
            session: self.session(),
            self_mute: Some(mute || deaf),
            self_deaf: Some(deaf),
            ..Default::default()
        })
        .await
    }

    /// Moves ourselves into channel `id`.
    pub async fn join_channel(&self, id: u32) -> Result<()> {
        self.send(proto::UserState {
            session: self.session(),
            channel_id: Some(id),
            ..Default::default()
        })
        .await
    }

    /// Sends a text message.
    pub async fn send_text(&self, target: TextTarget, message: impl Into<String>) -> Result<()> {
        if target.is_empty() {
            return Err(Error::InvalidArgument("text message has no target".into()));
        }
        self.send(proto::TextMessage {
            actor: None,
            session: target.sessions,
            channel_id: target.channels,
            tree_id: target.trees,
            message: message.into(),
        })
        .await
    }

    /// Requests the full description of the given channels (answered with
    /// `ChannelState` messages carrying `description`).
    pub async fn request_blob(&self, channel_descriptions: Vec<u32>) -> Result<()> {
        if channel_descriptions.is_empty() {
            return Ok(());
        }
        self.send(proto::RequestBlob {
            channel_description: channel_descriptions,
            ..Default::default()
        })
        .await
    }

    /// A snapshot (clone) of the current state mirror.
    pub fn state(&self) -> State {
        self.read_state().clone()
    }

    /// Runs `f` with read access to the state mirror without cloning it.
    /// Do not block inside `f`.
    pub fn with_state<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&self.read_state())
    }

    /// The shared state mirror itself.
    pub fn shared_state(&self) -> SharedState {
        self.shared.state.clone()
    }

    /// Our session id, once synced.
    pub fn session(&self) -> Option<u32> {
        self.read_state().session
    }

    /// True once the connection task has ended (or is ending).
    pub fn is_closed(&self) -> bool {
        self.shared.cancel.is_cancelled() || self.shared.finished.is_cancelled()
    }

    /// Waits until the connection task has ended.
    pub async fn closed(&self) {
        self.shared.finished.cancelled().await;
    }

    /// Closes the connection (TLS close_notify, bounded wait) and waits for the
    /// connection task to finish. Idempotent.
    pub async fn disconnect(&self) {
        self.shared.cancel.cancel();
        if tokio::time::timeout(Duration::from_secs(5), self.closed())
            .await
            .is_err()
        {
            warn!("connection task did not finish within 5 s after disconnect");
        }
    }

    fn read_state(&self) -> RwLockReadGuard<'_, State> {
        self.shared.state.read().unwrap_or_else(|e| e.into_inner())
    }
}

/// Validates plugin data against Mumble's limits.
pub fn validate_plugin_data(receivers: &[u32], data_id: &str, data: &[u8]) -> Result<()> {
    if receivers.is_empty() {
        return Err(Error::InvalidArgument(
            "plugin data needs at least one receiver".into(),
        ));
    }
    if data.len() > mvid_proto::MUMBLE_MAX_DATA_LENGTH {
        return Err(Error::InvalidArgument(format!(
            "plugin data is {} bytes (max {})",
            data.len(),
            mvid_proto::MUMBLE_MAX_DATA_LENGTH
        )));
    }
    if data_id.len() > mvid_proto::MUMBLE_MAX_DATA_ID_LENGTH {
        return Err(Error::InvalidArgument(format!(
            "plugin dataID is {} bytes (max {})",
            data_id.len(),
            mvid_proto::MUMBLE_MAX_DATA_ID_LENGTH
        )));
    }
    Ok(())
}

type Tls = TlsStream<TcpStream>;

/// Microseconds since `started`, the timestamp carried by our pings.
fn ping_timestamp(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Writes queued messages and sends the keepalive pings. Pings live here, not
/// in the reader, so that they keep flowing while the reader is blocked on a
/// full event channel.
async fn writer_task(
    mut sink: SplitSink<Framed<Tls, FrameCodec>, RawFrame>,
    mut rx: mpsc::Receiver<Message>,
    stop: CancellationToken,
    ping_interval: Duration,
    started: Instant,
) -> Result<()> {
    let mut ping = tokio::time::interval_at(Instant::now() + ping_interval, ping_interval);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            msg = rx.recv() => match msg {
                Some(m) => {
                    trace!(msg = %m.name(), "send");
                    sink.send(RawFrame::from(m)).await?;
                }
                None => break,
            },
            _ = ping.tick() => {
                let msg = Message::Ping(proto::Ping { timestamp: Some(ping_timestamp(started)), ..Default::default() });
                trace!("send Ping");
                sink.send(RawFrame::from(msg)).await?;
            }
            _ = stop.cancelled() => {
                // Flush what is already queued (e.g. a final message), then close.
                while let Ok(m) = rx.try_recv() {
                    sink.feed(RawFrame::from(m)).await?;
                }
                break;
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), sink.close()).await;
    Ok(())
}

struct Connection {
    stream: SplitStream<Framed<Tls, FrameCodec>>,
    /// Keeps the writer running until this task stops it (otherwise dropping
    /// the last handle would end the writer and race `cancel`).
    _out_tx: mpsc::Sender<Message>,
    events: mpsc::Sender<ClientEvent>,
    state: SharedState,
    cancel: CancellationToken,
    timeouts: Timeouts,
    started: Instant,
}

/// What to do after handling one message.
enum Flow {
    Continue,
    Stop(DisconnectReason),
}

impl Connection {
    async fn run(
        mut self,
        mut writer: JoinHandle<Result<()>>,
        writer_stop: CancellationToken,
        finished: CancellationToken,
    ) {
        let mut last_rx = Instant::now();
        let mut writer_done = false;

        let reason = loop {
            let idle_deadline = last_rx + self.timeouts.idle;
            tokio::select! {
                _ = self.cancel.cancelled() => break DisconnectReason::Local,
                frame = self.stream.next() => match frame {
                    Some(Ok(frame)) => {
                        last_rx = Instant::now();
                        match self.handle_frame(frame).await {
                            Flow::Continue if self.cancel.is_cancelled() => break DisconnectReason::Local,
                            Flow::Continue => {}
                            Flow::Stop(r) => break r,
                        }
                    }
                    Some(Err(e)) => break DisconnectReason::Error(e.to_string()),
                    None => break DisconnectReason::ServerClosed,
                },
                _ = tokio::time::sleep_until(idle_deadline) => {
                    warn!(idle = ?self.timeouts.idle, "nothing received from server; disconnecting");
                    break DisconnectReason::Timeout;
                }
                res = &mut writer => {
                    writer_done = true;
                    break match res {
                        Ok(Ok(())) => DisconnectReason::ServerClosed,
                        Ok(Err(e)) => DisconnectReason::Error(e.to_string()),
                        Err(e) => DisconnectReason::Error(format!("writer task failed: {e}")),
                    };
                }
            }
        };

        // Make handles fail fast from now on.
        self.cancel.cancel();
        writer_stop.cancel();
        if !writer_done
            && tokio::time::timeout(Duration::from_secs(3), &mut writer)
                .await
                .is_err()
        {
            writer.abort();
        }
        info!(%reason, "Mumble connection closed");
        // Release the socket now rather than when the final event is taken.
        let Connection { stream, events, .. } = self;
        drop(stream);
        match events.try_send(ClientEvent::Disconnected { reason }) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => finished.cancel(),
            Err(mpsc::error::TrySendError::Full(ev)) => {
                // The consumer is not draining: report the connection as
                // finished now (so `disconnect()`/`closed()` return), then
                // deliver `Disconnected` last once there is room.
                finished.cancel();
                let _ = events.send(ev).await;
            }
        }
    }

    /// Queues an event. Waits while the channel is full (backpressure on
    /// reading; pings continue in the writer task), but gives up when the
    /// connection is cancelled. A dropped receiver just means nobody listens;
    /// the connection is kept.
    async fn emit(&self, ev: ClientEvent) {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => trace!("connection cancelled; event discarded"),
            _ = self.events.send(ev) => {}
        }
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    async fn handle_frame(&mut self, frame: RawFrame) -> Flow {
        let ty = frame.ty;
        let msg = match frame.decode() {
            Ok(m) => m,
            Err(e) => {
                warn!(ty, error = %e, "ignoring malformed message");
                return Flow::Continue;
            }
        };
        trace!(msg = %msg.name(), "recv");
        match msg {
            Message::UdpTunnel(_) => {}
            Message::Version(v) => {
                let ver = v
                    .version_v2
                    .map(crate::msg::version::from_v2)
                    .or(v.version_v1.map(crate::msg::version::from_v1));
                debug!(version = ?ver, release = ?v.release, "server version");
                let mut st = self.write_state();
                st.server_version = ver;
                st.server_release = v.release;
            }
            Message::Ping(p) => {
                if let Some(ts) = p.timestamp
                    && let Some(rtt_us) = ping_timestamp(self.started).checked_sub(ts)
                {
                    self.write_state().last_rtt_ms = Some(rtt_us as f64 / 1000.0);
                }
            }
            Message::Reject(r) => {
                let kind = r
                    .r#type
                    .and_then(|t| proto::reject::RejectType::try_from(t).ok());
                let reason = r.reason.unwrap_or_default();
                warn!(?kind, %reason, "server rejected us");
                self.emit(ClientEvent::Rejected {
                    reason: reason.clone(),
                    kind,
                })
                .await;
                return Flow::Stop(DisconnectReason::Rejected { reason, kind });
            }
            Message::ServerSync(ss) => {
                let (session, welcome_text) = {
                    let mut st = self.write_state();
                    st.apply_server_sync(&ss);
                    (st.session, st.welcome_text.clone())
                };
                let Some(session) = session else {
                    return Flow::Stop(DisconnectReason::Error(
                        "ServerSync without session".into(),
                    ));
                };
                info!(session, "synchronized with server");
                self.emit(ClientEvent::Synced {
                    session,
                    welcome_text,
                })
                .await;
            }
            Message::ServerConfig(sc) => self.write_state().apply_server_config(&sc),
            Message::ChannelState(cs) => {
                let change = self.write_state().apply_channel_state(&cs);
                if let Some(c) = change {
                    self.emit(ClientEvent::ChannelUpdated {
                        channel: c.channel,
                        is_new: c.is_new,
                        description_changed: c.description_changed,
                    })
                    .await;
                }
            }
            Message::ChannelRemove(cr) => {
                let channel = self.write_state().apply_channel_remove(cr.channel_id);
                self.emit(ClientEvent::ChannelRemoved {
                    id: cr.channel_id,
                    channel,
                })
                .await;
            }
            Message::UserState(us) => {
                let change = self.write_state().apply_user_state(&us);
                if let Some(c) = change {
                    self.emit(ClientEvent::UserUpdated {
                        user: c.user,
                        previous_channel: c.previous_channel,
                        is_new: c.is_new,
                    })
                    .await;
                }
            }
            Message::UserRemove(ur) => {
                let (user, is_self) = {
                    let mut st = self.write_state();
                    (
                        st.apply_user_remove(ur.session),
                        st.session == Some(ur.session),
                    )
                };
                let ban = ur.ban.unwrap_or(false);
                self.emit(ClientEvent::UserRemoved {
                    session: ur.session,
                    user,
                    reason: ur.reason.clone(),
                    actor: ur.actor,
                    ban,
                })
                .await;
                if is_self {
                    return Flow::Stop(DisconnectReason::Kicked {
                        reason: ur.reason,
                        actor: ur.actor,
                        ban,
                    });
                }
            }
            Message::TextMessage(tm) => {
                self.emit(ClientEvent::TextMessage {
                    actor: tm.actor,
                    message: tm.message,
                    channels: tm.channel_id,
                    sessions: tm.session,
                    trees: tm.tree_id,
                })
                .await;
            }
            Message::PermissionDenied(pd) => {
                debug!(reason = ?pd.reason, kind = ?pd.r#type, "permission denied");
                self.emit(ClientEvent::PermissionDenied(pd)).await;
            }
            Message::PluginDataTransmission(pd) => {
                let Some(sender) = pd.sender_session else {
                    warn!("dropping plugin data without sender session");
                    return Flow::Continue;
                };
                self.emit(ClientEvent::PluginData {
                    sender,
                    receivers: pd.receiver_sessions,
                    data_id: pd.data_id.unwrap_or_default(),
                    data: pd.data.unwrap_or_default(),
                })
                .await;
            }
            other => trace!(msg = %other.name(), "ignored"),
        }
        Flow::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_data_limits() {
        assert!(validate_plugin_data(&[1], "mvid/x", &[0; 1000]).is_ok());
        assert!(validate_plugin_data(&[1], "mvid/x", &[0; 1001]).is_err());
        assert!(validate_plugin_data(&[1], &"a".repeat(100), &[]).is_ok());
        assert!(validate_plugin_data(&[1], &"a".repeat(101), &[]).is_err());
        assert!(validate_plugin_data(&[], "mvid/x", &[]).is_err());
    }

    #[test]
    fn verification_precedence() {
        let id = Identity::generate("t", &[]).unwrap();
        let mut c = ClientConfig::new("h", DEFAULT_PORT, "u", id);
        assert_eq!(c.server_verification(), ServerVerification::WebPki);
        c.accept_invalid_server_cert = true;
        assert_eq!(c.server_verification(), ServerVerification::AcceptAny);
        c.server_pin = Some("ab".into());
        assert_eq!(
            c.server_verification(),
            ServerVerification::Pinned("ab".into())
        );
        c.password = Some("secret".into());
        assert!(!format!("{c:?}").contains("secret"));
    }
}
