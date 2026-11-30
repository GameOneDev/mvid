//! Shared server state: channels, connected users and their outboxes, and the
//! message handlers that operate on them.
//!
//! All state lives behind one `std::sync::Mutex`. Handlers never await while
//! holding it: outbound messages are queued with `try_send` on each user's
//! bounded outbox (drained by that connection's writer task). Because every
//! broadcast happens under the lock, all clients observe state changes in the
//! same order.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use mvid_mumble::description::{description_blob_reply, set_channel_description, set_user_comment};
use mvid_mumble::{Message, proto};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, trace, warn};

use crate::audio::{self, VoiceError, VoiceFormat};
use crate::config::{ChannelSpec, DevServerConfig, SessionAllocation};
use crate::error::{DevServerError, Result};
use crate::perm;
use crate::ratelimit::LeakyBucket;

/// Capacity of each user's outbound queue. A client whose control queue
/// overflows is disconnected; voice packets are dropped instead.
pub(crate) const OUTBOX_CAPACITY: usize = 8192;

/// Murmur's legacy CELT alpha version (0.7.0) as advertised in `CodecVersion`.
pub(crate) const CELT_ALPHA_VERSION: i32 = -2_147_483_637;

pub(crate) type Outbox = mpsc::Sender<Message>;

/// Everything shared between connections and the [`crate::DevServer`] handle.
pub(crate) struct Shared {
    state: Mutex<ServerState>,
    pub cfg: DevServerConfig,
    pub default_channel: u32,
}

impl Shared {
    pub fn new(cfg: DevServerConfig) -> Result<Self> {
        let channels = cfg.build_channels()?;
        let default_channel = cfg.resolve_default_channel(&channels)?;
        Ok(Self {
            state: Mutex::new(ServerState::new(&channels, &cfg)?),
            cfg,
            default_channel,
        })
    }

    /// Locks the state. A poisoned lock is recovered (handlers keep the state
    /// consistent at every point where they could panic).
    pub fn lock(&self) -> MutexGuard<'_, ServerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A channel.
#[derive(Debug, Clone)]
pub(crate) struct ChannelEntry {
    pub id: u32,
    pub parent: Option<u32>,
    pub name: String,
    pub description: String,
    pub position: i32,
}

impl ChannelEntry {
    fn state_message(&self) -> proto::ChannelState {
        let mut cs = proto::ChannelState {
            channel_id: Some(self.id),
            parent: self.parent,
            name: Some(self.name.clone()),
            position: Some(self.position),
            ..Default::default()
        };
        set_channel_description(&mut cs, &self.description);
        cs
    }
}

/// A connected, authenticated user.
pub(crate) struct UserEntry {
    pub session: u32,
    pub name: String,
    pub hash: Option<String>,
    pub channel_id: u32,
    pub mute: bool,
    pub deaf: bool,
    pub suppress: bool,
    pub self_mute: bool,
    pub self_deaf: bool,
    pub recording: bool,
    pub comment: String,
    pub version: Option<proto::Version>,
    pub voice_format: VoiceFormat,
    pub client_type: i32,
    pub peer: SocketAddr,
    pub connected_at: Instant,
    pub last_active: Instant,
    outbox: Outbox,
    kick: CancellationToken,
    plugin_bucket: LeakyBucket,
}

impl UserEntry {
    /// Queues a control message. If the queue is full the client cannot keep
    /// up; it is disconnected (like Murmur does with a stuck client).
    fn deliver(&self, msg: Message) {
        match self.outbox.try_send(msg) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(m)) => {
                warn!(session = self.session, name = %self.name, msg = %m.name(), "outbox full, disconnecting client");
                self.kick.cancel();
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// Queues a voice packet, dropping it if the queue is full.
    fn deliver_voice(&self, packet: Bytes) {
        if let Err(mpsc::error::TrySendError::Full(_)) =
            self.outbox.try_send(Message::UdpTunnel(packet))
        {
            trace!(session = self.session, "outbox full, dropping voice packet");
        }
    }

    fn state_message(&self) -> proto::UserState {
        let flag = |b: bool| b.then_some(true);
        let mut us = proto::UserState {
            session: Some(self.session),
            name: Some(self.name.clone()),
            channel_id: Some(self.channel_id),
            hash: self.hash.clone(),
            mute: flag(self.mute),
            deaf: flag(self.deaf),
            suppress: flag(self.suppress),
            self_mute: flag(self.self_mute),
            self_deaf: flag(self.self_deaf),
            recording: flag(self.recording),
            ..Default::default()
        };
        if !self.comment.is_empty() {
            set_user_comment(&mut us, &self.comment);
        }
        us
    }

    fn snapshot(&self) -> UserSnapshot {
        UserSnapshot {
            session: self.session,
            name: self.name.clone(),
            hash: self.hash.clone(),
            channel_id: self.channel_id,
            self_mute: self.self_mute,
            self_deaf: self.self_deaf,
            comment: self.comment.clone(),
            voice_format: self.voice_format,
            release: self.version.as_ref().and_then(|v| v.release.clone()),
            is_bot: self.client_type == 1,
            peer: self.peer,
        }
    }
}

/// Public read-only view of a connected user.
#[derive(Debug, Clone, PartialEq)]
pub struct UserSnapshot {
    /// Session id.
    pub session: u32,
    /// User name.
    pub name: String,
    /// Certificate hash (lowercase hex SHA-1 of the DER), if a certificate was
    /// presented.
    pub hash: Option<String>,
    /// Current channel.
    pub channel_id: u32,
    /// Self-muted.
    pub self_mute: bool,
    /// Self-deafened.
    pub self_deaf: bool,
    /// User comment (empty if none).
    pub comment: String,
    /// Voice packet format this client speaks.
    pub voice_format: VoiceFormat,
    /// Client release string from its `Version` message.
    pub release: Option<String>,
    /// The client announced itself as a bot (`Authenticate.client_type = 1`).
    pub is_bot: bool,
    /// Remote address.
    pub peer: SocketAddr,
}

/// Public read-only view of a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSnapshot {
    /// Channel id (0 = root).
    pub id: u32,
    /// Parent channel id (`None` for root).
    pub parent: Option<u32>,
    /// Name.
    pub name: String,
    /// Full description text.
    pub description: String,
}

/// Input to [`ServerState::authenticate`].
pub(crate) struct AuthRequest {
    pub auth: proto::Authenticate,
    pub hash: Option<String>,
    pub version: Option<proto::Version>,
    pub outbox: Outbox,
    pub peer: SocketAddr,
}

/// Result of [`ServerState::authenticate`].
pub(crate) enum AuthOutcome {
    Accepted {
        session: u32,
        name: String,
        kick: CancellationToken,
    },
    Rejected(proto::Reject),
}

/// Murmur fills its session id queue with 1..5000 (exclusive).
const MURMUR_SESSION_POOL_END: u32 = 5000;

/// Free session ids. An id is taken at authentication and given back only
/// when its connection task has ended ([`ServerState::remove_user`]), never
/// at kick time: until then the old connection may still be handling a
/// message under that id.
struct SessionPool {
    mode: SessionAllocation,
    free: VecDeque<u32>,
}

impl SessionPool {
    fn new(mode: SessionAllocation, max_users: u32) -> Self {
        let end = MURMUR_SESSION_POOL_END.max(max_users.saturating_add(1));
        Self {
            mode,
            free: (1..end).collect(),
        }
    }

    fn take(&mut self) -> Option<u32> {
        match self.mode {
            SessionAllocation::Murmur => self.free.pop_front(),
            SessionAllocation::LowestFree => {
                let (idx, _) = self.free.iter().enumerate().min_by_key(|(_, s)| **s)?;
                self.free.remove(idx)
            }
        }
    }

    fn release(&mut self, session: u32) {
        if self.free.contains(&session) {
            warn!(session, "session id released twice");
            return;
        }
        self.free.push_back(session);
    }
}

/// Channels, users and the free session ids.
pub(crate) struct ServerState {
    sessions: SessionPool,
    username: regex::Regex,
    channels: BTreeMap<u32, ChannelEntry>,
    users: BTreeMap<u32, UserEntry>,
}

/// Version tuple of a `Version` message (v2 preferred).
pub(crate) fn version_tuple(v: &proto::Version) -> Option<(u16, u16, u16)> {
    use mvid_mumble::msg::version::{from_v1, from_v2};
    v.version_v2.map(from_v2).or(v.version_v1.map(from_v1))
}

fn reject(kind: proto::reject::RejectType, reason: &str) -> AuthOutcome {
    AuthOutcome::Rejected(proto::Reject {
        r#type: Some(kind as i32),
        reason: Some(reason.to_owned()),
    })
}

/// Murmur's user name check: the whole name matches the `username` regex
/// (default [`crate::config::MURMUR_USERNAME_REGEX`], which rejects spaces and
/// most punctuation), non-empty and at most 128 characters.
fn valid_username(re: &regex::Regex, name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 128 && re.is_match(name)
}

/// 16 random bytes (an AES-128 key or OCB nonce), or `None` if the OS RNG
/// fails.
fn random_block() -> Option<Vec<u8>> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).ok()?;
    Some(b.to_vec())
}

/// A `CryptSetup` with a fresh key and nonces, as Murmur sends after
/// authentication. There is no UDP socket, but the desktop client drops all
/// outgoing audio (the TCP tunnel included) until its crypt state is valid;
/// with a valid key its UDP probes go unanswered and it tunnels voice through
/// TCP.
fn crypt_setup() -> Option<proto::CryptSetup> {
    Some(proto::CryptSetup {
        key: Some(random_block()?),
        client_nonce: Some(random_block()?),
        server_nonce: Some(random_block()?),
    })
}

impl ServerState {
    fn new(channels: &[ChannelSpec], cfg: &DevServerConfig) -> Result<Self> {
        let channels = channels
            .iter()
            .map(|c| {
                (
                    c.id,
                    ChannelEntry {
                        id: c.id,
                        parent: c.parent,
                        name: c.name.clone(),
                        description: c.description.clone(),
                        position: 0,
                    },
                )
            })
            .collect();
        Ok(Self {
            sessions: SessionPool::new(cfg.session_allocation, cfg.max_users),
            username: cfg.username_matcher()?,
            channels,
            users: BTreeMap::new(),
        })
    }

    // ----- queries --------------------------------------------------------

    pub fn users(&self) -> Vec<UserSnapshot> {
        self.users.values().map(UserEntry::snapshot).collect()
    }

    pub fn channels(&self) -> Vec<ChannelSnapshot> {
        self.channels
            .values()
            .map(|c| ChannelSnapshot {
                id: c.id,
                parent: c.parent,
                name: c.name.clone(),
                description: c.description.clone(),
            })
            .collect()
    }

    /// `root` and all its descendants.
    fn subtree(&self, root: u32) -> BTreeSet<u32> {
        let mut out = BTreeSet::new();
        if !self.channels.contains_key(&root) {
            return out;
        }
        out.insert(root);
        // Channels are few; iterate to a fixed point.
        loop {
            let before = out.len();
            for c in self.channels.values() {
                if c.parent.is_some_and(|p| out.contains(&p)) {
                    out.insert(c.id);
                }
            }
            if out.len() == before {
                return out;
            }
        }
    }

    // ----- delivery helpers ----------------------------------------------

    fn send_to(&self, session: u32, msg: impl Into<Message>) {
        if let Some(u) = self.users.get(&session) {
            u.deliver(msg.into());
        }
    }

    fn broadcast(&self, msg: impl Into<Message>, except: Option<u32>) {
        let msg = msg.into();
        for u in self.users.values().filter(|u| Some(u.session) != except) {
            u.deliver(msg.clone());
        }
    }

    fn deny_text(&self, session: u32, reason: &str) {
        self.send_to(
            session,
            proto::PermissionDenied {
                r#type: Some(proto::permission_denied::DenyType::Text as i32),
                reason: Some(reason.to_owned()),
                ..Default::default()
            },
        );
    }

    // ----- lifecycle -----------------------------------------------------

    /// Authenticates a client. On success the initial state (codec, channel
    /// tree, users, `ServerSync`, `ServerConfig`) is queued on its outbox and
    /// its `UserState` is broadcast to everyone.
    pub fn authenticate(
        &mut self,
        cfg: &DevServerConfig,
        default_channel: u32,
        req: AuthRequest,
    ) -> AuthOutcome {
        use proto::reject::RejectType;

        let name = req.auth.username.clone().unwrap_or_default();
        if !valid_username(&self.username, &name) {
            return reject(RejectType::InvalidUsername, "Invalid username");
        }
        if let Some(pw) = &cfg.password
            && req.auth.password.as_deref() != Some(pw.as_str())
        {
            return reject(RejectType::WrongServerPw, "Invalid server password");
        }

        // Same name (case-insensitive) already online?
        let lower = name.to_lowercase();
        if let Some(existing) = self.users.values().find(|u| u.name.to_lowercase() == lower) {
            let same_cert = matches!((&existing.hash, &req.hash), (Some(a), Some(b)) if a == b);
            if !same_cert {
                return reject(RejectType::UsernameInUse, "Username already in use");
            }
            // Same certificate: a reconnect of a dead ("ghost") connection.
            // Murmur kicks the old session and lets the new one in.
            let old = existing.session;
            info!(session = old, name = %name, "same user reconnected, removing ghost session");
            self.kick(old, Some("You connected to the server from another device"));
        }

        if self.users.len() >= cfg.max_users as usize {
            return reject(RejectType::ServerFull, "Server is full");
        }
        let Some(session) = self.sessions.take() else {
            return reject(RejectType::ServerFull, "Session ids exhausted");
        };

        let version_tuple = req.version.as_ref().and_then(version_tuple);
        let now = Instant::now();
        let kick = CancellationToken::new();
        let user = UserEntry {
            session,
            name: name.clone(),
            hash: req.hash,
            channel_id: default_channel,
            mute: false,
            deaf: false,
            suppress: false,
            self_mute: false,
            self_deaf: false,
            recording: false,
            comment: String::new(),
            version: req.version,
            voice_format: VoiceFormat::for_client_version(version_tuple),
            client_type: req.auth.client_type.unwrap_or(0),
            peer: req.peer,
            connected_at: now,
            last_active: now,
            outbox: req.outbox,
            kick: kick.clone(),
            plugin_bucket: LeakyBucket::new(cfg.plugin_message_limit, cfg.plugin_message_burst),
        };

        // Initial state, in Murmur's order.
        match crypt_setup() {
            Some(cs) => user.deliver(cs.into()),
            None => warn!(
                session,
                "OS random number generator failed; no CryptSetup sent (the client will not send voice)"
            ),
        }
        user.deliver(
            proto::CodecVersion {
                alpha: CELT_ALPHA_VERSION,
                beta: 0,
                prefer_alpha: true,
                opus: Some(true),
            }
            .into(),
        );
        // BTreeMap order = id order; parents always have smaller ids.
        for c in self.channels.values() {
            user.deliver(c.state_message().into());
        }
        let own_state = user.state_message();
        let others: Vec<proto::UserState> =
            self.users.values().map(UserEntry::state_message).collect();
        self.users.insert(session, user);
        self.broadcast(own_state, None);
        for us in others {
            self.send_to(session, us);
        }
        self.send_to(
            session,
            proto::ServerSync {
                session: Some(session),
                max_bandwidth: Some(cfg.max_bandwidth),
                welcome_text: Some(cfg.welcome_text.clone()),
                permissions: Some(perm::DEFAULT),
            },
        );
        self.send_to(
            session,
            proto::ServerConfig {
                max_bandwidth: None,
                welcome_text: None,
                allow_html: Some(true),
                message_length: Some(cfg.message_length),
                image_message_length: Some(cfg.image_message_length),
                max_users: Some(cfg.max_users),
                recording_allowed: Some(true),
            },
        );
        AuthOutcome::Accepted {
            session,
            name,
            kick,
        }
    }

    /// Removes a user whose connection ended, tells everyone else and frees
    /// its session id. Must be called exactly once per accepted session, by
    /// its connection task when it ends (also after a kick). Returns `false`
    /// if the user was already gone (kicked).
    pub fn remove_user(&mut self, session: u32) -> bool {
        self.sessions.release(session);
        if self.users.remove(&session).is_none() {
            return false;
        }
        self.broadcast(
            proto::UserRemove {
                session,
                actor: None,
                reason: None,
                ban: None,
            },
            None,
        );
        true
    }

    /// Kicks a user: sends it `UserRemove` (so the client reports a kick),
    /// removes it, tells everyone else and closes its connection. The session
    /// id stays taken until the connection task calls
    /// [`ServerState::remove_user`].
    pub fn kick(&mut self, session: u32, reason: Option<&str>) -> bool {
        let Some(user) = self.users.remove(&session) else {
            return false;
        };
        let msg = proto::UserRemove {
            session,
            actor: None,
            reason: reason.map(str::to_owned),
            ban: None,
        };
        user.deliver(msg.clone().into());
        user.kick.cancel();
        self.broadcast(msg, None);
        true
    }

    /// Replaces a channel description and broadcasts it (inline or as a hash,
    /// per the 128 UTF-16 unit rule).
    pub fn set_channel_description(&mut self, id: u32, text: &str) -> Result<()> {
        let ch = self
            .channels
            .get_mut(&id)
            .ok_or(DevServerError::NoSuchChannel(id))?;
        ch.description = text.to_owned();
        let mut cs = proto::ChannelState {
            channel_id: Some(id),
            ..Default::default()
        };
        set_channel_description(&mut cs, text);
        self.broadcast(cs, None);
        Ok(())
    }

    // ----- message dispatch ------------------------------------------------

    /// Handles one message from an authenticated client.
    pub fn handle_message(&mut self, cfg: &DevServerConfig, session: u32, msg: Message) {
        match msg {
            Message::Ping(p) => self.send_to(session, pong(&p)),
            Message::UdpTunnel(packet) => self.on_voice(session, &packet),
            Message::PluginDataTransmission(p) => self.on_plugin_data(session, p),
            Message::UserState(us) => self.on_user_state(cfg, session, us),
            Message::TextMessage(tm) => self.on_text_message(cfg, session, tm),
            Message::RequestBlob(rb) => self.on_request_blob(session, &rb),
            Message::PermissionQuery(pq) => self.on_permission_query(session, &pq),
            Message::UserStats(st) => self.on_user_stats(session, &st),
            Message::Version(v) => {
                if let Some(u) = self.users.get_mut(&session) {
                    u.voice_format = VoiceFormat::for_client_version(version_tuple(&v));
                    u.version = Some(v);
                }
            }
            Message::UserRemove(_) => self.deny_text(
                session,
                "mvid-devserver does not support kicking or banning",
            ),
            Message::ChannelState(_) | Message::ChannelRemove(_) => {
                self.deny_text(
                    session,
                    "mvid-devserver does not support creating or editing channels",
                );
            }
            Message::VoiceTarget(_) => {
                debug!(session, "VoiceTarget ignored (whisper/shout not supported)")
            }
            other => debug!(session, msg = %other.name(), "message ignored"),
        }
    }

    fn on_voice(&mut self, session: u32, packet: &Bytes) {
        let Some(sender) = self.users.get_mut(&session) else {
            return;
        };
        if sender.mute || sender.self_mute || sender.suppress {
            trace!(session, "dropping voice from muted user");
            return;
        }
        let voice = match audio::parse(packet, sender.voice_format) {
            Ok(v) => v,
            Err(VoiceError::Ping) => return,
            Err(e) => {
                trace!(session, error = %e, "dropping tunnelled packet");
                return;
            }
        };
        sender.last_active = Instant::now();
        let channel = sender.channel_id;
        let recipients: Vec<&UserEntry> = match voice.target() {
            audio::TARGET_NORMAL => self
                .users
                .values()
                .filter(|u| {
                    u.session != session && u.channel_id == channel && !u.deaf && !u.self_deaf
                })
                .collect(),
            audio::TARGET_LOOPBACK => self.users.get(&session).into_iter().collect(),
            target => {
                trace!(session, target, "voice target not supported, dropping");
                return;
            }
        };
        let mut cache: [Option<Option<Bytes>>; 2] = [None, None];
        for r in recipients {
            let idx = usize::from(r.voice_format == VoiceFormat::Legacy);
            if let Some(bytes) =
                cache[idx].get_or_insert_with(|| audio::encode_for(&voice, session, r.voice_format))
            {
                r.deliver_voice(bytes.clone());
            }
        }
    }

    /// Exactly Murmur's `Server::msgPluginDataTransmission`.
    fn on_plugin_data(&mut self, session: u32, msg: proto::PluginDataTransmission) {
        let Some(sender) = self.users.get_mut(&session) else {
            return;
        };
        if sender.plugin_bucket.ratelimit(1) {
            debug!(session, name = %sender.name, "dropping plugin message (rate limited)");
            return;
        }
        let (Some(data), Some(data_id)) = (msg.data, msg.data_id) else {
            debug!(session, "dropping plugin message without data or dataID");
            return;
        };
        if data.len() > mvid_proto::MUMBLE_MAX_DATA_LENGTH {
            debug!(
                session,
                len = data.len(),
                "dropping plugin message: data too long"
            );
            return;
        }
        if data_id.len() > mvid_proto::MUMBLE_MAX_DATA_ID_LENGTH {
            debug!(
                session,
                len = data_id.len(),
                "dropping plugin message: dataID too long"
            );
            return;
        }
        let fwd: Message = proto::PluginDataTransmission {
            sender_session: Some(session),
            receiver_sessions: Vec::new(),
            data: Some(data),
            data_id: Some(data_id),
        }
        .into();
        let mut seen = BTreeSet::new();
        for r in msg.receiver_sessions {
            if seen.insert(r) {
                if let Some(u) = self.users.get(&r) {
                    u.deliver(fwd.clone());
                } else {
                    trace!(
                        session,
                        receiver = r,
                        "plugin message receiver does not exist"
                    );
                }
            }
        }
    }

    fn on_user_state(&mut self, cfg: &DevServerConfig, session: u32, us: proto::UserState) {
        let target = us.session.unwrap_or(session);
        if target != session {
            self.deny_text(
                session,
                "mvid-devserver only lets you change your own state",
            );
            return;
        }
        if let Some(ch) = us.channel_id
            && !self.channels.contains_key(&ch)
        {
            self.deny_text(session, "That channel does not exist");
            return;
        }
        let Some(current_name) = self.users.get(&session).map(|u| u.name.clone()) else {
            return;
        };
        if us.name.as_ref().is_some_and(|n| *n != current_name) {
            // Renames are a registration feature; just tell the client.
            self.deny_text(session, "mvid-devserver does not support renaming");
            return;
        }
        if us
            .comment
            .as_ref()
            .is_some_and(|c| c.len() > cfg.image_message_length as usize)
        {
            self.deny_text(session, "Comment too long");
            return;
        }
        let Some(user) = self.users.get_mut(&session) else {
            return;
        };

        let mut out = proto::UserState {
            session: Some(session),
            actor: Some(session),
            ..Default::default()
        };
        let mut changed = false;

        if let Some(ch) = us.channel_id
            && ch != user.channel_id
        {
            debug!(session, from = user.channel_id, to = ch, "user moved");
            user.channel_id = ch;
            out.channel_id = Some(ch);
            changed = true;
        }
        // Murmur: deafening implies muting; unmuting implies undeafening.
        let mut self_mute = us.self_mute;
        if let Some(d) = us.self_deaf {
            user.self_deaf = d;
            out.self_deaf = Some(d);
            if d {
                self_mute = Some(true);
            }
            changed = true;
        }
        if let Some(m) = self_mute {
            user.self_mute = m;
            out.self_mute = Some(m);
            if !m {
                user.self_deaf = false;
                out.self_deaf = Some(false);
            }
            changed = true;
        }
        if let Some(r) = us.recording
            && r != user.recording
        {
            user.recording = r;
            out.recording = Some(r);
            changed = true;
        }
        if let Some(comment) = us.comment {
            set_user_comment(&mut out, &comment);
            user.comment = comment;
            changed = true;
        }
        // texture, plugin_context, plugin_identity, listening channels and
        // temporary access tokens are accepted and ignored.
        if changed {
            self.broadcast(out, None);
        }
    }

    fn on_text_message(&mut self, cfg: &DevServerConfig, session: u32, tm: proto::TextMessage) {
        let limit = if tm.message.contains("<img") {
            cfg.image_message_length
        } else {
            cfg.message_length
        };
        if tm.message.len() > limit as usize {
            self.send_to(
                session,
                proto::PermissionDenied {
                    r#type: Some(proto::permission_denied::DenyType::TextTooLong as i32),
                    ..Default::default()
                },
            );
            return;
        }
        if let Some(u) = self.users.get_mut(&session) {
            u.last_active = Instant::now();
        }
        let mut recipients: BTreeSet<u32> = tm
            .session
            .iter()
            .copied()
            .filter(|s| self.users.contains_key(s))
            .collect();
        let mut channels: BTreeSet<u32> = tm.channel_id.iter().copied().collect();
        for &t in &tm.tree_id {
            channels.extend(self.subtree(t));
        }
        recipients.extend(
            self.users
                .values()
                .filter(|u| channels.contains(&u.channel_id))
                .map(|u| u.session),
        );
        recipients.remove(&session);
        let fwd: Message = proto::TextMessage {
            actor: Some(session),
            session: tm.session,
            channel_id: tm.channel_id,
            tree_id: tm.tree_id,
            message: tm.message,
        }
        .into();
        for r in recipients {
            self.send_to(r, fwd.clone());
        }
    }

    fn on_request_blob(&self, session: u32, rb: &proto::RequestBlob) {
        for id in &rb.channel_description {
            if let Some(c) = self.channels.get(id) {
                self.send_to(session, description_blob_reply(*id, &c.description));
            }
        }
        for s in &rb.session_comment {
            if let Some(u) = self.users.get(s) {
                self.send_to(
                    session,
                    proto::UserState {
                        session: Some(*s),
                        comment: Some(u.comment.clone()),
                        ..Default::default()
                    },
                );
            }
        }
        // session_texture: avatars are not supported.
    }

    fn on_permission_query(&self, session: u32, pq: &proto::PermissionQuery) {
        let channel = pq.channel_id.unwrap_or(0);
        if self.channels.contains_key(&channel) {
            self.send_to(
                session,
                proto::PermissionQuery {
                    channel_id: Some(channel),
                    permissions: Some(perm::DEFAULT as u32),
                    flush: None,
                },
            );
        }
    }

    fn on_user_stats(&self, session: u32, req: &proto::UserStats) {
        let target = req.session.unwrap_or(session);
        let Some(u) = self.users.get(&target) else {
            return;
        };
        let stats_only = req.stats_only.unwrap_or(false);
        let now = Instant::now();
        let reply = proto::UserStats {
            session: Some(target),
            stats_only: Some(stats_only),
            onlinesecs: Some(
                u32::try_from(now.duration_since(u.connected_at).as_secs()).unwrap_or(u32::MAX),
            ),
            idlesecs: Some(
                u32::try_from(now.duration_since(u.last_active).as_secs()).unwrap_or(u32::MAX),
            ),
            version: if stats_only { None } else { u.version.clone() },
            opus: Some(true),
            strong_certificate: Some(false),
            ..Default::default()
        };
        self.send_to(session, reply);
    }
}

/// Murmur's reply to a TCP `Ping`: same timestamp, zeroed UDP crypt stats.
pub(crate) fn pong(p: &proto::Ping) -> proto::Ping {
    proto::Ping {
        timestamp: p.timestamp,
        good: Some(0),
        late: Some(0),
        lost: Some(0),
        resync: Some(0),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> (DevServerConfig, ServerState) {
        let cfg = DevServerConfig {
            channels: vec!["A".into(), "A/B".into(), "A/B/C".into(), "D".into()],
            ..DevServerConfig::for_tests()
        };
        let st = ServerState::new(&cfg.build_channels().unwrap(), &cfg).unwrap();
        (cfg, st)
    }

    fn add_user(
        st: &mut ServerState,
        cfg: &DevServerConfig,
        name: &str,
        hash: Option<&str>,
    ) -> (AuthOutcome, mpsc::Receiver<Message>) {
        let (tx, rx) = mpsc::channel(OUTBOX_CAPACITY);
        let out = st.authenticate(
            cfg,
            0,
            AuthRequest {
                auth: proto::Authenticate {
                    username: Some(name.into()),
                    ..Default::default()
                },
                hash: hash.map(str::to_owned),
                version: Some(mvid_mumble::msg::version_message("test")),
                outbox: tx,
                peer: "127.0.0.1:1".parse().unwrap(),
            },
        );
        (out, rx)
    }

    fn drain(rx: &mut mpsc::Receiver<Message>) -> Vec<Message> {
        let mut v = Vec::new();
        while let Ok(m) = rx.try_recv() {
            v.push(m);
        }
        v
    }

    #[test]
    fn subtree() {
        let (_, st) = state();
        assert_eq!(st.subtree(1), BTreeSet::from([1, 2, 3]));
        assert_eq!(st.subtree(0).len(), 5);
        assert_eq!(st.subtree(4), BTreeSet::from([4]));
        assert!(st.subtree(99).is_empty());
    }

    #[test]
    fn initial_state_order() {
        let (cfg, mut st) = state();
        let (_, mut rx_a) = add_user(&mut st, &cfg, "alice", Some("aa"));
        let (out, mut rx_b) = add_user(&mut st, &cfg, "bob", None);
        let AuthOutcome::Accepted { session, .. } = out else {
            panic!("rejected")
        };
        assert_eq!(session, 2);
        let msgs = drain(&mut rx_b);
        let names: Vec<_> = msgs.iter().map(|m| m.name().into_owned()).collect();
        assert_eq!(
            names,
            [
                "CryptSetup",
                "CodecVersion",
                "ChannelState",
                "ChannelState",
                "ChannelState",
                "ChannelState",
                "ChannelState",
                "UserState",
                "UserState",
                "ServerSync",
                "ServerConfig"
            ]
        );
        let Message::CryptSetup(cs) = &msgs[0] else {
            panic!()
        };
        for part in [&cs.key, &cs.client_nonce, &cs.server_nonce] {
            assert_eq!(part.as_ref().map(Vec::len), Some(16));
        }
        assert_ne!(cs.key, cs.client_nonce);
        let Message::ChannelState(root) = &msgs[2] else {
            panic!()
        };
        assert_eq!((root.channel_id, root.parent), (Some(0), None));
        let Message::UserState(own) = &msgs[7] else {
            panic!()
        };
        assert_eq!(own.session, Some(2));
        let Message::UserState(other) = &msgs[8] else {
            panic!()
        };
        assert_eq!(
            (other.session, other.hash.as_deref()),
            (Some(1), Some("aa"))
        );
        // alice got bob's state
        let a = drain(&mut rx_a);
        assert!(matches!(a.last(), Some(Message::UserState(us)) if us.session == Some(2)));
        // Each user gets its own key.
        let Some(Message::CryptSetup(cs_a)) = a.first() else {
            panic!()
        };
        assert_ne!(cs_a.key, cs.key);
    }

    #[test]
    fn duplicate_and_ghost() {
        let (cfg, mut st) = state();
        let (_, _rx1) = add_user(&mut st, &cfg, "alice", Some("aa"));
        let (out, _) = add_user(&mut st, &cfg, "Alice", Some("bb"));
        assert!(
            matches!(out, AuthOutcome::Rejected(r) if r.r#type == Some(proto::reject::RejectType::UsernameInUse as i32))
        );
        let (out, _) = add_user(&mut st, &cfg, "alice", None);
        assert!(matches!(out, AuthOutcome::Rejected(_)));
        let (out, _rx2) = add_user(&mut st, &cfg, "alice", Some("aa"));
        let AuthOutcome::Accepted { session, .. } = out else {
            panic!("ghost not replaced")
        };
        assert_eq!(session, 2);
        assert_eq!(st.users().len(), 1);
        // Murmur allocation: freed ids go to the back of the queue.
        st.remove_user(2);
        let (out, _rx3) = add_user(&mut st, &cfg, "carol", None);
        assert!(matches!(out, AuthOutcome::Accepted { session: 3, .. }));
    }

    fn accepted(out: AuthOutcome) -> u32 {
        match out {
            AuthOutcome::Accepted { session, .. } => session,
            AuthOutcome::Rejected(r) => panic!("rejected: {r:?}"),
        }
    }

    #[test]
    fn murmur_allocation_wraps_around() {
        let (mut cfg, _) = state();
        cfg.max_users = 2;
        let mut pool = SessionPool::new(cfg.session_allocation, cfg.max_users);
        let first: Vec<u32> = (0..4998).map(|_| pool.take().unwrap()).collect();
        assert_eq!((first[0], first[4997]), (1, 4998));
        pool.release(7);
        pool.release(7); // ignored
        assert_eq!(pool.take(), Some(4999));
        assert_eq!(pool.take(), Some(7));
        assert_eq!(pool.take(), None);
    }

    #[test]
    fn lowest_free_reuses_sessions() {
        let (mut cfg, _) = state();
        cfg.session_allocation = SessionAllocation::LowestFree;
        let mut st = ServerState::new(&cfg.build_channels().unwrap(), &cfg).unwrap();
        let (a, _rx_a) = add_user(&mut st, &cfg, "alice", None);
        let (b, _rx_b) = add_user(&mut st, &cfg, "bob", None);
        assert_eq!((accepted(a), accepted(b)), (1, 2));
        assert!(st.remove_user(2));
        let (c, _rx_c) = add_user(&mut st, &cfg, "carol", None);
        assert_eq!(accepted(c), 2);
        // A kicked session stays taken until its connection task ends.
        assert!(st.kick(2, None));
        let (d, _rx_d) = add_user(&mut st, &cfg, "dave", None);
        assert_eq!(accepted(d), 3);
        assert!(!st.remove_user(2));
        let (e, _rx_e) = add_user(&mut st, &cfg, "eve", None);
        assert_eq!(accepted(e), 2);
        assert_eq!(st.users().len(), 3); // alice, dave, eve
    }

    #[test]
    fn invalid_names_and_password() {
        let (mut cfg, mut st) = state();
        for bad in [
            "",
            " x",
            "x ",
            "a\u{7}b",
            "mvid bridge",
            "Alice Smith",
            "a!b",
            "x/y",
        ] {
            let (out, _) = add_user(&mut st, &cfg, bad, None);
            assert!(matches!(out, AuthOutcome::Rejected(_)), "{bad:?}");
        }
        let long = "a".repeat(129);
        let (out, _) = add_user(&mut st, &cfg, &long, None);
        assert!(matches!(out, AuthOutcome::Rejected(_)));
        for good in ["mvid-bridge", "[bot].x", "a".repeat(128).as_str()] {
            let (out, _) = add_user(&mut st, &cfg, good, None);
            assert!(matches!(out, AuthOutcome::Accepted { .. }), "{good:?}");
        }
        cfg.password = Some("pw".into());
        let (out, _) = add_user(&mut st, &cfg, "x", None);
        assert!(
            matches!(out, AuthOutcome::Rejected(r) if r.r#type == Some(proto::reject::RejectType::WrongServerPw as i32))
        );
    }

    #[test]
    fn self_mute_deaf_rules() {
        let (cfg, mut st) = state();
        let (_, mut rx) = add_user(&mut st, &cfg, "a", None);
        drain(&mut rx);
        st.handle_message(
            &cfg,
            1,
            proto::UserState {
                self_deaf: Some(true),
                self_mute: Some(false),
                ..Default::default()
            }
            .into(),
        );
        let u = &st.users()[0];
        assert!(u.self_deaf && u.self_mute);
        st.handle_message(
            &cfg,
            1,
            proto::UserState {
                self_mute: Some(false),
                ..Default::default()
            }
            .into(),
        );
        let u = &st.users()[0];
        assert!(!u.self_deaf && !u.self_mute);
        let msgs = drain(&mut rx);
        assert_eq!(msgs.len(), 2);
        let Message::UserState(last) = &msgs[1] else {
            panic!()
        };
        assert_eq!(
            (last.actor, last.self_mute, last.self_deaf),
            (Some(1), Some(false), Some(false))
        );
    }
}
