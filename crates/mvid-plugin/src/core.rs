//! Sans-IO plugin logic: presence, roster, local state, signal routing.
//!
//! [`Core`] lives on the worker thread. It is driven by:
//!
//! * [`Core::handle_input`] — events gathered by the Mumble callbacks,
//! * [`Core::app_connected`] / [`Core::app_message`] / [`Core::app_disconnected`]
//!   — the IPC link to `mvid-app`,
//! * [`Core::handle_timeout`] at [`Core::poll_timeout`] — retransmits, pacing,
//!   root-description polling and API-timeout retries.
//!
//! Its outputs are Mumble API calls (`sendData`, `log`, `getChannelDescription`)
//! made through the [`MumbleApi`] it owns, messages for the app
//! ([`Core::take_app_messages`]) and side effects for the shell
//! ([`Core::take_actions`]). It never touches FFI or sockets, so it is tested
//! with [`crate::mock::MockApi`].
//!
//! Chat-log lines are **plain text**: Mumble HTML-escapes whatever a plugin
//! passes to `log()` and prefixes it with the plugin name (`mvid:`), so links
//! and markup cannot be used there.
//!
//! Anything another user can trigger (probe replies, `Reject`s, "started
//! sharing" lines) is rate-limited per sender, and optional replies are
//! skipped while the outgoing queue is backed up, so a hostile client cannot
//! starve our signalling or push the pacer down.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, PeerInfo, PluginToApp, TagStatus};
use mvid_proto::launch::LaunchTarget;
use mvid_proto::transport::{Event, Packet, Transport, TransportConfig};
use mvid_proto::{Caps, PROTOCOL_VERSION, ProtoError, RejectReason, Signal, StreamKind};

use crate::api::{ApiError, ChannelId, ConnectionId, MumbleApi, ROOT_CHANNEL, UserId};
use crate::callbacks::{DataPacket, Input, RosterSnapshot, ServerSnapshot, gather_server};
use crate::util::html_to_text;

/// Delay before retrying an API call that timed out on Mumble's main thread.
pub const API_RETRY_DELAY: Duration = Duration::from_millis(250);
/// Max length of an app-provided log line.
const MAX_LOG_LEN: usize = 8 * 1024;
/// At most one reply to a `Hello{reply:false}` probe per sender per interval.
pub const PROBE_REPLY_INTERVAL: Duration = Duration::from_secs(2);
/// Delays before re-probing a channel member that has not answered (the
/// entry after the last one is the give-up timer).
pub const PROBE_RETRY: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// At most one "no app" `Reject` per sender per interval.
pub const REJECT_INTERVAL: Duration = Duration::from_secs(2);
/// At most one "started sharing" chat line per sender per interval.
pub const SHARE_LOG_INTERVAL: Duration = Duration::from_secs(30);
/// Optional replies (probe answers) are skipped while more than this many
/// wire packets wait in the transport queue.
pub const OPTIONAL_QUEUE_LIMIT: usize = 16;
/// Probes from sessions outside our channel are only answered while the
/// queue is shorter than this.
const NON_MEMBER_QUEUE_LIMIT: usize = 4;
/// Max cached `BridgeHello`s (one per sender).
const MAX_BRIDGE_HELLOS: usize = 16;
/// Retry delays for gathering the server state after a failed sync gather.
const SYNC_RETRY: [Duration; 6] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// Static configuration of the core.
#[derive(Debug, Clone)]
pub struct CoreConfig {
    /// Reliable transport / pacer parameters.
    pub transport: TransportConfig,
    /// How often the root channel description is re-read for the bridge tag.
    pub tag_poll_interval: Duration,
    /// `MVID_AUTOSTART` override: launch `mvid-app` after server sync
    /// (`Some(true)`) or never (`Some(false)`); `None` = the app's opt-in
    /// file ([`CoreConfig::autostart_flag`]) decides.
    pub autostart: Option<bool>,
    /// The app's "start with Mumble" marker file, checked at every server
    /// sync (see [`crate::config::autostart_flag_path_with`]).
    pub autostart_flag: Option<std::path::PathBuf>,
    /// Plugin version reported in `Welcome`.
    pub plugin_version: String,
    /// Where users can get `mvid-app` (shown when it is not installed).
    /// `None`: no link is shown (the workspace has no real release URL yet).
    pub install_url: Option<String>,
    /// PID of the process the plugin runs in (Mumble), reported in
    /// `Welcome` so screen-share audio can leave Mumble out.
    pub mumble_pid: u32,
    /// Seed for transport message ids (should differ across restarts).
    pub seed: u32,
    /// First local `State` sequence number (should increase across restarts).
    pub initial_state_seq: u32,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            transport: TransportConfig::default(),
            tag_poll_interval: Duration::from_secs(30),
            autostart: None,
            autostart_flag: None,
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            install_url: option_env!("MVID_INSTALL_URL")
                .filter(|u| !u.trim().is_empty())
                .map(Into::into),
            mumble_pid: std::process::id(),
            seed: 1,
            initial_state_seq: 0,
        }
    }
}

/// Side effects the shell performs for the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start `mvid-app` pointed at this IPC endpoint.
    LaunchApp(LaunchTarget),
}

/// Result of an [`Action::LaunchApp`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// The app (or the OS URL handler) was started.
    Started,
    /// No installed app was found.
    NotInstalled,
    /// Launching failed for another reason.
    Failed(String),
}

#[derive(Debug, Clone)]
struct Member {
    name: String,
    hash: String,
}

#[derive(Debug)]
struct Session {
    conn: ConnectionId,
    local_session: UserId,
    local_name: String,
    local_hash: String,
    server_hash: String,
    channel_id: ChannelId,
    channel_name: String,
    /// Other users in our channel.
    members: BTreeMap<UserId, Member>,
}

/// What we know about another session from its plugin messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerMeta {
    /// Answered / sent a `Hello`: runs mvid-plugin.
    pub capable: bool,
    /// Their companion app is connected.
    pub app: bool,
    /// Latest accepted `State` sequence number.
    pub state_seq: Option<u32>,
    /// Publishing a screen share.
    pub screen: bool,
    /// Publishing a camera.
    pub camera: bool,
    /// The screen share carries computer audio.
    pub screen_audio: bool,
}

/// Our own published state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalState {
    /// Sequence number of the last broadcast `State`.
    pub seq: u32,
    /// Sharing a screen.
    pub screen: bool,
    /// Camera on.
    pub camera: bool,
    /// The screen share carries computer audio.
    pub screen_audio: bool,
}

#[derive(Debug, Clone)]
struct AppInfo {
    caps: Caps,
}

/// An outstanding `Hello{reply:false}` probe.
#[derive(Debug, Clone, Copy)]
struct Probe {
    /// Re-probes sent so far.
    attempts: usize,
    /// When to re-probe (or give up).
    next: Instant,
}

/// Per-sender rate-limit timestamps for replies other users can trigger.
#[derive(Debug, Clone, Default)]
struct Limits {
    probe_reply: Option<Instant>,
    reject: Option<Instant>,
    share_log: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
enum Limit {
    ProbeReply,
    Reject,
    ShareLog,
}

/// A `BridgeHello` as received, with the sender identity read at receipt.
#[derive(Debug, Clone)]
struct CachedHello {
    from: UserId,
    hash: String,
    name: String,
    signal: Signal,
    at: Instant,
}

/// A failed server-state gather being retried from the worker thread.
#[derive(Debug, Clone, Copy)]
struct SyncRetry {
    conn: ConnectionId,
    attempts: usize,
    next: Instant,
}

/// The plugin core. See the module docs.
pub struct Core<A: MumbleApi> {
    api: A,
    cfg: CoreConfig,
    transport: Transport,
    session: Option<Session>,
    peers: HashMap<UserId, PeerMeta>,
    /// Sessions we sent `Hello{reply:false}` to and that have not replied yet.
    probed: HashMap<UserId, Probe>,
    /// Rate limits for replies other sessions can trigger.
    limits: HashMap<UserId, Limits>,
    /// Latest `BridgeHello` per sender, replayed to a (re)connecting app.
    bridge_hellos: Vec<CachedHello>,
    /// Sessions that sent us a `BridgeHello`, with the sender hash seen at
    /// receipt. A bridge never answers `Hello`, so it is not probed while it
    /// stays the same user (same session and hash).
    bridges: HashMap<UserId, String>,
    /// Message ids of our own reliable `State` broadcasts.
    state_msgs: HashSet<u32>,
    /// Gathering the server state at sync failed; retrying.
    sync_retry: Option<SyncRetry>,
    local: LocalState,
    app: Option<AppInfo>,
    tag: (Option<String>, TagStatus),
    next_tag_poll: Option<Instant>,
    announced_conn: Option<ConnectionId>,
    launch: Option<LaunchTarget>,
    install_hint_shown: bool,
    /// Reliable message ids sent on behalf of the app.
    app_msgs: HashSet<u32>,
    pending_tx: Option<Packet>,
    retry_at: Option<Instant>,
    pending_logs: VecDeque<String>,
    outbox: Vec<PluginToApp>,
    actions: Vec<Action>,
}

impl<A: MumbleApi> Core<A> {
    /// New core using `api` for Mumble calls.
    pub fn new(api: A, cfg: CoreConfig, now: Instant) -> Self {
        Self {
            transport: Transport::new(cfg.transport, cfg.seed, now),
            local: LocalState {
                seq: cfg.initial_state_seq,
                screen: false,
                camera: false,
                screen_audio: false,
            },
            api,
            cfg,
            session: None,
            peers: HashMap::new(),
            probed: HashMap::new(),
            limits: HashMap::new(),
            bridge_hellos: Vec::new(),
            bridges: HashMap::new(),
            state_msgs: HashSet::new(),
            sync_retry: None,
            app: None,
            tag: (None, TagStatus::Unknown),
            next_tag_poll: None,
            announced_conn: None,
            launch: None,
            install_hint_shown: false,
            app_msgs: HashSet::new(),
            pending_tx: None,
            retry_at: None,
            pending_logs: VecDeque::new(),
            outbox: Vec::new(),
            actions: Vec::new(),
        }
    }

    /// Set the IPC endpoint used in launch arguments and log links.
    pub fn set_launch_target(&mut self, target: Option<LaunchTarget>) {
        self.launch = target;
    }

    // ----------------------------------------------------------------- inputs

    /// Process one event from the Mumble callbacks.
    pub fn handle_input(&mut self, input: Input, now: Instant) {
        match input {
            Input::ServerConnected(conn) => {
                tracing::info!(conn, "connecting to server");
                if self.sync_retry.is_some_and(|r| r.conn != conn) {
                    self.sync_retry = None;
                }
                if self.session.as_ref().is_some_and(|s| s.conn != conn) {
                    self.clear_session(now);
                }
            }
            Input::ServerSynchronized(snap) => {
                self.sync_retry = None;
                self.on_synced(*snap, now);
            }
            Input::SyncFailed(conn) => {
                if self.session.as_ref().is_none_or(|s| s.conn != conn) {
                    tracing::warn!(conn, "server state unavailable at sync; retrying");
                    self.sync_retry = Some(SyncRetry {
                        conn,
                        attempts: 0,
                        next: now + SYNC_RETRY[0],
                    });
                }
            }
            Input::ServerDisconnected(conn) => {
                tracing::info!(conn, "disconnected from server");
                if self.sync_retry.is_some_and(|r| r.conn == conn) {
                    self.sync_retry = None;
                }
                if self.session.as_ref().is_some_and(|s| s.conn == conn) {
                    self.clear_session(now);
                }
            }
            Input::Roster(r) => {
                // A roster event while the sync gather is pending: Mumble is
                // answering again, so retry right away.
                if self.session.is_none()
                    && let Some(retry) = self.sync_retry.as_mut()
                    && retry.conn == r.conn
                {
                    retry.next = now;
                    self.retry_sync(now);
                }
                self.on_roster(r, now);
            }
            Input::UserRemoved { conn, session } => self.on_user_removed(conn, session),
            Input::Data(p) => self.on_data(p, now),
        }
        self.flush(now);
    }

    fn clear_session(&mut self, now: Instant) {
        self.session = None;
        self.transport.reset(now);
        self.peers.clear();
        self.probed.clear();
        self.limits.clear();
        self.bridge_hellos.clear();
        self.bridges.clear();
        self.state_msgs.clear();
        self.app_msgs.clear();
        self.pending_tx = None;
        self.next_tag_poll = None;
        self.tag = (None, TagStatus::Unknown);
        self.push_server();
        self.push_channel();
        self.push_root_tag();
    }

    fn on_synced(&mut self, snap: ServerSnapshot, now: Instant) {
        let conn = snap.roster.conn;
        let same = self.session.as_ref().is_some_and(|s| s.conn == conn);
        if !same {
            if self.session.is_some() {
                self.clear_session(now);
            }
            self.session = Some(Session {
                conn,
                local_session: snap.roster.local_session,
                local_name: String::new(),
                local_hash: String::new(),
                server_hash: String::new(),
                channel_id: snap.roster.channel_id,
                channel_name: snap.roster.channel_name.clone(),
                // Empty, so every current member counts as new and gets a Hello.
                members: BTreeMap::new(),
            });
        }
        if let Some(s) = self.session.as_mut() {
            s.local_name = snap.local_name.clone();
            s.local_hash = snap.local_hash.clone();
            s.server_hash = snap.server_hash.clone();
        }
        tracing::info!(
            conn,
            local = snap.roster.local_session,
            channel = snap.roster.channel_id,
            users = snap.roster.users.len(),
            "server synchronized"
        );
        self.push_server();
        self.apply_root_description(snap.root_description, now);
        self.on_roster(snap.roster, now);
        self.push_channel();

        if self.announced_conn != Some(conn) {
            self.announced_conn = Some(conn);
            // Plain text only: Mumble escapes markup and adds the "mvid:"
            // prefix itself. The IPC token never goes into the chat log: an
            // app started by hand reads it from the discovery file.
            let autostart = self.autostart_enabled();
            match (&self.launch, self.app.is_some()) {
                (Some(_), true) => {
                    self.queue_log("video and screen sharing is ready.".into());
                }
                (Some(_), false) if autostart => self.queue_log(
                    "video and screen sharing is available; starting the mvid app.".into(),
                ),
                (Some(_), false) => self.queue_log(HINT_START_APP.into()),
                (None, _) => self.queue_log(
                    "plugin active, but the mvid app cannot connect to it \
                     (see mvid-plugin.log)."
                        .into(),
                ),
            }
            if autostart && self.app.is_none() {
                self.request_launch(None);
            }
        }
    }

    /// Whether to start the app on this server connection: the
    /// `MVID_AUTOSTART` override, else the app's opt-in file.
    fn autostart_enabled(&self) -> bool {
        self.cfg.autostart.unwrap_or_else(|| {
            self.cfg
                .autostart_flag
                .as_deref()
                .is_some_and(std::path::Path::is_file)
        })
    }

    fn on_roster(&mut self, r: RosterSnapshot, now: Instant) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if r.conn != s.conn {
            return;
        }
        s.local_session = r.local_session;
        let channel_changed = s.channel_id != r.channel_id;
        let members: BTreeMap<UserId, Member> = r
            .users
            .into_iter()
            .filter(|u| u.session != r.local_session)
            .map(|u| {
                (
                    u.session,
                    Member {
                        name: u.name,
                        hash: u.hash,
                    },
                )
            })
            .collect();
        let added: Vec<UserId> = members
            .keys()
            .filter(|k| channel_changed || !s.members.contains_key(k))
            .copied()
            .collect();
        let changed = channel_changed
            || s.channel_name != r.channel_name
            || members.len() != s.members.len()
            || members
                .iter()
                .any(|(k, m)| s.members.get(k).is_none_or(|o| o.name != m.name));
        if channel_changed {
            tracing::info!(
                from = s.channel_id,
                to = r.channel_id,
                "local channel changed"
            );
        }
        s.channel_id = r.channel_id;
        s.channel_name = r.channel_name;
        s.members = members;
        // A known bridge session now showing another hash is another user.
        let members = &s.members;
        self.bridges
            .retain(|id, hash| members.get(id).is_none_or(|m| m.hash == *hash));
        // What we know about the published state of users who just came into
        // view may be stale: while they were elsewhere, their `State` updates
        // went to their channel only. Forget it; the probe below makes them
        // re-send their current `State` if they are sharing.
        let mut reset = false;
        for id in &added {
            if let Some(meta) = self.peers.get_mut(id) {
                reset |= meta.screen || meta.camera;
                meta.state_seq = None;
                meta.screen = false;
                meta.camera = false;
                meta.screen_audio = false;
            }
        }
        let probe: Vec<UserId> = added
            .into_iter()
            .filter(|id| !self.bridges.contains_key(id))
            .collect();
        if !probe.is_empty() {
            self.send_probe(probe, now);
        }
        if changed || reset {
            self.push_channel();
        }
    }

    fn on_user_removed(&mut self, conn: ConnectionId, session: UserId) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if s.conn != conn {
            return;
        }
        let was_member = s.members.remove(&session).is_some();
        self.peers.remove(&session);
        self.probed.remove(&session);
        self.limits.remove(&session);
        self.bridge_hellos.retain(|h| h.from != session);
        self.bridges.remove(&session);
        self.transport.forget_peer(session);
        if let Some(p) = self.pending_tx.as_mut() {
            p.receivers.retain(|r| *r != session);
            if p.receivers.is_empty() {
                self.pending_tx = None;
            }
        }
        if was_member {
            self.push_channel();
        }
    }

    fn on_data(&mut self, p: DataPacket, now: Instant) {
        if self.session.as_ref().is_none_or(|s| s.conn != p.conn) {
            return;
        }
        self.transport.on_packet(p.sender, &p.data_id, &p.data, now);
        while let Some(ev) = self.transport.poll_event() {
            self.on_transport_event(ev, Some(&p), now);
        }
    }

    fn on_transport_event(&mut self, ev: Event, pkt: Option<&DataPacket>, now: Instant) {
        match ev {
            Event::Received { from, signal } => {
                let (hash, name) = match pkt.filter(|p| p.sender == from) {
                    Some(p) => (p.sender_hash.clone(), p.sender_name.clone()),
                    // Not reachable today (only on_packet yields Received), but
                    // never fall back to a cached identity for trust decisions.
                    None => (String::new(), self.member_name(from)),
                };
                self.on_signal(from, hash, name, signal, now);
            }
            Event::Delivered { msg_id } => {
                self.app_msgs.remove(&msg_id);
                self.state_msgs.remove(&msg_id);
                tracing::trace!(msg_id, "delivered");
            }
            Event::Failed { msg_id, receivers } => {
                tracing::debug!(msg_id, ?receivers, "reliable send gave up");
                if self.app_msgs.remove(&msg_id) {
                    self.push_app(PluginToApp::SendFailed {
                        msg_id,
                        to: receivers,
                    });
                } else if self.state_msgs.remove(&msg_id) {
                    self.on_state_failed(receivers, now);
                }
            }
        }
    }

    fn member_name(&self, session: UserId) -> String {
        self.session
            .as_ref()
            .and_then(|s| s.members.get(&session))
            .map(|m| m.name.clone())
            .unwrap_or_default()
    }

    fn is_member(&self, session: UserId) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.members.contains_key(&session))
    }

    fn on_signal(
        &mut self,
        from: UserId,
        hash: String,
        name: String,
        signal: Signal,
        now: Instant,
    ) {
        let sharing = self.local.screen || self.local.camera;
        let in_channel = self.is_member(from);
        match signal {
            Signal::Hello { v, reply, app, .. } => {
                let meta = self.peers.entry(from).or_default();
                let was = meta.clone();
                meta.capable = true;
                meta.app = app;
                if !reply {
                    // A fresh probe: the peer just synced / moved / restarted.
                    // Its next State may restart at any sequence number.
                    meta.state_seq = None;
                    meta.screen = false;
                    meta.camera = false;
                    meta.screen_audio = false;
                }
                let changed = *meta != was;
                tracing::debug!(from, v, reply, app, "hello");
                // Any Hello proves the peer runs mvid: stop probing it.
                let was_probed = self.probed.remove(&from).is_some();
                if !reply {
                    let queue_limit = if in_channel {
                        OPTIONAL_QUEUE_LIMIT
                    } else {
                        NON_MEMBER_QUEUE_LIMIT
                    };
                    if self.transport.queued() >= queue_limit {
                        tracing::debug!(from, "probe not answered: send queue backed up");
                    } else if !self.allow(from, Limit::ProbeReply, now) {
                        tracing::debug!(from, "probe not answered: rate limited");
                    } else {
                        self.send_hello(vec![from], true);
                        if sharing && in_channel {
                            self.send_state(vec![from], now);
                        }
                    }
                } else if was_probed && sharing && in_channel {
                    self.send_state(vec![from], now);
                }
                if changed && in_channel {
                    self.push_channel();
                }
            }
            Signal::State {
                seq,
                screen,
                camera,
                screen_audio,
            } => {
                let screen_audio = screen_audio && screen;
                let meta = self.peers.entry(from).or_default();
                if meta.state_seq.is_some_and(|old| seq <= old) {
                    tracing::debug!(from, seq, "stale state dropped");
                    return;
                }
                let started_screen = screen && !meta.screen;
                let changed = (meta.screen, meta.camera, meta.screen_audio, meta.capable)
                    != (screen, camera, screen_audio, true);
                meta.state_seq = Some(seq);
                meta.capable = true;
                meta.screen = screen;
                meta.camera = camera;
                meta.screen_audio = screen_audio;
                self.probed.remove(&from);
                if in_channel {
                    if changed {
                        self.push_channel();
                    }
                    if started_screen && self.allow(from, Limit::ShareLog, now) {
                        self.log_started_sharing(from, &name);
                    }
                }
            }
            Signal::Ack { .. } => {}
            signal => {
                if matches!(signal, Signal::BridgeHello { .. }) {
                    self.cache_bridge_hello(from, &hash, &name, &signal, now);
                    self.note_bridge(from, &hash);
                }
                if self.app.is_some() {
                    self.push_app(PluginToApp::Signal {
                        from,
                        from_hash: hash,
                        from_name: name,
                        signal,
                    });
                } else if let Signal::Watch { sid, .. } = signal {
                    // Nobody to answer the request: refuse it right away.
                    // Unreliable and rate-limited: anyone can send Watch, and
                    // a reliable reply to a peer that never ACKs would back
                    // our pacer off.
                    if self.allow(from, Limit::Reject, now) {
                        let reject = Signal::Reject {
                            sid,
                            reason: RejectReason::NoApp,
                        };
                        if let Err(e) = self.transport.send(vec![from], &reject, false, now) {
                            tracing::warn!(error = %e, "could not queue reject");
                        }
                    } else {
                        tracing::debug!(from, "watch without app: reject rate limited");
                    }
                } else {
                    tracing::debug!(from, "signal for app dropped: app not connected");
                }
            }
        }
    }

    /// Per-sender rate limit: returns whether the action is allowed now (and
    /// records it).
    fn allow(&mut self, from: UserId, which: Limit, now: Instant) -> bool {
        let l = self.limits.entry(from).or_default();
        let (slot, interval) = match which {
            Limit::ProbeReply => (&mut l.probe_reply, PROBE_REPLY_INTERVAL),
            Limit::Reject => (&mut l.reject, REJECT_INTERVAL),
            Limit::ShareLog => (&mut l.share_log, SHARE_LOG_INTERVAL),
        };
        if slot.is_some_and(|t| now.duration_since(t) < interval) {
            return false;
        }
        *slot = Some(now);
        true
    }

    fn cache_bridge_hello(
        &mut self,
        from: UserId,
        hash: &str,
        name: &str,
        signal: &Signal,
        now: Instant,
    ) {
        let entry = CachedHello {
            from,
            hash: hash.to_owned(),
            name: name.to_owned(),
            signal: signal.clone(),
            at: now,
        };
        if let Some(h) = self.bridge_hellos.iter_mut().find(|h| h.from == from) {
            *h = entry;
            return;
        }
        if self.bridge_hellos.len() >= MAX_BRIDGE_HELLOS {
            // Evict the oldest entry, preferring ones that do not match the
            // bridge hash published in the root channel tag.
            let tag = self.tag.0.clone();
            let victim = self
                .bridge_hellos
                .iter()
                .enumerate()
                .min_by_key(|(_, h)| (tag.as_deref() == Some(h.hash.as_str()), h.at))
                .map(|(i, _)| i);
            if let Some(i) = victim {
                self.bridge_hellos.remove(i);
            }
        }
        self.bridge_hellos.push(entry);
    }

    /// Remember that `from` (with `hash`) is a bridge: it never answers
    /// `Hello`, so stop probing it. Forgotten when the session leaves, the
    /// server connection ends, or the session shows up with another hash.
    fn note_bridge(&mut self, from: UserId, hash: &str) {
        if self.probed.remove(&from).is_some() {
            tracing::debug!(from, "bridge session: probing stopped");
        }
        self.bridges.insert(from, hash.to_owned());
    }

    /// Re-send cached `BridgeHello`s to the app (with their receipt-time
    /// sender hash), e.g. after it (re)connected.
    fn replay_bridge_hellos(&mut self) {
        let hellos: Vec<CachedHello> = self.bridge_hellos.clone();
        for h in hellos {
            self.push_app(PluginToApp::Signal {
                from: h.from,
                from_hash: h.hash,
                from_name: h.name,
                signal: h.signal,
            });
        }
    }

    /// A reliable `State` of ours was never acknowledged by `receivers`: they
    /// no longer run mvid (plugin disabled or crashed). Stop treating them as
    /// capable, so later broadcasts do not keep backing off our pacer, and
    /// probe them again in case they come back.
    fn on_state_failed(&mut self, receivers: Vec<UserId>, now: Instant) {
        let mut changed = false;
        let mut reprobe = Vec::new();
        for r in receivers {
            if let Some(meta) = self.peers.get_mut(&r)
                && meta.capable
            {
                tracing::info!(
                    session = r,
                    "peer stopped acknowledging; marked not capable"
                );
                meta.capable = false;
                meta.app = false;
                meta.screen = false;
                meta.camera = false;
                meta.screen_audio = false;
                meta.state_seq = None;
                changed = true;
            }
            if self.is_member(r) && !self.bridges.contains_key(&r) {
                reprobe.push(r);
            }
        }
        if !reprobe.is_empty() {
            // Schedule (not send now): the peer just failed to answer.
            for r in reprobe {
                self.probed.insert(
                    r,
                    Probe {
                        attempts: 0,
                        next: now + PROBE_RETRY[0],
                    },
                );
            }
        }
        if changed {
            self.push_channel();
        }
    }

    fn log_started_sharing(&mut self, from: UserId, name: &str) {
        let who = if name.is_empty() {
            format!("User {from}")
        } else {
            name.to_owned()
        };
        let line = if self.app.is_some() {
            format!("{who} started sharing their screen.")
        } else {
            format!("{who} started sharing their screen. {HINT_WATCH}")
        };
        self.queue_log(line);
    }

    // -------------------------------------------------------------------- app

    /// An app authenticated over IPC. Queues `Welcome`, a state snapshot and
    /// any cached `BridgeHello`s.
    ///
    /// If another app connection was active, it is treated as gone: whatever
    /// it published is withdrawn and its pending message ids are forgotten,
    /// so the new app starts from a clean state.
    pub fn app_connected(&mut self, caps: Caps, now: Instant) {
        let old_caps = self.app.as_ref().map(|a| a.caps.clone());
        if old_caps.is_some() {
            tracing::info!("app connection replaced");
            self.app_msgs.clear();
            if self.local.screen || self.local.camera {
                self.set_state(false, false, false, now);
            }
            // Nothing queued for the old connection belongs to the new one.
            self.outbox.clear();
        }
        let caps_changed = old_caps.as_ref() != Some(&caps);
        self.app = Some(AppInfo { caps });
        self.push_app(PluginToApp::Welcome {
            ipc_version: IPC_VERSION,
            plugin_version: self.cfg.plugin_version.clone(),
            mumble_pid: Some(self.cfg.mumble_pid),
        });
        self.push_server();
        self.push_channel();
        self.push_root_tag();
        self.replay_bridge_hellos();
        if old_caps.is_none() {
            tracing::info!("app connected");
        }
        if caps_changed {
            self.announce_app_flag();
        }
        self.flush(now);
    }

    /// The app connection closed (or sent `Bye`).
    pub fn app_disconnected(&mut self, now: Instant) {
        if self.app.take().is_none() {
            return;
        }
        tracing::info!("app disconnected");
        self.outbox.clear();
        self.app_msgs.clear();
        if self.local.screen || self.local.camera {
            self.set_state(false, false, false, now);
        }
        self.announce_app_flag();
        self.flush(now);
    }

    /// Whether an app is connected.
    pub fn app_is_connected(&self) -> bool {
        self.app.is_some()
    }

    /// Handle one message from the connected app.
    pub fn app_message(&mut self, msg: AppToPlugin, now: Instant) {
        match msg {
            AppToPlugin::Hello { .. } => tracing::warn!("duplicate Hello from app ignored"),
            AppToPlugin::Send {
                req,
                to,
                signal,
                reliable,
            } => self.app_send(req, to, signal, reliable, now),
            AppToPlugin::SetState {
                screen,
                camera,
                screen_audio,
            } => self.set_state(screen, camera, screen_audio, now),
            AppToPlugin::Log { html } => {
                // Mumble escapes markup in plugin log lines; post the text.
                let mut text = html_to_text(&html);
                if text.len() > MAX_LOG_LEN {
                    let mut cut = MAX_LOG_LEN;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                }
                if !text.is_empty() {
                    self.queue_log(text);
                }
            }
            AppToPlugin::Refresh => {
                if let Some(conn) = self.session.as_ref().map(|s| s.conn) {
                    let res = self.api.channel_description(conn, ROOT_CHANNEL);
                    self.apply_root_description(res, now);
                }
                self.push_server();
                self.push_channel();
                self.push_root_tag();
                self.replay_bridge_hellos();
            }
            AppToPlugin::Bye => self.app_disconnected(now),
        }
        self.flush(now);
    }

    fn app_send(&mut self, req: u64, to: Vec<u32>, signal: Signal, reliable: bool, now: Instant) {
        let reject = |core: &mut Self, reason: String| {
            tracing::warn!(req, reason, "app send rejected");
            core.push_app(PluginToApp::SendRejected { req, reason });
        };
        if !signal.is_for_app() {
            return reject(self, REJECT_PLUGIN_OWNED.into());
        }
        let Some(local) = self.session.as_ref().map(|s| s.local_session) else {
            return reject(self, REJECT_NOT_CONNECTED.into());
        };
        let to: Vec<u32> = to.into_iter().filter(|t| *t != local).collect();
        match self.transport.send(to, &signal, reliable, now) {
            Ok(msg_id) => {
                if reliable {
                    self.app_msgs.insert(msg_id);
                }
                self.push_app(PluginToApp::Queued { req, msg_id });
            }
            Err(ProtoError::NoReceivers) => reject(self, REJECT_NO_RECEIVERS.into()),
            Err(e) => reject(self, e.to_string()),
        }
    }

    /// Publish a new local state to capable channel members.
    fn set_state(&mut self, screen: bool, camera: bool, screen_audio: bool, now: Instant) {
        let screen_audio = screen_audio && screen;
        if (screen, camera, screen_audio)
            == (
                self.local.screen,
                self.local.camera,
                self.local.screen_audio,
            )
        {
            return;
        }
        let started_screen = screen && !self.local.screen;
        self.local.seq = self.local.seq.wrapping_add(1);
        self.local.screen = screen;
        self.local.camera = camera;
        self.local.screen_audio = screen_audio;
        let targets = self.capable_members();
        if !targets.is_empty() {
            self.send_state(targets, now);
        }
        if started_screen {
            self.queue_log("you are sharing your screen.".into());
        }
        self.push_channel();
    }

    /// Our current published state.
    pub fn local_state(&self) -> LocalState {
        self.local
    }

    // ------------------------------------------------------------------ timers

    /// Run timers and flush queued work. Call at [`Self::poll_timeout`].
    pub fn handle_timeout(&mut self, now: Instant) {
        self.transport.handle_timeout(now);
        self.retry_sync(now);
        if let (Some(t), Some(conn)) = (self.next_tag_poll, self.session.as_ref().map(|s| s.conn))
            && t <= now
        {
            let res = self.api.channel_description(conn, ROOT_CHANNEL);
            self.apply_root_description(res, now);
        }
        self.reprobe(now);
        self.flush(now);
    }

    /// Re-try gathering the server state after a failed gather at sync
    /// (cross-thread API calls from the worker).
    fn retry_sync(&mut self, now: Instant) {
        let Some(retry) = self.sync_retry else {
            return;
        };
        if retry.next > now {
            return;
        }
        if self.session.as_ref().is_some_and(|s| s.conn == retry.conn) {
            self.sync_retry = None;
            return;
        }
        match gather_server(&self.api, retry.conn) {
            Ok(snap) => {
                tracing::info!(conn = retry.conn, "server state gathered on retry");
                self.sync_retry = None;
                self.on_synced(snap, now);
            }
            Err(ApiError::ShuttingDown) => self.sync_retry = None,
            Err(e) if e.is_connection_gone() => {
                tracing::warn!(conn = retry.conn, error = %e, "connection gone; sync retry stopped");
                self.sync_retry = None;
            }
            Err(e) => {
                let attempts = retry.attempts + 1;
                let delay = SYNC_RETRY[attempts.min(SYNC_RETRY.len() - 1)];
                tracing::debug!(conn = retry.conn, error = %e, attempts, "sync retry failed");
                self.sync_retry = Some(SyncRetry {
                    conn: retry.conn,
                    attempts,
                    next: now + delay,
                });
            }
        }
    }

    /// Re-send probes to channel members that have not answered.
    fn reprobe(&mut self, now: Instant) {
        if self.session.is_none() {
            self.probed.clear();
            return;
        }
        let due: Vec<UserId> = self
            .probed
            .iter()
            .filter(|(_, p)| p.next <= now)
            .map(|(id, _)| *id)
            .collect();
        if due.is_empty() {
            return;
        }
        let mut targets = Vec::new();
        for id in due {
            let Some(p) = self.probed.get_mut(&id) else {
                continue;
            };
            if p.attempts >= PROBE_RETRY.len()
                || self.bridges.contains_key(&id)
                || !self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.members.contains_key(&id))
            {
                self.probed.remove(&id);
                continue;
            }
            p.attempts += 1;
            p.next = now
                + PROBE_RETRY
                    .get(p.attempts)
                    .copied()
                    .unwrap_or(PROBE_RETRY[PROBE_RETRY.len() - 1]);
            targets.push(id);
        }
        if !targets.is_empty() {
            tracing::debug!(?targets, "re-probing members that did not answer");
            self.send_hello(targets, false);
        }
    }

    /// When [`Self::handle_timeout`] should next run.
    pub fn poll_timeout(&mut self, now: Instant) -> Option<Instant> {
        let mut t = self.transport.poll_timeout(now);
        let mut take = |c: Instant| t = Some(t.map_or(c, |x: Instant| x.min(c)));
        if let (true, Some(p)) = (self.session.is_some(), self.next_tag_poll) {
            take(p);
        }
        if self.session.is_some()
            && let Some(p) = self.probed.values().map(|p| p.next).min()
        {
            take(p);
        }
        if let Some(r) = &self.sync_retry {
            take(r.next);
        }
        if self.pending_tx.is_some() || !self.pending_logs.is_empty() {
            take(self.retry_at.unwrap_or(now));
        }
        t
    }

    // ---------------------------------------------------------------- outputs

    /// Drain messages for the app (empty while no app is connected).
    pub fn take_app_messages(&mut self) -> Vec<PluginToApp> {
        std::mem::take(&mut self.outbox)
    }

    /// Drain side effects for the shell.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// Ask the shell to launch the app (optionally watching a stream).
    pub fn request_launch(&mut self, watch: Option<(u32, StreamKind)>) {
        match &self.launch {
            Some(t) => self
                .actions
                .push(Action::LaunchApp(LaunchTarget { watch, ..t.clone() })),
            None => tracing::warn!("cannot launch app: no IPC endpoint"),
        }
    }

    /// Report the result of an [`Action::LaunchApp`].
    pub fn on_launch_result(&mut self, outcome: LaunchOutcome) {
        match outcome {
            LaunchOutcome::Started => tracing::info!("app launch requested"),
            LaunchOutcome::NotInstalled | LaunchOutcome::Failed(_) => {
                tracing::warn!(?outcome, "app launch failed");
                if !self.install_hint_shown {
                    self.install_hint_shown = true;
                    let line = match &self.cfg.install_url {
                        Some(url) => format!(
                            "the mvid companion app is not installed (or could not be \
                             started). Get it from {url}"
                        ),
                        None => "the mvid companion app is not installed (or could not be \
                                 started). Install mvid-app, or open it once with \"Start mvid \
                                 automatically\" ticked so Mumble knows where it is, or set \
                                 MVID_APP to its location."
                            .to_owned(),
                    };
                    self.queue_log(line);
                }
            }
        }
    }

    // ------------------------------------------------------------- inspection

    /// Roster as sent to the app (local user first).
    pub fn roster(&self) -> Vec<PeerInfo> {
        let Some(s) = &self.session else {
            return Vec::new();
        };
        let mut users = Vec::with_capacity(s.members.len() + 1);
        users.push(PeerInfo {
            session: s.local_session,
            name: s.local_name.clone(),
            hash: s.local_hash.clone(),
            capable: true,
            app: self.app.is_some(),
            screen: self.local.screen,
            camera: self.local.camera,
            screen_audio: self.local.screen_audio,
            is_local: true,
        });
        for (id, m) in &s.members {
            let meta = self.peers.get(id).cloned().unwrap_or_default();
            users.push(PeerInfo {
                session: *id,
                name: m.name.clone(),
                hash: m.hash.clone(),
                capable: meta.capable,
                app: meta.app,
                screen: meta.screen,
                camera: meta.camera,
                screen_audio: meta.screen_audio,
                is_local: false,
            });
        }
        users
    }

    /// What we know about `session`.
    pub fn peer(&self, session: UserId) -> Option<&PeerMeta> {
        self.peers.get(&session)
    }

    /// Current bridge tag and status.
    pub fn root_tag(&self) -> (Option<String>, TagStatus) {
        self.tag.clone()
    }

    /// Whether a synchronized server connection is active.
    pub fn is_connected(&self) -> bool {
        self.session.is_some()
    }

    /// The underlying transport (diagnostics/tests).
    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    // -------------------------------------------------------------- internals

    fn hello_caps(&self) -> Caps {
        self.app
            .as_ref()
            .map(|a| a.caps.clone())
            .unwrap_or_default()
    }

    fn capable_members(&self) -> Vec<UserId> {
        self.session
            .as_ref()
            .map(|s| {
                s.members
                    .keys()
                    .filter(|k| self.peers.get(k).is_some_and(|p| p.capable))
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn announce_app_flag(&mut self) {
        let targets = self.capable_members();
        if !targets.is_empty() {
            self.send_hello(targets, true);
        }
    }

    /// Queue an (unreliable) `Hello` for `targets`.
    fn send_hello(&mut self, targets: Vec<UserId>, reply: bool) -> bool {
        if self.session.is_none() || targets.is_empty() {
            return false;
        }
        let hello = Signal::Hello {
            v: PROTOCOL_VERSION,
            caps: self.hello_caps(),
            reply,
            app: self.app.is_some(),
        };
        // `now` is unused by Transport::send for unreliable messages.
        match self.transport.send(targets, &hello, false, Instant::now()) {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(error = %e, "could not queue hello");
                false
            }
        }
    }

    /// Probe `targets` (`Hello{reply:false}`) and track them for re-probing.
    fn send_probe(&mut self, targets: Vec<UserId>, now: Instant) {
        if self.send_hello(targets.clone(), false) {
            for t in targets {
                self.probed.insert(
                    t,
                    Probe {
                        attempts: 0,
                        next: now + PROBE_RETRY[0],
                    },
                );
            }
        }
    }

    fn send_state(&mut self, targets: Vec<UserId>, now: Instant) {
        let state = Signal::State {
            seq: self.local.seq,
            screen: self.local.screen,
            camera: self.local.camera,
            screen_audio: self.local.screen_audio,
        };
        match self.transport.send(targets, &state, true, now) {
            Ok(id) => {
                self.state_msgs.insert(id);
            }
            Err(e) => tracing::warn!(error = %e, "could not queue state"),
        }
    }

    fn apply_root_description(&mut self, res: Result<String, ApiError>, now: Instant) {
        let next = (|| {
            let tag = match res {
                Ok(d) => (mvid_proto::tag::parse_tag(&d), TagStatus::Read),
                Err(e) if e.is_unsynchronized_blob() => (None, TagStatus::Unsynchronized),
                Err(e) if e.is_retryable() => return None,
                Err(e) => {
                    tracing::warn!(error = %e, "could not read root channel description");
                    (None, TagStatus::Unknown)
                }
            };
            Some(tag)
        })();
        match next {
            Some(tag) => {
                self.next_tag_poll = Some(now + self.cfg.tag_poll_interval);
                if tag != self.tag {
                    tracing::info!(hash = ?tag.0, status = ?tag.1, "root tag");
                    self.tag = tag;
                    self.push_root_tag();
                }
            }
            None => self.next_tag_poll = Some(now + Duration::from_secs(5)),
        }
    }

    fn queue_log(&mut self, line: String) {
        self.pending_logs.push_back(line);
    }

    fn push_app(&mut self, msg: PluginToApp) {
        if self.app.is_some() {
            self.outbox.push(msg);
        }
    }

    fn push_server(&mut self) {
        let msg = match &self.session {
            Some(s) => PluginToApp::Server {
                connected: true,
                server_hash: non_empty(&s.server_hash),
                local_session: Some(s.local_session),
                local_name: Some(s.local_name.clone()),
                local_hash: non_empty(&s.local_hash),
            },
            None => PluginToApp::Server {
                connected: false,
                server_hash: None,
                local_session: None,
                local_name: None,
                local_hash: None,
            },
        };
        self.push_app(msg);
    }

    fn push_channel(&mut self) {
        if self.app.is_none() {
            return;
        }
        let (channel_id, channel_name) = self
            .session
            .as_ref()
            .map(|s| {
                (
                    u32::try_from(s.channel_id).unwrap_or(0),
                    s.channel_name.clone(),
                )
            })
            .unwrap_or_default();
        let users = self.roster();
        self.push_app(PluginToApp::Channel {
            channel_id,
            channel_name,
            users,
        });
    }

    fn push_root_tag(&mut self) {
        let (bridge_hash, status) = self.tag.clone();
        self.push_app(PluginToApp::RootTag {
            bridge_hash,
            status,
        });
    }

    /// Drain transport events and push queued packets / log lines to Mumble.
    fn flush(&mut self, now: Instant) {
        while let Some(ev) = self.transport.poll_event() {
            self.on_transport_event(ev, None, now);
        }
        if self.retry_at.is_some_and(|t| now < t) {
            return;
        }
        self.retry_at = None;
        self.pump_packets(now);
        self.pump_logs(now);
    }

    fn pump_packets(&mut self, now: Instant) {
        let Some(conn) = self.session.as_ref().map(|s| s.conn) else {
            self.pending_tx = None;
            return;
        };
        loop {
            if self.retry_at.is_some() {
                return;
            }
            let pkt = match self.pending_tx.take() {
                Some(p) => p,
                None => match self.transport.poll_transmit(now) {
                    Some(p) => p,
                    None => return,
                },
            };
            if let Some(rest) = self.send_packet(conn, pkt) {
                self.pending_tx = Some(rest);
                self.retry_at = Some(now + API_RETRY_DELAY);
            }
        }
    }

    /// Send one packet. Returns the part that must be retried later (API
    /// timeout), if any.
    fn send_packet(&self, conn: ConnectionId, pkt: Packet) -> Option<Packet> {
        match self
            .api
            .send_data(conn, &pkt.receivers, &pkt.data, pkt.data_id)
        {
            Ok(()) => None,
            Err(e) if e.is_retryable() => Some(pkt),
            Err(e) if e.is_user_not_found() && pkt.receivers.len() > 1 => {
                // One receiver is gone; Mumble rejects the whole call. Deliver
                // to the others individually.
                for (i, r) in pkt.receivers.iter().enumerate() {
                    match self.api.send_data(conn, &[*r], &pkt.data, pkt.data_id) {
                        Ok(()) => {}
                        Err(e) if e.is_retryable() => {
                            return Some(Packet {
                                receivers: pkt.receivers[i..].to_vec(),
                                ..pkt
                            });
                        }
                        Err(e) => tracing::debug!(receiver = r, error = %e, "sendData failed"),
                    }
                }
                None
            }
            Err(ApiError::ShuttingDown) => None,
            Err(e) => {
                tracing::warn!(error = %e, data_id = pkt.data_id, "sendData failed; packet dropped");
                None
            }
        }
    }

    fn pump_logs(&mut self, now: Instant) {
        if self.retry_at.is_some() {
            return;
        }
        while let Some(line) = self.pending_logs.front() {
            match self.api.log(line) {
                Ok(()) => {
                    self.pending_logs.pop_front();
                }
                Err(e) if e.is_retryable() => {
                    self.retry_at = Some(now + API_RETRY_DELAY);
                    return;
                }
                Err(ApiError::ShuttingDown) => {
                    self.pending_logs.clear();
                    return;
                }
                Err(e) => {
                    tracing::debug!(error = %e, "log failed");
                    self.pending_logs.pop_front();
                }
            }
        }
    }
}

/// Chat-log hint after sync while no app is connected (and no autostart).
pub const HINT_START_APP: &str = "video and screen sharing is available. Start the mvid app \
     (it connects to this plugin automatically). To have Mumble start it for you, tick \
     \"Start mvid automatically when Mumble connects\" in the app's settings.";
/// Appended to "started sharing" lines while no app is connected.
pub const HINT_WATCH: &str = "Start the mvid app to watch (it connects automatically).";

/// `SendRejected` reason: the app tried to send `Hello`/`State`/`Ack`.
pub const REJECT_PLUGIN_OWNED: &str = "plugin_owned_signal";
/// `SendRejected` reason: no synchronized server connection.
pub const REJECT_NOT_CONNECTED: &str = "not_connected";
/// `SendRejected` reason: no receivers left (empty, or only ourselves).
pub const REJECT_NO_RECEIVERS: &str = "no_receivers";

fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_owned())
}
