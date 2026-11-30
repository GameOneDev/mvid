//! P2P session manager (viewer-initiated, non-trickle ICE).
//!
//! The manager is a synchronous state machine. It consumes
//! * peer [`Signal`]s (`Watch`, `Offer`, `Answer`, `Reject`, `Unwatch`, `Bye`,
//!   and relay messages tunnelled in `Answer { sid: 0 }`),
//! * local intents ([`P2pManager::watch`], [`P2pManager::set_sharing`]),
//! * results from the media layer ([`BackendEvent`]),
//!
//! and produces [`P2pOutput`]s: signals to send to peers and events for the UI.
//! All WebRTC work is delegated to a [`PeerBackend`], so the logic can be unit
//! tested with a fake backend and driven by real libwebrtc in production (see
//! [`crate::rtc::RtcBackend`]).
//!
//! Flow: the viewer sends `Watch{sid, kind}`; the sharer creates a peer
//! connection with the track for `kind`, gathers ICE and sends a complete
//! `Offer`; the viewer answers with a complete `Answer`. `Reject` refuses a
//! watch, `Unwatch` / `Bye` tear sessions down.
//!
//! Relaying (`docs/design/p2p-relay.md`): viewers that receive a stream can
//! pass it on. A full origin redirects a relay-aware newcomer to a viewer
//! with free relay slots ([`RelayMsg::Redirect`]); the newcomer asks that
//! relay ([`RelayMsg::RelayWatch`]), which serves it like a sharer with a
//! session of its own. A watch is therefore an *intent* keyed by the
//! (origin, kind) of the stream, whose current session may be with the
//! origin or with a relay; when a relay goes away the intent re-requests the
//! origin instead of ending ([`WatchState::Rerouting`]). Capability is
//! discovered through an SDP attribute and tunnel messages, so apps without
//! relay support are never sent anything new (see [`mvid_proto::relay`]).
//!
//! Consent: every `Offer` and `Answer` carries our ICE candidates, i.e. our
//! LAN address and (with STUN) our public address, and applying a peer's
//! offer starts connectivity checks that reveal the same to the peer. So the
//! manager only creates offers and answers under [`DirectPolicy::Allowed`].
//! Under [`DirectPolicy::Ask`] incoming `Watch` requests are held (see
//! [`P2pEvent::ConsentRequests`]) until the caller allows direct connections
//! ([`P2pManager::set_policy`]), declines them ([`P2pManager::decline_held`])
//! or they time out; under [`DirectPolicy::Refuse`] they are rejected at once.
//! After a decline, the same viewers are turned away without asking for
//! [`P2pConfig::decline_quiet`], so repeated requests cannot keep the prompt
//! open. Relay requests are never held: a relay without consent refuses.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use mvid_proto::relay::{
    self as rp, MAX_DEPTH, MAX_LIST, RELAY_CAPACITY_LIMIT, RelayMsg, SdpRelayAttr,
};
use mvid_proto::{RejectReason, Signal, StreamKind};

use crate::media::Owner;
use crate::relay::{ChildView, RelayCheck, RelayDecision, RelayTree, RetryBudget};

/// Session id chosen by the viewer.
pub type Sid = u64;

/// Which side of a session we are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// We publish the stream.
    Sharer,
    /// We receive the stream.
    Viewer,
}

/// Most watch requests held for consent at once; more are rejected.
const MAX_HELD: usize = 16;
/// A redirect answer is repeated (not recomputed) for duplicates this long.
const ANSWER_MEMORY: Duration = Duration::from_secs(30);
/// At most one blind relay probe per origin this often.
const PROBE_INTERVAL: Duration = Duration::from_secs(60);
/// Extra wait per earlier re-request in the budget window.
const REROUTE_BACKOFF: Duration = Duration::from_secs(3);

/// Whether direct connections (which reveal our IP address to the peer and
/// its network) may be negotiated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DirectPolicy {
    /// The user agreed: negotiate normally.
    Allowed,
    /// Not agreed yet: hold incoming watch requests until the user decides.
    #[default]
    Ask,
    /// Not agreed and nobody to ask (headless): refuse watch requests.
    Refuse,
}

/// Unique session key: remote Mumble session, sid and our role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub peer: u32,
    pub sid: Sid,
    pub role: Role,
}

/// The stream a sharer session sends: our own (`Owner::Local`) or one we
/// relay (`Owner::Remote(origin)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamRef {
    pub origin: Owner,
    pub kind: StreamKind,
}

impl StreamRef {
    pub fn local(kind: StreamKind) -> Self {
        Self {
            origin: Owner::Local,
            kind,
        }
    }

    pub fn relayed(origin: u32, kind: StreamKind) -> Self {
        Self {
            origin: Owner::Remote(origin),
            kind,
        }
    }
}

/// WebRTC operations needed by the manager. Every call is fire-and-forget;
/// results come back as [`BackendEvent`]s through
/// [`P2pManager::on_backend_event`].
pub trait PeerBackend {
    /// Sharer: create a peer connection sending `stream` (our own track, or
    /// the relay hub of a stream we receive), create an offer, gather ICE
    /// and report [`BackendEvent::LocalSdp`].
    fn create_offer(&mut self, key: SessionKey, stream: StreamRef);
    /// Viewer: create a receive-only peer connection, apply `offer_sdp`,
    /// create an answer, gather ICE and report [`BackendEvent::LocalSdp`].
    /// Received video is delivered to the frame sink for (`origin`, `kind`)
    /// (`origin` differs from `key.peer` for a relayed stream).
    fn create_answer(&mut self, key: SessionKey, origin: u32, kind: StreamKind, offer_sdp: &str);
    /// Sharer: apply the viewer's answer.
    fn set_answer(&mut self, key: SessionKey, answer_sdp: &str);
    /// Close and forget the peer connection (idempotent).
    fn close(&mut self, key: SessionKey);
    /// When the last video frame of `origin`'s `kind` arrived (from any
    /// upstream session); `None` if none yet.
    fn last_frame(&self, _origin: u32, _kind: StreamKind) -> Option<Instant> {
        None
    }
    /// We no longer watch `origin`'s `kind`: drop its relay hub, if any.
    fn drop_relay_hub(&mut self, _origin: u32, _kind: StreamKind) {}
}

/// Results from the [`PeerBackend`].
#[derive(Clone, Debug, PartialEq)]
pub enum BackendEvent {
    /// Local SDP (offer for the sharer, answer for the viewer) with all
    /// gathered candidates embedded.
    LocalSdp { key: SessionKey, sdp: String },
    /// ICE/DTLS connected.
    Connected { key: SessionKey },
    /// Negotiation or connection failed (or the connection was lost).
    Failed { key: SessionKey, error: String },
}

/// State of something we are watching, for the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchState {
    /// `Watch` sent, waiting for the sharer's offer.
    Requesting,
    /// Offer received, negotiating.
    Connecting,
    Connected,
    /// The relay we watched through went away: asking the origin for a new
    /// way (the watch stays).
    Rerouting,
    Rejected(RejectReason),
    Failed(String),
    /// Ended by us or by the sharer.
    Ended,
}

impl WatchState {
    /// Whether the session is gone in this state.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            WatchState::Rejected(_) | WatchState::Failed(_) | WatchState::Ended
        )
    }
}

/// UI-facing events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum P2pEvent {
    /// A stream we watch changed state. `peer` is always the origin (whose
    /// stream it is); `via` the relay it comes through, if any.
    Watch {
        peer: u32,
        kind: StreamKind,
        state: WatchState,
        via: Option<u32>,
    },
    /// The number of P2P viewers we serve directly changed.
    Viewers { count: usize },
    /// Watch requests waiting for the user to allow direct connections
    /// changed: (viewer session, kind), oldest first. Empty when none wait.
    ConsentRequests { requests: Vec<(u32, StreamKind)> },
    /// The viewers we relay `origin`'s `kind` to changed (empty: none).
    Relaying {
        origin: u32,
        kind: StreamKind,
        to: Vec<u32>,
    },
    /// Viewers of our streams reached through relays (origin side).
    RelayedViewers { count: usize },
}

/// Something the caller must do.
#[derive(Clone, Debug, PartialEq)]
pub enum P2pOutput {
    /// Send `signal` to Mumble session `to` (via the plugin, with the
    /// signal's default reliability).
    Send { to: u32, signal: Signal },
    /// Send `signal` unreliably (soft state that is refreshed anyway, such
    /// as relay `Status`), not rate-limited.
    Unreliable { to: u32, signal: Signal },
    /// An unsolicited reply (`Reject`, or `Bye` for a session we do not
    /// know) to a message from `to`. Anyone on the server can trigger these,
    /// so the caller must send them unreliably and rate-limit them: a sender
    /// that never ACKs would otherwise make every reply cost several
    /// retransmissions and push our pacer into back-off.
    Reply { to: u32, signal: Signal },
    /// A relay answer (`Redirect`, `RelayReject`, or the `Reject` of a full
    /// relay-aware origin): unreliable and rate-limited like a
    /// [`P2pOutput::Reply`], but in a separate bucket so these cannot starve
    /// the plain replies (and vice versa).
    RelayReply { to: u32, signal: Signal },
    /// The `Reject` ending a watch request we held for consent. Send it
    /// unreliably like a [`P2pOutput::Reply`], but not rate-limited: it
    /// answers a real request from a channel member, there are at most
    /// `MAX_HELD` of them at once, and a dropped one would leave that
    /// viewer waiting for its own timeout.
    HeldReply { to: u32, signal: Signal },
    /// Show in the UI.
    Event(P2pEvent),
}

/// Tunables.
#[derive(Clone, Debug)]
pub struct P2pConfig {
    /// Max simultaneous viewers we serve directly (all kinds together).
    pub max_viewers: usize,
    /// Time from `Watch` until the connection must be up.
    pub negotiation_timeout: Duration,
    /// Whether offers and answers may be created (see [`DirectPolicy`]).
    pub policy: DirectPolicy,
    /// How long a watch request waits for consent before it is rejected.
    /// Shorter than the viewer's negotiation timeout, so the viewer still
    /// has time to connect when the user agrees late.
    pub consent_timeout: Duration,
    /// After the user declined, watch requests from the same viewers are
    /// rejected without asking for this long.
    pub decline_quiet: Duration,
    /// Speak the relay protocol (be relayed, redirect as origin, and relay
    /// if `relay_capacity > 0`). Off: behave exactly like an old app.
    pub relay: bool,
    /// How many viewers we relay to at most (all streams together; 0 = we
    /// do not relay). Limited to 1 while we share a stream of our own.
    pub relay_capacity: usize,
    /// Deepest tree position (direct viewers are depth 1).
    pub max_depth: u8,
    /// Negotiation timeout of relay sessions.
    pub relay_timeout: Duration,
    /// A request without any answer this long is repeated (or probed).
    pub probe_after: Duration,
    /// `Status` refresh period (soft state at the origin).
    pub status_refresh: Duration,
    /// `Status` changes are coalesced to at most one per this period.
    pub status_min_interval: Duration,
    /// A relay whose upstream delivered no frame this long re-parents.
    pub stall_timeout: Duration,
    /// Re-requests after a relay failure wait a random time up to this.
    pub reroute_jitter: Duration,
}

impl Default for P2pConfig {
    fn default() -> Self {
        Self {
            max_viewers: 4,
            negotiation_timeout: Duration::from_secs(45),
            policy: DirectPolicy::Ask,
            consent_timeout: Duration::from_secs(30),
            decline_quiet: Duration::from_secs(120),
            relay: false,
            relay_capacity: 0,
            max_depth: MAX_DEPTH,
            relay_timeout: Duration::from_secs(20),
            probe_after: Duration::from_secs(8),
            status_refresh: Duration::from_secs(45),
            status_min_interval: Duration::from_secs(2),
            stall_timeout: Duration::from_secs(30),
            reroute_jitter: Duration::from_millis(1500),
        }
    }
}

/// A channel member as the manager needs it (from the plugin's roster).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RosterPeer {
    pub session: u32,
    /// Certificate hash (relay support is remembered per hash).
    pub hash: String,
    /// The member's companion app is connected.
    pub app: bool,
    pub screen: bool,
    pub camera: bool,
}

impl RosterPeer {
    fn shares(&self, kind: StreamKind) -> bool {
        match kind {
            StreamKind::Screen => self.screen,
            StreamKind::Camera => self.camera,
        }
    }
}

/// A watch request held until the user allows direct connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldWatch {
    peer: u32,
    sid: Sid,
    kind: StreamKind,
    deadline: Instant,
}

/// Message used when an offer or answer would be needed without consent.
const NOT_ALLOWED: &str = "direct connections are not allowed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    // Viewer phases.
    AwaitOffer,
    Answering,
    AnswerSent,
    // Sharer phases.
    Offering,
    OfferSent,
    AnswerApplied,
}

#[derive(Debug)]
struct Session {
    kind: StreamKind,
    phase: Phase,
    /// The backend reported the transport as connected. This can happen on
    /// the viewer before its answer was even sent (ICE/DTLS complete as soon
    /// as both sides have candidates), so it is tracked apart from `phase`.
    transport_up: bool,
    /// Negotiation deadline; `None` once established.
    deadline: Option<Instant>,
    /// Viewer: the origin of the stream (`Some` always; differs from the
    /// peer when relayed). Sharer: `None` for our own stream, `Some(o)` when
    /// we relay `o`'s stream.
    origin: Option<u32>,
    /// Sharer: relay capacity the viewer advertised (SDP attribute).
    peer_cap: Option<u8>,
    /// Sharer relay sessions: what the child reported in its `Status`.
    child: Option<ChildView>,
}

impl Session {
    fn new(kind: StreamKind, phase: Phase, deadline: Instant, origin: Option<u32>) -> Self {
        Self {
            kind,
            phase,
            transport_up: false,
            deadline: Some(deadline),
            origin,
            peer_cap: None,
            child: None,
        }
    }

    /// Fully negotiated and connected.
    fn established(&self) -> bool {
        self.transport_up && matches!(self.phase, Phase::AnswerSent | Phase::AnswerApplied)
    }

    fn is_local_share(&self, key: &SessionKey) -> bool {
        key.role == Role::Sharer && self.origin.is_none()
    }

    fn is_relay_share(&self, key: &SessionKey) -> bool {
        key.role == Role::Sharer && self.origin.is_some()
    }
}

/// What the current request of a watch was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Req {
    /// `Signal::Watch` to the origin.
    Plain,
    /// `RelayMsg::Watch` to the origin.
    Relay,
    /// `RelayMsg::RelayWatch` to a relay.
    Ask,
}

/// A blind relay probe in flight (see the design, §3.3 step 3).
#[derive(Clone, Copy, Debug)]
struct Probe {
    deadline: Instant,
    /// The reject the probe followed; shown when the probe fails.
    reject: Option<RejectReason>,
}

/// A stream the user wants to watch, keyed by (origin, kind).
#[derive(Debug)]
struct WatchIntent {
    /// Current viewer session: (peer, sid). `None` while waiting to
    /// re-request.
    cur: Option<(u32, Sid)>,
    req: Req,
    /// Ancestry once connected: origin … our parent.
    path: Vec<u32>,
    depth: u8,
    /// Depth announced by a relay's offer (before its `Path` arrives).
    depth_hint: Option<u8>,
    avoid: Vec<u32>,
    budget: RetryBudget,
    reroute_at: Option<Instant>,
    /// Lost a relay (or our upstream) and asking again.
    rerouting: bool,
    /// Repeat / probe the request if nothing answered by then.
    nudge_at: Option<Instant>,
    probe: Option<Probe>,
    connected_at: Option<Instant>,
    /// When the current request was sent: frames from before came from an
    /// earlier upstream.
    requested_at: Option<Instant>,
    /// The watch was connected at least once (a refusal before that is not
    /// shown as re-routing).
    was_connected: bool,
    status_dirty: bool,
    status_sent: Option<Instant>,
}

impl WatchIntent {
    fn new() -> Self {
        Self {
            cur: None,
            req: Req::Plain,
            path: Vec::new(),
            depth: 0,
            depth_hint: None,
            avoid: Vec::new(),
            budget: RetryBudget::default(),
            reroute_at: None,
            rerouting: false,
            nudge_at: None,
            probe: None,
            connected_at: None,
            requested_at: None,
            was_connected: false,
            status_dirty: false,
            status_sent: None,
        }
    }

    fn via(&self, origin: u32) -> Option<u32> {
        self.cur.map(|(p, _)| p).filter(|p| *p != origin)
    }
}

/// What we know about a peer's relay support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Speaks {
    Relay(u8),
    Legacy,
}

/// The P2P state machine. See the module docs.
pub struct P2pManager<B: PeerBackend> {
    backend: B,
    cfg: P2pConfig,
    sharing_screen: bool,
    sharing_camera: bool,
    sessions: HashMap<SessionKey, Session>,
    /// Streams we watch, by (origin, kind).
    watches: HashMap<(u32, StreamKind), WatchIntent>,
    /// Watch requests waiting for consent, oldest first.
    held: Vec<HeldWatch>,
    /// Viewers whose held requests the user declined: rejected without
    /// asking until then.
    declined: HashMap<u32, Instant>,
    out: VecDeque<P2pOutput>,
    rng: u64,
    last_viewer_count: usize,
    last_relayed: usize,
    /// Latest time passed in by the caller (for calls without one).
    last_now: Instant,
    local_session: Option<u32>,
    /// Channel members (`None` until the caller provides a roster).
    roster: Option<HashMap<u32, RosterPeer>>,
    /// Relay support per peer (absent = unknown).
    speaks: HashMap<u32, Speaks>,
    /// Certificate hashes known to speak relay (kept for the whole run).
    relay_hashes: HashSet<String>,
    /// Last blind probe per origin.
    probed: HashMap<u32, Instant>,
    /// Origin side: the relay tree of each of our streams.
    trees: HashMap<StreamKind, RelayTree>,
    /// Origin side: redirects given, repeated for duplicate requests.
    answered: HashMap<(u32, Sid), (Signal, Instant)>,
    /// Last `Relaying` list sent per stream.
    relaying_sent: HashMap<(u32, StreamKind), Vec<u32>>,
    /// Tearing down without signalling ([`Self::reset`]).
    silent: bool,
}

impl<B: PeerBackend> P2pManager<B> {
    /// Create a manager. `seed` seeds sid generation (use something random in
    /// production; any value in tests).
    pub fn new(backend: B, cfg: P2pConfig, seed: u64) -> Self {
        Self {
            backend,
            cfg,
            sharing_screen: false,
            sharing_camera: false,
            sessions: HashMap::new(),
            watches: HashMap::new(),
            held: Vec::new(),
            declined: HashMap::new(),
            out: VecDeque::new(),
            rng: seed ^ 0x9E37_79B9_7F4A_7C15,
            last_viewer_count: 0,
            last_relayed: 0,
            last_now: Instant::now(),
            local_session: None,
            roster: None,
            speaks: HashMap::new(),
            relay_hashes: HashSet::new(),
            probed: HashMap::new(),
            trees: HashMap::new(),
            answered: HashMap::new(),
            relaying_sent: HashMap::new(),
            silent: false,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Change the viewer cap (applies to new `Watch` requests).
    pub fn set_max_viewers(&mut self, n: usize) {
        self.cfg.max_viewers = n.max(1);
    }

    /// Our own Mumble session (used in relay messages; optional).
    pub fn set_local_session(&mut self, session: Option<u32>) {
        self.local_session = session;
    }

    /// Change how many viewers we relay to (0 = off). Lowering it ends the
    /// surplus relay sessions with `Bye`.
    pub fn set_relay_capacity(&mut self, capacity: usize) {
        self.cfg.relay_capacity = capacity.min(usize::from(RELAY_CAPACITY_LIMIT));
        self.shed_relays();
    }

    /// End relay sessions above our effective capacity (established ones
    /// are kept first).
    fn shed_relays(&mut self) {
        let cap = self.effective_cap();
        let mut relays: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(k, s)| s.is_relay_share(k))
            .map(|(k, _)| *k)
            .collect();
        // Keep the established ones first.
        relays.sort_by_key(|k| {
            (
                !self.sessions.get(k).is_some_and(|s| s.established()),
                k.sid,
            )
        });
        for k in relays.into_iter().skip(cap) {
            tracing::info!(key = ?k, "p2p: relay capacity lowered; ending relay session");
            self.end_final(k, true, WatchState::Ended);
        }
        self.mark_all_status_dirty();
    }

    /// Current consent policy.
    pub fn policy(&self) -> DirectPolicy {
        self.cfg.policy
    }

    /// Change the consent policy. Allowing serves the held watch requests
    /// that still can be served; refusing rejects them.
    pub fn set_policy(&mut self, policy: DirectPolicy, now: Instant) {
        self.tick(now);
        self.cfg.policy = policy;
        if policy == DirectPolicy::Allowed {
            // The user changed their mind about earlier declines too.
            self.declined.clear();
        }
        if policy == DirectPolicy::Ask || self.held.is_empty() {
            return;
        }
        let held = std::mem::take(&mut self.held);
        for h in held {
            if !self.sharing(h.kind) {
                self.reject_held(h, RejectReason::NotSharing);
            } else if policy == DirectPolicy::Allowed {
                self.serve(h.peer, h.sid, h.kind, now);
            } else {
                self.reject_held(h, RejectReason::Other);
            }
        }
        self.consent_changed();
    }

    /// The user declined direct connections for now: reject every held
    /// watch request (the policy stays as it is), and turn the same viewers
    /// away without asking for [`P2pConfig::decline_quiet`].
    pub fn decline_held(&mut self, now: Instant) {
        self.tick(now);
        if self.held.is_empty() {
            return;
        }
        let until = now + self.cfg.decline_quiet;
        for h in std::mem::take(&mut self.held) {
            tracing::info!(peer = h.peer, sid = h.sid, "p2p: held watch declined");
            self.declined.insert(h.peer, until);
            self.reject_held(h, RejectReason::Other);
        }
        self.consent_changed();
    }

    /// Watch requests waiting for consent: (viewer session, kind).
    pub fn held_requests(&self) -> Vec<(u32, StreamKind)> {
        self.held.iter().map(|h| (h.peer, h.kind)).collect()
    }

    /// Next output to act on.
    pub fn poll_output(&mut self) -> Option<P2pOutput> {
        self.out.pop_front()
    }

    /// Number of viewers we currently serve our own streams to directly
    /// (negotiating or connected).
    pub fn viewer_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|(k, s)| s.is_local_share(k))
            .count()
    }

    /// Number of viewers we relay other people's streams to.
    pub fn relay_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|(k, s)| s.is_relay_share(k))
            .count()
    }

    /// Whether we are watching (or trying to watch) `origin`'s `kind`.
    pub fn is_watching(&self, origin: u32, kind: StreamKind) -> bool {
        self.watches.contains_key(&(origin, kind))
    }

    /// The relay we watch `origin`'s `kind` through, if any.
    pub fn watch_via(&self, origin: u32, kind: StreamKind) -> Option<u32> {
        self.watches
            .get(&(origin, kind))
            .and_then(|w| w.via(origin))
    }

    /// Streams we watch or try to watch: (origin, kind).
    pub fn watching(&self) -> Vec<(u32, StreamKind)> {
        self.watches.keys().copied().collect()
    }

    fn sharing(&self, kind: StreamKind) -> bool {
        match kind {
            StreamKind::Screen => self.sharing_screen,
            StreamKind::Camera => self.sharing_camera,
        }
    }

    fn tick(&mut self, now: Instant) {
        if now > self.last_now {
            self.last_now = now;
        }
    }

    /// The current time for calls that do not pass one.
    fn clock(&self) -> Instant {
        self.last_now.max(Instant::now())
    }

    fn next_rand(&mut self) -> u64 {
        // splitmix64
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_sid(&mut self) -> Sid {
        loop {
            let z = self.next_rand();
            // Sid 0 carries relay tunnel messages: never a session.
            if z != rp::RELAY_SID && !self.sessions.keys().any(|k| k.sid == z) {
                return z;
            }
        }
    }

    /// The current viewer session of the watch of (`origin`, `kind`).
    fn find_viewer(&self, origin: u32, kind: StreamKind) -> Option<SessionKey> {
        let (peer, sid) = self.watches.get(&(origin, kind))?.cur?;
        let key = SessionKey {
            peer,
            sid,
            role: Role::Viewer,
        };
        self.sessions.contains_key(&key).then_some(key)
    }

    fn send(&mut self, to: u32, signal: Signal) {
        self.out.push_back(P2pOutput::Send { to, signal });
    }

    fn reply(&mut self, to: u32, signal: Signal) {
        self.out.push_back(P2pOutput::Reply { to, signal });
    }

    fn reject(&mut self, to: u32, sid: Sid, reason: RejectReason) {
        self.reply(to, Signal::Reject { sid, reason });
    }

    /// Send a relay message through the tunnel with its reliability.
    fn send_relay(&mut self, to: u32, msg: RelayMsg) {
        let signal = rp::encode_tunnel(&msg);
        if msg.reliable() {
            self.out.push_back(P2pOutput::Send { to, signal });
        } else {
            self.out.push_back(P2pOutput::Unreliable { to, signal });
        }
    }

    fn relay_reply(&mut self, to: u32, signal: Signal) {
        self.out.push_back(P2pOutput::RelayReply { to, signal });
    }

    /// End a request we held for consent (see [`P2pOutput::HeldReply`]).
    fn reject_held(&mut self, h: HeldWatch, reason: RejectReason) {
        self.out.push_back(P2pOutput::HeldReply {
            to: h.peer,
            signal: Signal::Reject { sid: h.sid, reason },
        });
    }

    fn consent_changed(&mut self) {
        let requests = self.held_requests();
        self.out
            .push_back(P2pOutput::Event(P2pEvent::ConsentRequests { requests }));
    }

    /// Remove held requests matching `f`; returns them.
    fn take_held(&mut self, f: impl Fn(&HeldWatch) -> bool) -> Vec<HeldWatch> {
        let (gone, keep) = std::mem::take(&mut self.held).into_iter().partition(f);
        self.held = keep;
        gone
    }

    fn watch_event(&mut self, origin: u32, kind: StreamKind, state: WatchState, via: Option<u32>) {
        self.out.push_back(P2pOutput::Event(P2pEvent::Watch {
            peer: origin,
            kind,
            state,
            via,
        }));
    }

    fn viewers_changed(&mut self) {
        let n = self.viewer_count();
        if n != self.last_viewer_count {
            self.last_viewer_count = n;
            self.out
                .push_back(P2pOutput::Event(P2pEvent::Viewers { count: n }));
        }
    }

    // ------------------------------------------------------ relay knowledge

    /// Whether `peer` speaks the relay protocol: `Some(true)`, `Some(false)`
    /// (legacy) or `None` (unknown).
    fn speaks_relay(&self, peer: u32) -> Option<bool> {
        match self.speaks.get(&peer) {
            Some(Speaks::Relay(_)) => Some(true),
            Some(Speaks::Legacy) => Some(false),
            None => self
                .roster
                .as_ref()
                .and_then(|r| r.get(&peer))
                .filter(|p| !p.hash.is_empty() && self.relay_hashes.contains(&p.hash))
                .map(|_| true),
        }
    }

    fn mark_relay(&mut self, peer: u32, cap: Option<u8>) {
        let old = match self.speaks.get(&peer) {
            Some(Speaks::Relay(c)) => *c,
            _ => 0,
        };
        self.speaks.insert(peer, Speaks::Relay(cap.unwrap_or(old)));
        if let Some(h) = self
            .roster
            .as_ref()
            .and_then(|r| r.get(&peer))
            .map(|p| p.hash.clone())
            .filter(|h| !h.is_empty())
        {
            self.relay_hashes.insert(h);
        }
    }

    fn mark_legacy(&mut self, peer: u32) {
        tracing::debug!(peer, "p2p: peer does not speak relay");
        self.speaks.insert(peer, Speaks::Legacy);
        if let Some(h) = self
            .roster
            .as_ref()
            .and_then(|r| r.get(&peer))
            .map(|p| p.hash.clone())
        {
            self.relay_hashes.remove(&h);
        }
    }

    /// Whether `peer` is a channel member (always true without a roster).
    fn is_member(&self, peer: u32) -> bool {
        self.roster.as_ref().is_none_or(|r| r.contains_key(&peer))
    }

    /// Whether `origin` is present and shares `kind` (true without a roster).
    fn origin_shares(&self, origin: u32, kind: StreamKind) -> bool {
        self.roster
            .as_ref()
            .is_none_or(|r| r.get(&origin).is_some_and(|p| p.shares(kind)))
    }

    /// The relay capacity we offer (0 = not relaying).
    fn effective_cap(&self) -> usize {
        if !self.cfg.relay || self.cfg.policy != DirectPolicy::Allowed {
            return 0;
        }
        let c = self
            .cfg
            .relay_capacity
            .min(usize::from(RELAY_CAPACITY_LIMIT));
        if self.sharing_screen || self.sharing_camera {
            c.min(1)
        } else {
            c
        }
    }

    /// Relay sessions of `origin`'s `kind`.
    fn relay_children(&self, origin: u32, kind: StreamKind) -> Vec<SessionKey> {
        let mut v: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(k, s)| s.is_relay_share(k) && s.origin == Some(origin) && s.kind == kind)
            .map(|(k, _)| *k)
            .collect();
        v.sort_by_key(|k| (k.peer, k.sid));
        v
    }

    fn serving(&self, origin: u32, kind: StreamKind) -> u8 {
        self.relay_children(origin, kind).len().min(255) as u8
    }

    fn subtree_height(&self, origin: u32, kind: StreamKind) -> u8 {
        let kids = self.relay_children(origin, kind);
        if kids.is_empty() {
            return 0;
        }
        kids.iter()
            .filter_map(|k| self.sessions.get(k).and_then(|s| s.child))
            .map(|c| c.height)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .min(MAX_DEPTH + 1)
    }

    /// Slots we offer for one stream: min(capacity, its children + free
    /// global slots).
    fn stream_cap(&self, origin: u32, kind: StreamKind) -> u8 {
        let eff = self.effective_cap();
        let free = eff.saturating_sub(self.relay_count());
        let c = usize::from(self.serving(origin, kind)) + free;
        c.min(eff) as u8
    }

    /// Our upstream for (`origin`, `kind`) is established and frames came.
    fn upstream_ready(&self, origin: u32, kind: StreamKind) -> Option<bool> {
        let w = self.watches.get(&(origin, kind))?;
        let up = self
            .find_viewer(origin, kind)
            .and_then(|k| self.sessions.get(&k))
            .is_some_and(|s| s.established());
        // A frame of the current upstream (not one left from before a
        // re-route).
        let fresh = match (self.backend.last_frame(origin, kind), w.requested_at) {
            (Some(f), Some(r)) => f >= r,
            (Some(_), None) => true,
            (None, _) => false,
        };
        Some(up && fresh)
    }

    fn mark_status_dirty(&mut self, origin: u32, kind: StreamKind) {
        if let Some(w) = self.watches.get_mut(&(origin, kind)) {
            w.status_dirty = true;
        }
    }

    fn mark_all_status_dirty(&mut self) {
        for w in self.watches.values_mut() {
            w.status_dirty = true;
        }
    }

    fn relaying_changed(&mut self, origin: u32, kind: StreamKind) {
        let to: Vec<u32> = self
            .relay_children(origin, kind)
            .iter()
            .map(|k| k.peer)
            .collect();
        let old = self.relaying_sent.get(&(origin, kind));
        if old.map(|v| v.as_slice()).unwrap_or(&[]) != to.as_slice() {
            if to.is_empty() {
                self.relaying_sent.remove(&(origin, kind));
            } else {
                self.relaying_sent.insert((origin, kind), to.clone());
            }
            self.out
                .push_back(P2pOutput::Event(P2pEvent::Relaying { origin, kind, to }));
        }
        self.mark_status_dirty(origin, kind);
    }

    /// Bring the origin trees up to date with our direct sessions.
    fn sync_trees(&mut self) {
        let now = self.clock();
        for kind in [StreamKind::Screen, StreamKind::Camera] {
            let direct: Vec<(u32, bool, Option<u8>)> = self
                .sessions
                .iter()
                .filter(|(k, s)| s.is_local_share(k) && s.kind == kind)
                .map(|(k, s)| (k.peer, s.established(), s.peer_cap))
                .collect();
            if direct.is_empty() && self.trees.get(&kind).is_none_or(|t| t.is_empty()) {
                continue;
            }
            self.trees
                .entry(kind)
                .or_default()
                .sync_direct(&direct, now);
        }
        self.relayed_changed();
    }

    fn relayed_changed(&mut self) {
        let n: usize = self.trees.values().map(|t| t.relayed_count()).sum();
        if n != self.last_relayed {
            self.last_relayed = n;
            self.out
                .push_back(P2pOutput::Event(P2pEvent::RelayedViewers { count: n }));
        }
    }

    // ------------------------------------------------------------- ending

    /// Remove a session, close its peer connection and handle the
    /// consequences. `bye` sends `Bye{sid}` to the peer first. A viewer
    /// session that belonged to a watch may re-route (relays only) instead
    /// of ending the watch.
    fn end(&mut self, key: SessionKey, bye: bool, state: WatchState) {
        self.end_with(key, bye, state, true);
    }

    /// Like [`Self::end`], but a watch ends for good.
    fn end_final(&mut self, key: SessionKey, bye: bool, state: WatchState) {
        self.end_with(key, bye, state, false);
    }

    fn end_with(&mut self, key: SessionKey, bye: bool, state: WatchState, may_reroute: bool) {
        let Some(s) = self.sessions.remove(&key) else {
            return;
        };
        self.backend.close(key);
        if bye {
            self.send(key.peer, Signal::Bye { sid: key.sid });
        }
        match key.role {
            Role::Viewer => {
                let origin = s.origin.unwrap_or(key.peer);
                self.viewer_lost(key, origin, s.kind, state, may_reroute);
            }
            Role::Sharer => {
                if let Some(o) = s.origin {
                    self.relaying_changed(o, s.kind);
                } else {
                    self.viewers_changed();
                    self.sync_trees();
                }
            }
        }
    }

    /// The current session of a watch is gone.
    fn viewer_lost(
        &mut self,
        key: SessionKey,
        origin: u32,
        kind: StreamKind,
        state: WatchState,
        may_reroute: bool,
    ) {
        let Some(w) = self.watches.get_mut(&(origin, kind)) else {
            return;
        };
        if w.cur != Some((key.peer, key.sid)) {
            return; // an older session of this watch
        }
        w.cur = None;
        w.nudge_at = None;
        w.probe = None;
        w.connected_at = None;
        let relayed = key.peer != origin;
        let serving = self.serving(origin, kind) > 0;
        let reroute = may_reroute
            && !matches!(state, WatchState::Rejected(_))
            && self.cfg.relay
            && (relayed || serving);
        if reroute {
            let avoid = relayed.then_some(key.peer);
            self.schedule_reroute(origin, kind, avoid, state);
        } else {
            self.finish_watch(origin, kind, state);
        }
    }

    /// Ask the origin again after a short random delay (siblings of a
    /// failed relay must not all hit the origin at once).
    fn schedule_reroute(
        &mut self,
        origin: u32,
        kind: StreamKind,
        avoid: Option<u32>,
        terminal: WatchState,
    ) {
        let now = self.clock();
        if !self.origin_shares(origin, kind) {
            return self.finish_watch(origin, kind, WatchState::Ended);
        }
        let jitter_ms = self.cfg.reroute_jitter.as_millis() as u64;
        let jitter = if jitter_ms == 0 {
            0
        } else {
            self.next_rand() % (jitter_ms + 1)
        };
        let Some(w) = self.watches.get_mut(&(origin, kind)) else {
            return;
        };
        if !w.budget.take(now) {
            tracing::info!(origin, kind = kind.as_str(), "p2p: re-request budget spent");
            let state = match terminal {
                WatchState::Ended => WatchState::Rejected(RejectReason::TooManyViewers),
                s => s,
            };
            return self.finish_watch(origin, kind, state);
        }
        if let Some(a) = avoid
            && !w.avoid.contains(&a)
        {
            w.avoid.push(a);
            if w.avoid.len() > MAX_LIST {
                w.avoid.remove(0);
            }
        }
        w.rerouting = true;
        // Later attempts back off: a sibling that took the free slot needs
        // a moment to connect before it can relay to us.
        // 0, 1×, 3× REROUTE_BACKOFF: room for a slow server, where the
        // sibling's offer and answer take several seconds.
        let n = w.budget.used().saturating_sub(1) as u32;
        let backoff = REROUTE_BACKOFF * (n * (n + 1) / 2);
        w.reroute_at = Some(now + backoff + Duration::from_millis(jitter));
        tracing::info!(origin, kind = kind.as_str(), jitter, "p2p: rerouting");
        // Never connected yet (a first relay refused): still requesting.
        let shown = if w.was_connected {
            WatchState::Rerouting
        } else {
            WatchState::Requesting
        };
        self.watch_event(origin, kind, shown, None);
    }

    /// End a watch for good: its relay children get `Bye`, its hub goes,
    /// and the origin learns we left its tree.
    fn finish_watch(&mut self, origin: u32, kind: StreamKind, state: WatchState) {
        let Some(w) = self.watches.remove(&(origin, kind)) else {
            return;
        };
        // A relayed (or re-routing) watch is in the origin's tree, or holds
        // a reservation there, kept by our `Status`: say we are gone instead
        // of letting it linger until it expires. Direct watches are kept by
        // the origin's own session and need no message.
        let not_direct = w.cur.is_none_or(|(p, _)| p != origin);
        if !self.silent
            && not_direct
            && self.cfg.relay
            && self.speaks_relay(origin) == Some(true)
            && self.origin_shares(origin, kind)
            && self.is_member(origin)
        {
            let msg = RelayMsg::Status {
                origin,
                kind,
                parent: None,
                depth: 0,
                children: 0,
                cap: 0,
                height: 0,
                up: false,
            };
            self.send_relay(origin, msg);
        }
        if let Some((peer, sid)) = w.cur {
            let key = SessionKey {
                peer,
                sid,
                role: Role::Viewer,
            };
            if self.sessions.remove(&key).is_some() {
                self.backend.close(key);
            }
        }
        for k in self.relay_children(origin, kind) {
            self.end_final(k, true, WatchState::Ended);
        }
        self.backend.drop_relay_hub(origin, kind);
        self.watch_event(origin, kind, state, None);
    }

    // ------------------------------------------------------------ watching

    /// Start watching `origin`'s `kind`. Returns the sid (existing one if we
    /// already watch it).
    pub fn watch(&mut self, origin: u32, kind: StreamKind, now: Instant) -> Sid {
        self.tick(now);
        if let Some(w) = self.watches.get(&(origin, kind)) {
            return w.cur.map(|c| c.1).unwrap_or(rp::RELAY_SID);
        }
        self.watches.insert((origin, kind), WatchIntent::new());
        self.request(origin, kind, now)
    }

    /// Send a (new) request for a watch to its origin.
    fn request(&mut self, origin: u32, kind: StreamKind, now: Instant) -> Sid {
        let sid = self.next_sid();
        let key = SessionKey {
            peer: origin,
            sid,
            role: Role::Viewer,
        };
        self.sessions.insert(
            key,
            Session::new(
                kind,
                Phase::AwaitOffer,
                now + self.cfg.negotiation_timeout,
                Some(origin),
            ),
        );
        let relay = self.cfg.relay && self.speaks_relay(origin) == Some(true);
        let serving = self.serving(origin, kind);
        let height = self.subtree_height(origin, kind);
        let cap = self.effective_cap() as u8;
        let probe_after = self.cfg.probe_after;
        let relay_on = self.cfg.relay;
        let Some(w) = self.watches.get_mut(&(origin, kind)) else {
            return sid;
        };
        w.cur = Some((origin, sid));
        w.requested_at = Some(now);
        w.req = if relay { Req::Relay } else { Req::Plain };
        w.reroute_at = None;
        w.nudge_at = relay_on.then_some(now + probe_after);
        w.probe = None;
        w.depth_hint = None;
        let avoid = w.avoid.clone();
        let state = if w.rerouting {
            WatchState::Rerouting
        } else {
            WatchState::Requesting
        };
        tracing::info!(origin, sid, kind = kind.as_str(), relay, "p2p: watch");
        if relay {
            self.send_relay(
                origin,
                RelayMsg::Watch {
                    sid,
                    kind,
                    cap,
                    serving,
                    height,
                    avoid,
                },
            );
        } else {
            self.send(origin, Signal::Watch { sid, kind });
        }
        if state == WatchState::Requesting {
            self.watch_event(origin, kind, state, None);
        }
        sid
    }

    /// Stop watching `origin`'s `kind`.
    pub fn unwatch(&mut self, origin: u32, kind: StreamKind) {
        let Some(w) = self.watches.get(&(origin, kind)) else {
            return;
        };
        if let Some((peer, sid)) = w.cur {
            tracing::info!(origin, peer, sid, "p2p: unwatch");
            self.send(peer, Signal::Unwatch { sid });
        }
        self.finish_watch(origin, kind, WatchState::Ended);
    }

    /// We started or stopped publishing `kind`. Stopping ends every session
    /// sending our own `kind` with `Bye` (relay sessions stay).
    pub fn set_sharing(&mut self, kind: StreamKind, on: bool) {
        match kind {
            StreamKind::Screen => self.sharing_screen = on,
            StreamKind::Camera => self.sharing_camera = on,
        }
        if !on {
            let keys: Vec<SessionKey> = self
                .sessions
                .iter()
                .filter(|(k, s)| s.is_local_share(k) && s.kind == kind)
                .map(|(k, _)| *k)
                .collect();
            for k in keys {
                self.end(k, true, WatchState::Ended);
            }
            self.trees.remove(&kind);
            self.relayed_changed();
            let held = self.take_held(|h| h.kind == kind);
            if !held.is_empty() {
                for h in held {
                    self.reject_held(h, RejectReason::NotSharing);
                }
                self.consent_changed();
            }
        }
        // Our capacity depends on whether we share (1 while sharing). Relay
        // sessions already running are kept (not cut off mid-stream); no new
        // ones are accepted above the lower capacity.
        self.mark_all_status_dirty();
    }

    /// Handle a P2P signal from Mumble session `from`. Non-P2P signals are
    /// ignored.
    pub fn on_signal(&mut self, from: u32, signal: &Signal, now: Instant) {
        self.tick(now);
        match signal {
            Signal::Watch { sid, kind } => self.on_watch(from, *sid, *kind, now),
            Signal::Offer { sid, kind, sdp } => self.on_offer(from, *sid, *kind, sdp),
            Signal::Answer { sid, sdp } if *sid == rp::RELAY_SID && self.cfg.relay => {
                // Tunnel: never answered (an old app answers it with a Bye).
                match rp::decode_tunnel(signal) {
                    Some(msg) => self.on_relay(from, msg, now),
                    None => tracing::debug!(from, len = sdp.len(), "p2p: bad tunnel message"),
                }
            }
            Signal::Answer { sid, sdp } => self.on_answer(from, *sid, sdp, now),
            Signal::Reject { sid, reason } => self.on_reject(from, *sid, *reason, now),
            Signal::Unwatch { sid } => {
                let key = SessionKey {
                    peer: from,
                    sid: *sid,
                    role: Role::Sharer,
                };
                self.end(key, false, WatchState::Ended);
                self.withdraw_held(from, *sid);
            }
            Signal::Bye { sid } if *sid == rp::RELAY_SID => {
                // An old app's answer to a tunnel message.
                self.mark_legacy(from);
                let failed: Vec<(u32, StreamKind)> = self
                    .watches
                    .iter()
                    .filter(|((o, _), w)| *o == from && w.probe.is_some())
                    .map(|(k, _)| *k)
                    .collect();
                for (o, kind) in failed {
                    self.probe_failed(o, kind);
                }
            }
            Signal::Bye { sid } => {
                self.withdraw_held(from, *sid);
                for role in [Role::Sharer, Role::Viewer] {
                    let key = SessionKey {
                        peer: from,
                        sid: *sid,
                        role,
                    };
                    self.end(key, false, WatchState::Ended);
                }
            }
            _ => {}
        }
    }

    /// The viewer gave up on a held request (`Unwatch` / `Bye`).
    fn withdraw_held(&mut self, from: u32, sid: Sid) {
        if !self
            .take_held(|h| h.peer == from && h.sid == sid)
            .is_empty()
        {
            tracing::info!(peer = from, sid, "p2p: held watch withdrawn");
            self.consent_changed();
        }
    }

    fn on_watch(&mut self, from: u32, sid: Sid, kind: StreamKind, now: Instant) {
        if sid == rp::RELAY_SID {
            // Reserved for the relay tunnel.
            self.reject(from, sid, RejectReason::Other);
            return;
        }
        let key = SessionKey {
            peer: from,
            sid,
            role: Role::Sharer,
        };
        if self.sessions.contains_key(&key)
            || self.held.iter().any(|h| h.peer == from && h.sid == sid)
        {
            // Duplicate delivery; already handling it.
            return;
        }
        if !self.sharing(kind) {
            self.reject(from, sid, RejectReason::NotSharing);
            return;
        }
        match self.cfg.policy {
            DirectPolicy::Allowed => self.serve(from, sid, kind, now),
            DirectPolicy::Ask => {
                self.declined.retain(|_, until| *until > now);
                if self.declined.contains_key(&from) {
                    tracing::info!(
                        peer = from,
                        sid,
                        "p2p: watch rejected without asking (declined a moment ago)"
                    );
                    self.reject(from, sid, RejectReason::Other);
                } else {
                    self.hold(from, sid, kind, now);
                }
            }
            DirectPolicy::Refuse => {
                tracing::warn!(
                    peer = from,
                    sid,
                    kind = kind.as_str(),
                    "p2p: watch refused: direct connections reveal our IP address and were \
                     not allowed (set p2p_consent = true in the config to allow them)"
                );
                self.reject(from, sid, RejectReason::Other);
            }
        }
    }

    /// Our own sessions of `kind` other than `from`'s (which a new request
    /// of `from` replaces).
    fn direct_others(&self, from: u32, kind: StreamKind) -> usize {
        self.sessions
            .iter()
            .filter(|(k, s)| s.is_local_share(k) && !(k.peer == from && s.kind == kind))
            .count()
    }

    /// `Reject{TooManyViewers}`: through the relay bucket when we speak
    /// relay (so a burst of watchers cannot starve the other replies).
    fn reject_full(&mut self, to: u32, sid: Sid) {
        let signal = Signal::Reject {
            sid,
            reason: RejectReason::TooManyViewers,
        };
        if self.cfg.relay {
            self.relay_reply(to, signal);
        } else {
            self.reply(to, signal);
        }
    }

    /// Hold a watch request until the user decides about direct connections.
    fn hold(&mut self, from: u32, sid: Sid, kind: StreamKind, now: Instant) {
        // No point asking when it could not be served anyway (a session of
        // the same viewer and kind would be replaced, so it does not count).
        if self.direct_others(from, kind) >= self.cfg.max_viewers {
            self.reject_full(from, sid);
            return;
        }
        // One request per viewer and kind: a new one replaces the old.
        self.held.retain(|h| !(h.peer == from && h.kind == kind));
        if self.held.len() >= MAX_HELD {
            tracing::info!(peer = from, sid, "p2p: too many held watch requests");
            self.reject(from, sid, RejectReason::Other);
            return;
        }
        tracing::info!(
            peer = from,
            sid,
            kind = kind.as_str(),
            "p2p: watch held until direct connections are allowed"
        );
        self.held.push(HeldWatch {
            peer: from,
            sid,
            kind,
            deadline: now + self.cfg.consent_timeout,
        });
        self.consent_changed();
    }

    /// Start serving a viewer: create the offer (needs consent).
    fn serve(&mut self, from: u32, sid: Sid, kind: StreamKind, now: Instant) {
        let key = SessionKey {
            peer: from,
            sid,
            role: Role::Sharer,
        };
        if self.cfg.policy != DirectPolicy::Allowed {
            // Callers only serve with consent; never create an offer without.
            tracing::warn!(peer = from, sid, "p2p: not serving: {NOT_ALLOWED}");
            self.reject(from, sid, RejectReason::Other);
            return;
        }
        // One session per viewer and stream: a new Watch replaces the old one
        // (the viewer restarted or lost state). Relay sessions to the same
        // viewer send another stream and stay.
        let stale: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(k, s)| s.is_local_share(k) && k.peer == from && s.kind == kind)
            .map(|(k, _)| *k)
            .collect();
        for k in stale {
            self.sessions.remove(&k);
            self.backend.close(k);
        }
        if self.viewer_count() >= self.cfg.max_viewers {
            tracing::info!(peer = from, sid, "p2p: too many viewers");
            self.reject_full(from, sid);
            self.viewers_changed();
            self.sync_trees();
            return;
        }
        tracing::info!(
            peer = from,
            sid,
            kind = kind.as_str(),
            "p2p: serving viewer"
        );
        let mut s = Session::new(
            kind,
            Phase::Offering,
            now + self.cfg.negotiation_timeout,
            None,
        );
        if let Some(Speaks::Relay(c)) = self.speaks.get(&from) {
            s.peer_cap = Some(*c);
        }
        self.sessions.insert(key, s);
        self.backend.create_offer(key, StreamRef::local(kind));
        self.viewers_changed();
        self.sync_trees();
    }

    fn on_offer(&mut self, from: u32, sid: Sid, kind: StreamKind, sdp: &str) {
        let key = SessionKey {
            peer: from,
            sid,
            role: Role::Viewer,
        };
        let Some(s) = self.sessions.get(&key) else {
            // We don't know this session (e.g. we unwatched); tell the sharer.
            self.reply(from, Signal::Bye { sid });
            return;
        };
        if s.phase != Phase::AwaitOffer {
            return; // duplicate
        }
        let origin = s.origin.unwrap_or(from);
        let s_kind = s.kind;
        let attr = if self.cfg.relay {
            rp::parse_sdp_relay_attr(sdp)
        } else {
            None
        };
        if let Some(a) = attr {
            self.mark_relay(from, Some(a.cap));
        }
        if let Some(w) = self.watches.get_mut(&(origin, s_kind)) {
            w.nudge_at = None;
            w.probe = None;
            if let Some(d) = attr.and_then(|a| a.depth) {
                w.depth_hint = Some(d);
            }
        }
        if s_kind != kind {
            tracing::warn!(peer = from, sid, "p2p: offer for wrong kind");
            self.end_final(
                key,
                true,
                WatchState::Failed("offer for wrong stream kind".into()),
            );
            return;
        }
        if self.cfg.policy != DirectPolicy::Allowed {
            // Applying the offer would start connectivity checks from our
            // addresses; the caller only watches with consent, so this is
            // a safety net.
            tracing::warn!(peer = from, sid, "p2p: offer refused: {NOT_ALLOWED}");
            self.end_final(key, true, WatchState::Failed(NOT_ALLOWED.into()));
            return;
        }
        if let Some(s) = self.sessions.get_mut(&key) {
            s.phase = Phase::Answering;
        }
        let sdp = if attr.is_some() {
            rp::strip_sdp_relay_attr(sdp)
        } else {
            sdp.to_string()
        };
        self.backend.create_answer(key, origin, kind, &sdp);
        let via = (from != origin).then_some(from);
        let rerouting = self
            .watches
            .get(&(origin, kind))
            .is_some_and(|w| w.rerouting);
        if !rerouting {
            self.watch_event(origin, kind, WatchState::Connecting, via);
        }
    }

    fn on_answer(&mut self, from: u32, sid: Sid, sdp: &str, now: Instant) {
        let key = SessionKey {
            peer: from,
            sid,
            role: Role::Sharer,
        };
        let Some(s) = self.sessions.get(&key) else {
            self.reply(from, Signal::Bye { sid });
            return;
        };
        if s.phase != Phase::OfferSent {
            return; // duplicate or out of order
        }
        let attr = if self.cfg.relay {
            rp::parse_sdp_relay_attr(sdp)
        } else {
            None
        };
        if let Some(a) = attr {
            self.mark_relay(from, Some(a.cap));
        }
        let sdp = if attr.is_some() {
            rp::strip_sdp_relay_attr(sdp)
        } else {
            sdp.to_string()
        };
        if let Some(s) = self.sessions.get_mut(&key) {
            s.phase = Phase::AnswerApplied;
            if let Some(a) = attr {
                s.peer_cap = Some(a.cap);
            }
        }
        self.backend.set_answer(key, &sdp);
        self.check_established(key, now);
    }

    fn on_reject(&mut self, from: u32, sid: Sid, reason: RejectReason, now: Instant) {
        let key = SessionKey {
            peer: from,
            sid,
            role: Role::Viewer,
        };
        let Some(s) = self.sessions.get(&key) else {
            return;
        };
        let origin = s.origin.unwrap_or(from);
        let kind = s.kind;
        tracing::info!(peer = from, sid, ?reason, "p2p: watch rejected");
        let speaks = self.speaks_relay(from);
        let may_probe = self
            .probed
            .get(&from)
            .is_none_or(|t| now.saturating_duration_since(*t) >= PROBE_INTERVAL);
        let (current, probing, req, rerouting) = match self.watches.get(&(origin, kind)) {
            Some(w) => (
                w.cur == Some((from, sid)) && from == origin,
                w.probe.is_some(),
                w.req,
                w.rerouting,
            ),
            None => (false, false, Req::Plain, false),
        };
        if current && probing {
            // Our probe reached a new origin: it speaks relay, and has
            // nobody to send us to.
            self.mark_relay(from, None);
        } else if current && self.cfg.relay && reason == RejectReason::TooManyViewers {
            // Retry at once relay-aware (known origin), or send one blind
            // probe (unknown origin); the session waits for the answer.
            let retry = speaks == Some(true) && req == Req::Plain;
            let probe = speaks.is_none() && may_probe;
            if retry || probe {
                if probe {
                    self.probed.insert(from, now);
                    tracing::info!(origin, sid, "p2p: probing origin for relays");
                }
                let msg = RelayMsg::Watch {
                    sid,
                    kind,
                    cap: self.effective_cap() as u8,
                    serving: self.serving(origin, kind),
                    height: self.subtree_height(origin, kind),
                    avoid: self
                        .watches
                        .get(&(origin, kind))
                        .map(|w| w.avoid.clone())
                        .unwrap_or_default(),
                };
                let probe_after = self.cfg.probe_after;
                if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                    w.req = Req::Relay;
                    w.nudge_at = None;
                    w.probe = probe.then_some(Probe {
                        deadline: now + probe_after,
                        reject: Some(reason),
                    });
                }
                self.send_relay(origin, msg);
                return;
            }
        }
        if current && rerouting && reason == RejectReason::NotSharing {
            // The origin stopped while we re-routed: just end.
            self.end_final(key, false, WatchState::Ended);
            return;
        }
        if current && rerouting && reason == RejectReason::TooManyViewers {
            // No place right now (siblings re-routing at the same time, a
            // stale tree): try again within the re-request budget.
            self.sessions.remove(&key);
            self.backend.close(key);
            if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                w.cur = None;
                w.nudge_at = None;
                w.probe = None;
            }
            self.schedule_reroute(origin, kind, None, WatchState::Rejected(reason));
            return;
        }
        self.end_final(key, false, WatchState::Rejected(reason));
    }

    /// The blind probe got no relay answer: the origin is an old app.
    fn probe_failed(&mut self, origin: u32, kind: StreamKind) {
        self.mark_legacy(origin);
        let Some(w) = self.watches.get_mut(&(origin, kind)) else {
            return;
        };
        let Some(p) = w.probe.take() else {
            return;
        };
        w.req = Req::Plain;
        if let Some(reason) = p.reject
            && let Some(key) = self.find_viewer(origin, kind)
        {
            self.end_final(key, false, WatchState::Rejected(reason));
        }
    }

    // --------------------------------------------------------------- relay

    /// A relay message from `from` (already checked to be a channel member
    /// by the caller).
    fn on_relay(&mut self, from: u32, msg: RelayMsg, now: Instant) {
        let cap = match &msg {
            RelayMsg::Watch { cap, .. }
            | RelayMsg::RelayWatch { cap, .. }
            | RelayMsg::Status { cap, .. } => Some(*cap),
            _ => None,
        };
        self.mark_relay(from, cap);
        match msg {
            RelayMsg::Watch {
                sid,
                kind,
                cap,
                serving,
                height,
                avoid,
            } => self.origin_on_watch(from, sid, kind, cap, serving, height, &avoid, now),
            RelayMsg::Redirect {
                sid,
                kind,
                via,
                depth,
                ..
            } => self.on_redirect(from, sid, kind, via, depth, now),
            RelayMsg::RelayWatch {
                sid,
                origin,
                kind,
                serving,
                height,
                ..
            } => self.relay_on_watch(from, sid, origin, kind, serving, height, now),
            RelayMsg::RelayReject { sid, reason } => {
                let key = SessionKey {
                    peer: from,
                    sid,
                    role: Role::Viewer,
                };
                let Some(s) = self.sessions.get(&key) else {
                    return;
                };
                if s.origin == Some(from) || s.phase != Phase::AwaitOffer {
                    return;
                }
                let (origin, kind) = (s.origin.unwrap_or(from), s.kind);
                let current = self
                    .watches
                    .get(&(origin, kind))
                    .is_some_and(|w| w.cur == Some((from, sid)));
                tracing::info!(relay = from, sid, ?reason, "p2p: relay refused");
                self.sessions.remove(&key);
                self.backend.close(key);
                if current {
                    if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                        w.cur = None;
                        w.nudge_at = None;
                        w.probe = None;
                    }
                    self.schedule_reroute(
                        origin,
                        kind,
                        Some(from),
                        WatchState::Rejected(RejectReason::TooManyViewers),
                    );
                }
            }
            RelayMsg::Status {
                origin,
                kind,
                parent,
                depth,
                children,
                cap,
                height,
                up,
            } => self.on_status(
                from, origin, kind, parent, depth, children, cap, height, up, now,
            ),
            RelayMsg::Path { origin, kind, path } => self.on_path(from, origin, kind, path),
        }
    }

    /// Origin: a relay-aware watch request.
    #[allow(clippy::too_many_arguments)]
    fn origin_on_watch(
        &mut self,
        from: u32,
        sid: Sid,
        kind: StreamKind,
        cap: u8,
        _serving: u8,
        height: u8,
        avoid: &[u32],
        now: Instant,
    ) {
        if sid == rp::RELAY_SID {
            self.reject(from, sid, RejectReason::Other);
            return;
        }
        let key = SessionKey {
            peer: from,
            sid,
            role: Role::Sharer,
        };
        if self.sessions.contains_key(&key)
            || self.held.iter().any(|h| h.peer == from && h.sid == sid)
        {
            return; // duplicate; already handling it
        }
        self.answered
            .retain(|_, (_, t)| now.saturating_duration_since(*t) < ANSWER_MEMORY);
        if let Some((signal, _)) = self.answered.get(&(from, sid)).cloned() {
            self.relay_reply(from, signal);
            return;
        }
        if !self.sharing(kind) {
            self.reject(from, sid, RejectReason::NotSharing);
            return;
        }
        self.sync_trees();
        let max_depth = self.cfg.max_depth;
        let candidate = self
            .trees
            .get(&kind)
            .and_then(|t| t.choose_parent(from, height, avoid, max_depth, now));
        let free = self
            .cfg
            .max_viewers
            .saturating_sub(self.direct_others(from, kind));
        // Keep the last direct slot for a viewer that can relay, when a
        // relay can take this one.
        let save_slot = cap == 0 && free <= 1 && candidate.is_some();
        if free > 0 && !save_slot {
            self.on_watch(from, sid, kind, now);
            return;
        }
        match candidate {
            Some((via, depth)) => {
                tracing::info!(peer = from, sid, via, depth, "p2p: redirecting viewer");
                let msg = RelayMsg::Redirect {
                    sid,
                    kind,
                    origin: self.local_session.unwrap_or(0),
                    via,
                    depth,
                };
                let signal = rp::encode_tunnel(&msg);
                self.trees.entry(kind).or_default().reserve(from, via, now);
                self.answered.insert((from, sid), (signal.clone(), now));
                self.relay_reply(from, signal);
            }
            None => {
                tracing::info!(peer = from, sid, "p2p: full and no relay available");
                self.reject_full(from, sid);
            }
        }
    }

    /// Viewer: an origin (or the relay we asked) sends us elsewhere.
    fn on_redirect(
        &mut self,
        from: u32,
        sid: Sid,
        kind: StreamKind,
        via: u32,
        depth: u8,
        now: Instant,
    ) {
        let key = SessionKey {
            peer: from,
            sid,
            role: Role::Viewer,
        };
        let Some(s) = self.sessions.get(&key) else {
            return;
        };
        if s.phase != Phase::AwaitOffer || s.kind != kind {
            return;
        }
        let origin = s.origin.unwrap_or(from);
        let Some(w) = self.watches.get(&(origin, kind)) else {
            return;
        };
        let legit = w.cur == Some((from, sid))
            && (from == origin && matches!(w.req, Req::Plain | Req::Relay)
                || from != origin && w.req == Req::Ask);
        if !legit
            || via == origin
            || via == from
            || Some(via) == self.local_session
            || !self.is_member(via)
            || self.speaks_relay(via) == Some(false)
        {
            tracing::debug!(from, sid, via, "p2p: redirect ignored");
            return;
        }
        // Nothing was negotiated with `from` for this sid.
        self.sessions.remove(&key);
        self.backend.close(key);
        let sid2 = self.next_sid();
        let key2 = SessionKey {
            peer: via,
            sid: sid2,
            role: Role::Viewer,
        };
        self.sessions.insert(
            key2,
            Session::new(
                kind,
                Phase::AwaitOffer,
                now + self.cfg.relay_timeout,
                Some(origin),
            ),
        );
        let cap = self.effective_cap() as u8;
        let serving = self.serving(origin, kind);
        let height = self.subtree_height(origin, kind);
        let Some(w) = self.watches.get_mut(&(origin, kind)) else {
            return;
        };
        w.cur = Some((via, sid2));
        w.req = Req::Ask;
        w.nudge_at = None;
        w.probe = None;
        w.depth_hint = Some(depth);
        let rerouting = w.rerouting;
        tracing::info!(
            origin,
            via,
            sid = sid2,
            depth,
            "p2p: watching through relay"
        );
        self.send_relay(
            via,
            RelayMsg::RelayWatch {
                sid: sid2,
                origin,
                kind,
                depth,
                cap,
                serving,
                height,
            },
        );
        if !rerouting {
            self.watch_event(origin, kind, WatchState::Requesting, Some(via));
        }
    }

    /// Relay: a viewer asks us for a stream we watch.
    #[allow(clippy::too_many_arguments)]
    fn relay_on_watch(
        &mut self,
        from: u32,
        sid: Sid,
        origin: u32,
        kind: StreamKind,
        serving: u8,
        height: u8,
        now: Instant,
    ) {
        if sid == rp::RELAY_SID {
            self.reject(from, sid, RejectReason::Other);
            return;
        }
        let key = SessionKey {
            peer: from,
            sid,
            role: Role::Sharer,
        };
        if self.sessions.contains_key(&key) {
            return; // duplicate
        }
        // A new request of the same viewer for the same stream replaces its
        // old session.
        let stale: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(k, s)| {
                s.is_relay_share(k) && k.peer == from && s.origin == Some(origin) && s.kind == kind
            })
            .map(|(k, _)| *k)
            .collect();
        for k in &stale {
            self.sessions.remove(k);
            self.backend.close(*k);
        }
        let children: Vec<ChildView> = self
            .relay_children(origin, kind)
            .iter()
            .filter_map(|k| self.sessions.get(k).and_then(|s| s.child))
            .collect();
        let (path, depth) = self
            .watches
            .get(&(origin, kind))
            .map(|w| (w.path.clone(), w.depth))
            .unwrap_or_default();
        let decision = crate::relay::accept_relay_watch(&RelayCheck {
            capacity: self.effective_cap(),
            used: self.relay_count(),
            allowed: self.cfg.policy == DirectPolicy::Allowed,
            upstream: self.upstream_ready(origin, kind),
            path: &path,
            depth,
            requester: from,
            requester_height: height,
            requester_serving: serving,
            children: &children,
            max_depth: self.cfg.max_depth,
        });
        match decision {
            RelayDecision::Accept => {
                tracing::info!(
                    peer = from,
                    sid,
                    origin,
                    kind = kind.as_str(),
                    "p2p: relaying"
                );
                let mut s = Session::new(
                    kind,
                    Phase::Offering,
                    now + self.cfg.relay_timeout,
                    Some(origin),
                );
                if let Some(Speaks::Relay(c)) = self.speaks.get(&from) {
                    s.peer_cap = Some(*c);
                }
                self.sessions.insert(key, s);
                self.backend
                    .create_offer(key, StreamRef::relayed(origin, kind));
            }
            RelayDecision::RedirectToChild { via, depth } => {
                tracing::info!(peer = from, sid, via, "p2p: full; redirecting to a child");
                let msg = RelayMsg::Redirect {
                    sid,
                    kind,
                    origin,
                    via,
                    depth,
                };
                self.relay_reply(from, rp::encode_tunnel(&msg));
            }
            RelayDecision::Refuse(reason) => {
                tracing::info!(peer = from, sid, ?reason, "p2p: relay request refused");
                let msg = RelayMsg::RelayReject { sid, reason };
                self.relay_reply(from, rp::encode_tunnel(&msg));
            }
        }
        if !stale.is_empty() || decision == RelayDecision::Accept {
            self.relaying_changed(origin, kind);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_status(
        &mut self,
        from: u32,
        origin: u32,
        kind: StreamKind,
        parent: Option<u32>,
        depth: u8,
        children: u8,
        cap: u8,
        height: u8,
        up: bool,
        now: Instant,
    ) {
        // As a parent: one of our relay children reports.
        let child_keys: Vec<SessionKey> = self
            .relay_children(origin, kind)
            .into_iter()
            .filter(|k| k.peer == from)
            .collect();
        let view = ChildView {
            id: from,
            cap,
            children,
            height,
            up,
        };
        let mut changed = false;
        for k in &child_keys {
            if let Some(s) = self.sessions.get_mut(k)
                && s.child != Some(view)
            {
                s.child = Some(view);
                changed = true;
            }
        }
        if changed {
            // What we report (children's capacity, height) may differ now.
            self.mark_status_dirty(origin, kind);
        }
        // As the origin: our tree. Without a known session of our own, a
        // Status about a stream we watch or relay is not about ours.
        let ours = match self.local_session {
            Some(me) => me == origin,
            None => child_keys.is_empty() && !self.watches.contains_key(&(origin, kind)),
        };
        if ours && self.sharing(kind) {
            let parent = parent.map(|p| {
                if Some(p) == self.local_session {
                    None
                } else {
                    Some(p)
                }
            });
            self.sync_trees();
            self.trees
                .entry(kind)
                .or_default()
                .on_status(from, parent, depth, children, cap, height, up, now);
            self.relayed_changed();
        }
    }

    /// Our parent tells us its ancestry.
    fn on_path(&mut self, from: u32, origin: u32, kind: StreamKind, mut path: Vec<u32>) {
        let Some(w) = self.watches.get_mut(&(origin, kind)) else {
            return;
        };
        if w.cur.map(|c| c.0) != Some(from) || from == origin {
            return;
        }
        path.truncate(MAX_LIST - 1);
        path.push(from);
        if w.path != path {
            w.depth = path.len().min(255) as u8;
            w.path = path;
            w.status_dirty = true;
            self.send_paths(origin, kind);
        }
    }

    /// Tell our established relay children our ancestry.
    fn send_paths(&mut self, origin: u32, kind: StreamKind) {
        let Some(path) = self.watches.get(&(origin, kind)).map(|w| w.path.clone()) else {
            return;
        };
        if path.is_empty() {
            return;
        }
        let kids: Vec<u32> = self
            .relay_children(origin, kind)
            .into_iter()
            .filter(|k| self.sessions.get(k).is_some_and(|s| s.established()))
            .map(|k| k.peer)
            .collect();
        for k in kids {
            self.send_relay(
                k,
                RelayMsg::Path {
                    origin,
                    kind,
                    path: path.clone(),
                },
            );
        }
    }

    /// Send the `Status` of a watch to its origin and parent.
    fn send_status(&mut self, origin: u32, kind: StreamKind, now: Instant) {
        let Some(key) = self.find_viewer(origin, kind) else {
            // Not connected (any more): no Status, and no timer either.
            if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                w.connected_at = None;
            }
            return;
        };
        let up = self.upstream_ready(origin, kind) == Some(true);
        let children = self.serving(origin, kind);
        let cap = self.stream_cap(origin, kind);
        let height = self.subtree_height(origin, kind);
        let Some(w) = self.watches.get_mut(&(origin, kind)) else {
            return;
        };
        w.status_dirty = false;
        w.status_sent = Some(now);
        let msg = RelayMsg::Status {
            origin,
            kind,
            parent: Some(key.peer),
            depth: w.depth.max(1),
            children,
            cap,
            height,
            up,
        };
        if self.speaks_relay(origin) == Some(true) {
            self.send_relay(origin, msg.clone());
        }
        if key.peer != origin {
            self.send_relay(key.peer, msg);
        }
    }

    /// When the `Status` of a watch is due (only for established watches of
    /// relay-speaking streams).
    fn status_due(&self, origin: u32, kind: StreamKind) -> Option<Instant> {
        if !self.cfg.relay {
            return None;
        }
        let w = self.watches.get(&(origin, kind))?;
        w.connected_at?;
        let (peer, _) = w.cur?;
        if peer == origin && self.speaks_relay(origin) != Some(true) {
            return None;
        }
        Some(match w.status_sent {
            None => w.connected_at?,
            Some(t) if w.status_dirty => t + self.cfg.status_min_interval,
            Some(t) => t + self.cfg.status_refresh,
        })
    }

    /// When the stall watchdog of a relaying watch fires.
    fn stall_due(&self, origin: u32, kind: StreamKind) -> Option<Instant> {
        let w = self.watches.get(&(origin, kind))?;
        let since = w.connected_at?;
        if self.serving(origin, kind) == 0 {
            return None;
        }
        let last = self
            .backend
            .last_frame(origin, kind)
            .map_or(since, |t| t.max(since));
        Some(last + self.cfg.stall_timeout)
    }

    // ---------------------------------------------------------- lifecycle

    /// Clear the deadline and notify the UI once a session is established.
    fn check_established(&mut self, key: SessionKey, now: Instant) {
        let Some(s) = self.sessions.get_mut(&key) else {
            return;
        };
        if s.deadline.is_some() && s.established() {
            s.deadline = None;
            let kind = s.kind;
            let origin = s.origin;
            tracing::info!(?key, "p2p: connected");
            match (key.role, origin) {
                (Role::Viewer, o) => {
                    let origin = o.unwrap_or(key.peer);
                    let via = (key.peer != origin).then_some(key.peer);
                    if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                        w.rerouting = false;
                        w.was_connected = true;
                        w.connected_at = Some(now);
                        w.status_dirty = true;
                        w.status_sent = None;
                        w.avoid.clear();
                        if via.is_none() {
                            w.path = vec![origin];
                            w.depth = 1;
                        } else {
                            let d = w.depth_hint.unwrap_or(2).max(2);
                            w.path = vec![origin, key.peer];
                            w.depth = d;
                        }
                    }
                    self.watch_event(origin, kind, WatchState::Connected, via);
                    // Re-parented: our children's depth may have changed.
                    self.send_paths(origin, kind);
                }
                (Role::Sharer, Some(o)) => {
                    // Tell the child where it is.
                    if let Some(path) = self.watches.get(&(o, kind)).map(|w| w.path.clone()) {
                        self.send_relay(
                            key.peer,
                            RelayMsg::Path {
                                origin: o,
                                kind,
                                path,
                            },
                        );
                    }
                    self.relaying_changed(o, kind);
                }
                (Role::Sharer, None) => self.sync_trees(),
            }
        }
    }

    /// Feed a result from the backend.
    pub fn on_backend_event(&mut self, ev: BackendEvent) {
        let now = self.clock();
        match ev {
            BackendEvent::LocalSdp { key, sdp } => {
                if !self.sessions.contains_key(&key) {
                    return; // session ended meanwhile
                }
                if self.cfg.policy != DirectPolicy::Allowed {
                    // The SDP holds our candidates: never send it without
                    // consent (safety net; nothing is created without it).
                    tracing::warn!(?key, "p2p: local sdp dropped: {NOT_ALLOWED}");
                    self.end_final(key, true, WatchState::Failed(NOT_ALLOWED.into()));
                    return;
                }
                let cap = self.effective_cap() as u8;
                let Some(s) = self.sessions.get(&key) else {
                    return;
                };
                let (phase, kind, origin) = (s.phase, s.kind, s.origin);
                let relay = self.cfg.relay;
                match (key.role, phase) {
                    (Role::Sharer, Phase::Offering) => {
                        // A relay's offer tells the child its depth.
                        let depth = origin.map(|o| {
                            self.watches
                                .get(&(o, kind))
                                .map_or(2, |w| w.depth.max(1).saturating_add(1))
                        });
                        if let Some(s) = self.sessions.get_mut(&key) {
                            s.phase = Phase::OfferSent;
                        }
                        let sdp = if relay {
                            rp::add_sdp_relay_attr(&sdp, SdpRelayAttr { cap, depth })
                        } else {
                            sdp
                        };
                        self.send(
                            key.peer,
                            Signal::Offer {
                                sid: key.sid,
                                kind,
                                sdp,
                            },
                        );
                    }
                    (Role::Viewer, Phase::Answering) => {
                        if let Some(s) = self.sessions.get_mut(&key) {
                            s.phase = Phase::AnswerSent;
                        }
                        let sdp = if relay {
                            rp::add_sdp_relay_attr(&sdp, SdpRelayAttr { cap, depth: None })
                        } else {
                            sdp
                        };
                        self.send(key.peer, Signal::Answer { sid: key.sid, sdp });
                        self.check_established(key, now);
                    }
                    _ => tracing::debug!(?key, "p2p: unexpected local sdp"),
                }
            }
            BackendEvent::Connected { key } => {
                let Some(s) = self.sessions.get_mut(&key) else {
                    return;
                };
                s.transport_up = true;
                self.check_established(key, now);
            }
            BackendEvent::Failed { key, error } => {
                if self.sessions.contains_key(&key) {
                    tracing::warn!(?key, %error, "p2p: session failed");
                    self.end(key, true, WatchState::Failed(error));
                }
            }
        }
    }

    /// The channel members changed (`peers` excludes us). Ends sessions with
    /// peers that left; ends watches (and relay sessions) of streams whose
    /// origin left or stopped sharing; re-routes around relays whose app is
    /// gone.
    pub fn set_roster(&mut self, peers: Vec<RosterPeer>) {
        let old = self.roster.take();
        let new: HashMap<u32, RosterPeer> = peers.into_iter().map(|p| (p.session, p)).collect();
        for p in new.values() {
            if !p.hash.is_empty()
                && self.relay_hashes.contains(&p.hash)
                && !self.speaks.contains_key(&p.session)
            {
                self.speaks.insert(p.session, Speaks::Relay(0));
            }
        }
        // A stream stopped when its origin left, or its flag went from
        // shared to not shared.
        let stopped = |origin: u32, kind: StreamKind| -> bool {
            match new.get(&origin) {
                None => true,
                Some(p) => {
                    !p.shares(kind)
                        && old
                            .as_ref()
                            .and_then(|o| o.get(&origin))
                            .is_some_and(|q| q.shares(kind))
                }
            }
        };
        let ended_watches: Vec<(u32, StreamKind)> = self
            .watches
            .keys()
            .filter(|(o, k)| stopped(*o, *k))
            .copied()
            .collect();
        let ended_relays: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(k, s)| s.is_relay_share(k) && s.origin.is_some_and(|o| stopped(o, s.kind)))
            .map(|(k, _)| *k)
            .collect();
        // Peers whose app went away (crashed while Mumble stays: no Bye
        // will come, and ICE takes long to notice).
        let app_gone = |p: u32| -> bool {
            new.get(&p).is_some_and(|q| !q.app)
                && old.as_ref().and_then(|o| o.get(&p)).is_some_and(|q| q.app)
        };
        let lost_relays: Vec<SessionKey> = self
            .watches
            .iter()
            .filter_map(|((o, _), w)| w.cur.filter(|(p, _)| p != o))
            .filter(|(p, _)| app_gone(*p))
            .map(|(peer, sid)| SessionKey {
                peer,
                sid,
                role: Role::Viewer,
            })
            .collect();
        let lost_viewers: Vec<SessionKey> = self
            .sessions
            .keys()
            .filter(|k| k.role == Role::Sharer && app_gone(k.peer))
            .copied()
            .collect();
        // Origin side: relayed viewers whose app went away send no
        // `Status{parent: None}`; drop them now rather than after the TTL
        // (they would keep their relay's slot booked).
        let gone_apps: Vec<u32> = new.keys().copied().filter(|p| app_gone(*p)).collect();
        for t in self.trees.values_mut() {
            for &p in &gone_apps {
                t.remove(p);
            }
        }
        self.roster = Some(new);
        for (o, k) in ended_watches {
            tracing::info!(
                origin = o,
                kind = k.as_str(),
                "p2p: origin stopped; watch ends"
            );
            self.finish_watch(o, k, WatchState::Ended);
        }
        for k in ended_relays {
            self.end_final(k, true, WatchState::Ended);
        }
        for k in lost_relays {
            tracing::info!(key = ?k, "p2p: relay's app is gone; rerouting");
            self.end(k, false, WatchState::Failed("relay left".into()));
        }
        for k in lost_viewers {
            tracing::info!(key = ?k, "p2p: viewer's app is gone");
            self.end_final(k, false, WatchState::Ended);
        }
        let present: HashSet<u32> = self
            .roster
            .as_ref()
            .map(|r| r.keys().copied().collect())
            .unwrap_or_default();
        self.retain_peers(&present);
    }

    /// Drop sessions with peers that are no longer in our channel.
    pub fn retain_peers(&mut self, present: &HashSet<u32>) {
        let gone: Vec<SessionKey> = self
            .sessions
            .keys()
            .filter(|k| !present.contains(&k.peer))
            .copied()
            .collect();
        for k in gone {
            let relay_viewer = k.role == Role::Viewer
                && self.sessions.get(&k).is_some_and(|s| {
                    s.origin
                        .is_some_and(|o| o != k.peer && present.contains(&o))
                });
            if relay_viewer {
                self.end(k, false, WatchState::Failed("relay left".into()));
            } else {
                self.end_final(k, false, WatchState::Ended);
            }
        }
        // Watches waiting to re-request an origin that left.
        let orphaned: Vec<(u32, StreamKind)> = self
            .watches
            .iter()
            .filter(|((o, _), w)| w.cur.is_none() && !present.contains(o))
            .map(|(k, _)| *k)
            .collect();
        for (o, k) in orphaned {
            self.finish_watch(o, k, WatchState::Ended);
        }
        if !self.take_held(|h| !present.contains(&h.peer)).is_empty() {
            self.consent_changed();
        }
        self.speaks.retain(|p, _| present.contains(p));
        self.probed.retain(|p, _| present.contains(p));
        self.answered.retain(|(p, _), _| present.contains(p));
        for t in self.trees.values_mut() {
            t.retain(|id| present.contains(&id));
        }
        self.relayed_changed();
    }

    /// A reliable send to these sessions failed: fail sessions with them that
    /// are still negotiating.
    pub fn on_send_failed(&mut self, to: &[u32]) {
        let failed: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(k, s)| to.contains(&k.peer) && s.deadline.is_some())
            .map(|(k, _)| *k)
            .collect();
        for k in failed {
            self.end(
                k,
                false,
                WatchState::Failed("peer did not acknowledge signalling".into()),
            );
        }
    }

    /// The plugin refused to send a negotiation signal (`Watch`, `Offer` or
    /// `Answer`, or a relay request) for session `sid` with `peer`: fail
    /// that session now instead of waiting for the negotiation timeout.
    /// Established sessions are left alone.
    pub fn on_send_rejected(&mut self, peer: u32, sid: Sid, reason: &str) {
        let failed: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(k, s)| k.peer == peer && k.sid == sid && s.deadline.is_some())
            .map(|(k, _)| *k)
            .collect();
        for k in failed {
            tracing::warn!(key = ?k, reason, "p2p: signalling refused by the plugin");
            self.end(
                k,
                false,
                WatchState::Failed(format!("Mumble plugin could not send: {reason}")),
            );
        }
    }

    /// Earliest deadline or timer.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let sessions = self.sessions.values().filter_map(|s| s.deadline);
        let held = self.held.iter().map(|h| h.deadline);
        let watches = self.watches.iter().flat_map(|(&(o, k), w)| {
            [
                w.reroute_at,
                w.nudge_at,
                w.probe.map(|p| p.deadline),
                self.status_due(o, k),
                self.stall_due(o, k),
            ]
            .into_iter()
            .flatten()
        });
        let trees = self.trees.values().filter_map(|t| t.next_expiry());
        sessions.chain(held).chain(watches).chain(trees).min()
    }

    /// Expire sessions whose negotiation took too long, and run the relay
    /// timers.
    pub fn handle_timeout(&mut self, now: Instant) {
        self.tick(now);
        let expired: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.deadline.is_some_and(|d| d <= now))
            .map(|(k, _)| *k)
            .collect();
        for k in expired {
            tracing::warn!(key = ?k, "p2p: negotiation timed out");
            self.end(k, true, WatchState::Failed("timed out".into()));
        }
        let expired = self.take_held(|h| h.deadline <= now);
        if !expired.is_empty() {
            for h in expired {
                tracing::info!(
                    peer = h.peer,
                    sid = h.sid,
                    "p2p: no consent in time; watch rejected"
                );
                self.reject_held(h, RejectReason::Other);
            }
            self.consent_changed();
        }
        let keys: Vec<(u32, StreamKind)> = self.watches.keys().copied().collect();
        for (o, k) in keys {
            self.watch_timers(o, k, now);
        }
        for t in self.trees.values_mut() {
            t.expire(now);
        }
        self.relayed_changed();
    }

    fn watch_timers(&mut self, origin: u32, kind: StreamKind, now: Instant) {
        // Re-request after a lost relay.
        let Some(w) = self.watches.get(&(origin, kind)) else {
            return;
        };
        if w.reroute_at.is_some_and(|t| t <= now) {
            if self.origin_shares(origin, kind) {
                self.request(origin, kind, now);
            } else {
                self.finish_watch(origin, kind, WatchState::Ended);
                return;
            }
        }
        // The blind probe went unanswered: an old origin.
        if self
            .watches
            .get(&(origin, kind))
            .and_then(|w| w.probe)
            .is_some_and(|p| p.deadline <= now)
        {
            self.probe_failed(origin, kind);
        }
        // No answer at all to our request: repeat it relay-aware, or probe.
        let nudge = self
            .watches
            .get(&(origin, kind))
            .filter(|w| w.nudge_at.is_some_and(|t| t <= now))
            .and_then(|w| w.cur.map(|c| (c, w.req)));
        if let Some(((peer, sid), req)) = nudge {
            if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                w.nudge_at = None;
            }
            let speaks = self.speaks_relay(origin);
            let may_probe = self
                .probed
                .get(&origin)
                .is_none_or(|t| now.saturating_duration_since(*t) >= PROBE_INTERVAL);
            if peer == origin && speaks != Some(false) && (speaks == Some(true) || may_probe) {
                if speaks != Some(true) {
                    self.probed.insert(origin, now);
                    if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                        w.probe = Some(Probe {
                            deadline: now + self.cfg.probe_after,
                            reject: None,
                        });
                    }
                }
                tracing::info!(origin, sid, ?req, "p2p: no answer yet; asking relay-aware");
                if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                    w.req = Req::Relay;
                }
                let msg = RelayMsg::Watch {
                    sid,
                    kind,
                    cap: self.effective_cap() as u8,
                    serving: self.serving(origin, kind),
                    height: self.subtree_height(origin, kind),
                    avoid: self
                        .watches
                        .get(&(origin, kind))
                        .map(|w| w.avoid.clone())
                        .unwrap_or_default(),
                };
                self.send_relay(origin, msg);
            }
        }
        // Stall watchdog: our upstream delivers nothing while we relay.
        if self.stall_due(origin, kind).is_some_and(|t| t <= now) {
            match self.find_viewer(origin, kind) {
                Some(key) => {
                    tracing::warn!(?key, "p2p: upstream stalled; re-parenting");
                    self.end(key, true, WatchState::Failed("upstream stalled".into()));
                }
                None => {
                    if let Some(w) = self.watches.get_mut(&(origin, kind)) {
                        w.connected_at = None;
                    }
                }
            }
        }
        // Status.
        if self.status_due(origin, kind).is_some_and(|t| t <= now) {
            self.send_status(origin, kind, now);
        }
    }

    /// Tear down everything (plugin or server disconnected). No signals are
    /// sent.
    pub fn reset(&mut self) {
        self.silent = true;
        // Sharer sessions first, so ending the watches sends no Bye.
        let mut keys: Vec<SessionKey> = self.sessions.keys().copied().collect();
        keys.sort_by_key(|k| k.role == Role::Viewer);
        for k in keys {
            self.end_final(k, false, WatchState::Ended);
        }
        let keys: Vec<(u32, StreamKind)> = self.watches.keys().copied().collect();
        for (o, k) in keys {
            self.finish_watch(o, k, WatchState::Ended);
        }
        self.declined.clear();
        self.speaks.clear();
        self.probed.clear();
        self.trees.clear();
        self.answered.clear();
        self.roster = None;
        self.relayed_changed();
        if !self.held.is_empty() {
            self.held.clear();
            self.consent_changed();
        }
        self.silent = false;
    }

    /// End every session and tell peers (app quitting).
    pub fn shutdown(&mut self) {
        let keys: Vec<(u32, StreamKind)> = self.watches.keys().copied().collect();
        for (o, k) in keys {
            if let Some(key) = self.find_viewer(o, k) {
                self.send(key.peer, Signal::Bye { sid: key.sid });
            }
            self.finish_watch(o, k, WatchState::Ended);
        }
        let keys: Vec<SessionKey> = self.sessions.keys().copied().collect();
        for k in keys {
            self.end_final(k, true, WatchState::Ended);
        }
        if !self.held.is_empty() {
            for h in std::mem::take(&mut self.held) {
                self.reject_held(h, RejectReason::Other);
            }
            self.consent_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Offer(SessionKey, StreamKind),
        Answer(SessionKey, StreamKind, String),
        SetAnswer(SessionKey, String),
        Close(SessionKey),
        RelayOffer(SessionKey, u32, StreamKind),
    }

    #[derive(Default)]
    struct Fake {
        calls: Vec<Call>,
        answer_origins: Vec<u32>,
        frames: HashMap<(u32, StreamKind), Instant>,
        dropped_hubs: Vec<(u32, StreamKind)>,
    }

    impl PeerBackend for Fake {
        fn create_offer(&mut self, key: SessionKey, stream: StreamRef) {
            match stream.origin {
                Owner::Local => self.calls.push(Call::Offer(key, stream.kind)),
                Owner::Remote(o) => self.calls.push(Call::RelayOffer(key, o, stream.kind)),
            }
        }
        fn create_answer(
            &mut self,
            key: SessionKey,
            origin: u32,
            kind: StreamKind,
            offer_sdp: &str,
        ) {
            self.answer_origins.push(origin);
            self.calls.push(Call::Answer(key, kind, offer_sdp.into()));
        }
        fn last_frame(&self, origin: u32, kind: StreamKind) -> Option<Instant> {
            self.frames.get(&(origin, kind)).copied()
        }
        fn drop_relay_hub(&mut self, origin: u32, kind: StreamKind) {
            self.dropped_hubs.push((origin, kind));
        }
        fn set_answer(&mut self, key: SessionKey, answer_sdp: &str) {
            self.calls.push(Call::SetAnswer(key, answer_sdp.into()));
        }
        fn close(&mut self, key: SessionKey) {
            self.calls.push(Call::Close(key));
        }
    }

    fn mgr(max: usize) -> P2pManager<Fake> {
        P2pManager::new(
            Fake::default(),
            P2pConfig {
                max_viewers: max,
                negotiation_timeout: Duration::from_secs(10),
                policy: DirectPolicy::Allowed,
                consent_timeout: Duration::from_secs(8),
                ..P2pConfig::default()
            },
            1,
        )
    }

    fn drain<B: PeerBackend>(m: &mut P2pManager<B>) -> Vec<P2pOutput> {
        std::iter::from_fn(|| m.poll_output()).collect()
    }

    fn sends(outs: &[P2pOutput]) -> Vec<(u32, Signal)> {
        outs.iter()
            .filter_map(|o| match o {
                P2pOutput::Send { to, signal }
                | P2pOutput::Reply { to, signal }
                | P2pOutput::HeldReply { to, signal } => Some((*to, signal.clone())),
                _ => None,
            })
            .collect()
    }

    /// Only the unsolicited replies (sent best effort by the caller).
    fn replies(outs: &[P2pOutput]) -> Vec<(u32, Signal)> {
        outs.iter()
            .filter_map(|o| match o {
                P2pOutput::Reply { to, signal } => Some((*to, signal.clone())),
                _ => None,
            })
            .collect()
    }

    /// Only the rejects ending held requests (not rate-limited).
    fn held_replies(outs: &[P2pOutput]) -> Vec<(u32, Signal)> {
        outs.iter()
            .filter_map(|o| match o {
                P2pOutput::HeldReply { to, signal } => Some((*to, signal.clone())),
                _ => None,
            })
            .collect()
    }

    fn watch_states(outs: &[P2pOutput]) -> Vec<WatchState> {
        outs.iter()
            .filter_map(|o| match o {
                P2pOutput::Event(P2pEvent::Watch { state, .. }) => Some(state.clone()),
                _ => None,
            })
            .collect()
    }

    /// Wire a viewer and a sharer manager together through their outputs,
    /// simulating the backend: offers/answers become LocalSdp immediately and
    /// set_answer/create_answer complete the connection.
    #[test]
    fn full_negotiation_between_two_managers() {
        let now = Instant::now();
        let (viewer_id, sharer_id) = (10u32, 20u32);
        let mut viewer = mgr(4);
        let mut sharer = mgr(4);
        sharer.set_sharing(StreamKind::Screen, true);

        let sid = viewer.watch(sharer_id, StreamKind::Screen, now);
        let o = drain(&mut viewer);
        assert_eq!(
            sends(&o),
            vec![(
                sharer_id,
                Signal::Watch {
                    sid,
                    kind: StreamKind::Screen
                }
            )]
        );
        assert_eq!(watch_states(&o), vec![WatchState::Requesting]);

        // Sharer receives Watch -> create_offer.
        sharer.on_signal(
            viewer_id,
            &Signal::Watch {
                sid,
                kind: StreamKind::Screen,
            },
            now,
        );
        let skey = SessionKey {
            peer: viewer_id,
            sid,
            role: Role::Sharer,
        };
        assert_eq!(
            sharer.backend().calls,
            vec![Call::Offer(skey, StreamKind::Screen)]
        );
        assert_eq!(sharer.viewer_count(), 1);
        sharer.on_backend_event(BackendEvent::LocalSdp {
            key: skey,
            sdp: "OFFER".into(),
        });
        let o = drain(&mut sharer);
        let offer = sends(&o).pop().unwrap();
        assert_eq!(
            offer,
            (
                viewer_id,
                Signal::Offer {
                    sid,
                    kind: StreamKind::Screen,
                    sdp: "OFFER".into()
                }
            )
        );

        // Viewer receives Offer -> create_answer.
        viewer.on_signal(sharer_id, &offer.1, now);
        let vkey = SessionKey {
            peer: sharer_id,
            sid,
            role: Role::Viewer,
        };
        assert_eq!(
            viewer.backend().calls,
            vec![Call::Answer(vkey, StreamKind::Screen, "OFFER".into())]
        );
        // Duplicate offer is ignored.
        viewer.on_signal(sharer_id, &offer.1, now);
        assert_eq!(viewer.backend().calls.len(), 1);
        viewer.on_backend_event(BackendEvent::LocalSdp {
            key: vkey,
            sdp: "ANSWER".into(),
        });
        let o = drain(&mut viewer);
        assert_eq!(watch_states(&o), vec![WatchState::Connecting]);
        let answer = sends(&o).pop().unwrap();
        assert_eq!(
            answer,
            (
                sharer_id,
                Signal::Answer {
                    sid,
                    sdp: "ANSWER".into()
                }
            )
        );

        sharer.on_signal(viewer_id, &answer.1, now);
        assert_eq!(
            sharer.backend().calls.last(),
            Some(&Call::SetAnswer(skey, "ANSWER".into()))
        );

        viewer.on_backend_event(BackendEvent::Connected { key: vkey });
        sharer.on_backend_event(BackendEvent::Connected { key: skey });
        assert_eq!(
            watch_states(&drain(&mut viewer)),
            vec![WatchState::Connected]
        );
        assert_eq!(viewer.poll_timeout(), None);
        assert_eq!(sharer.poll_timeout(), None);
        // No timeout after connection.
        viewer.handle_timeout(now + Duration::from_secs(3600));
        assert!(viewer.is_watching(sharer_id, StreamKind::Screen));

        // Viewer unwatches -> Unwatch to sharer, sharer closes.
        viewer.unwatch(sharer_id, StreamKind::Screen);
        let o = drain(&mut viewer);
        assert_eq!(sends(&o), vec![(sharer_id, Signal::Unwatch { sid })]);
        assert_eq!(watch_states(&o), vec![WatchState::Ended]);
        assert_eq!(viewer.backend().calls.last(), Some(&Call::Close(vkey)));
        sharer.on_signal(viewer_id, &Signal::Unwatch { sid }, now);
        assert_eq!(sharer.backend().calls.last(), Some(&Call::Close(skey)));
        assert_eq!(sharer.viewer_count(), 0);
    }

    #[test]
    fn transport_up_before_answer_still_sends_answer() {
        let now = Instant::now();
        let mut viewer = mgr(4);
        let sid = viewer.watch(2, StreamKind::Screen, now);
        let key = SessionKey {
            peer: 2,
            sid,
            role: Role::Viewer,
        };
        viewer.on_signal(
            2,
            &Signal::Offer {
                sid,
                kind: StreamKind::Screen,
                sdp: "O".into(),
            },
            now,
        );
        drain(&mut viewer);
        viewer.on_backend_event(BackendEvent::Connected { key });
        // Not established yet: no Connected event, deadline still armed.
        assert!(watch_states(&drain(&mut viewer)).is_empty());
        assert!(viewer.poll_timeout().is_some());
        viewer.on_backend_event(BackendEvent::LocalSdp {
            key,
            sdp: "A".into(),
        });
        let o = drain(&mut viewer);
        assert_eq!(
            sends(&o),
            vec![(
                2,
                Signal::Answer {
                    sid,
                    sdp: "A".into()
                }
            )]
        );
        assert_eq!(watch_states(&o), vec![WatchState::Connected]);
        assert!(viewer.poll_timeout().is_none());
    }

    #[test]
    fn reject_when_not_sharing() {
        let now = Instant::now();
        let mut sharer = mgr(4);
        sharer.on_signal(
            1,
            &Signal::Watch {
                sid: 5,
                kind: StreamKind::Camera,
            },
            now,
        );
        assert_eq!(
            sends(&drain(&mut sharer)),
            vec![(
                1,
                Signal::Reject {
                    sid: 5,
                    reason: RejectReason::NotSharing
                }
            )]
        );
        assert!(sharer.backend().calls.is_empty());

        // Viewer side handles the reject.
        let mut viewer = mgr(4);
        let sid = viewer.watch(2, StreamKind::Camera, now);
        drain(&mut viewer);
        viewer.on_signal(
            2,
            &Signal::Reject {
                sid,
                reason: RejectReason::NotSharing,
            },
            now,
        );
        assert_eq!(
            watch_states(&drain(&mut viewer)),
            vec![WatchState::Rejected(RejectReason::NotSharing)]
        );
        assert!(!viewer.is_watching(2, StreamKind::Camera));
    }

    #[test]
    fn viewer_cap() {
        let now = Instant::now();
        let mut sharer = mgr(2);
        sharer.set_sharing(StreamKind::Screen, true);
        for (peer, sid) in [(1, 11), (2, 12), (3, 13)] {
            sharer.on_signal(
                peer,
                &Signal::Watch {
                    sid,
                    kind: StreamKind::Screen,
                },
                now,
            );
        }
        let o = drain(&mut sharer);
        assert_eq!(
            sends(&o),
            vec![(
                3,
                Signal::Reject {
                    sid: 13,
                    reason: RejectReason::TooManyViewers
                }
            )]
        );
        assert_eq!(sharer.viewer_count(), 2);
        // Same viewer re-watching replaces its old session instead of counting twice.
        sharer.on_signal(
            1,
            &Signal::Watch {
                sid: 21,
                kind: StreamKind::Screen,
            },
            now,
        );
        assert_eq!(sharer.viewer_count(), 2);
        assert!(sends(&drain(&mut sharer)).is_empty());
    }

    #[test]
    fn stop_sharing_sends_bye() {
        let now = Instant::now();
        let mut sharer = mgr(4);
        sharer.set_sharing(StreamKind::Screen, true);
        sharer.set_sharing(StreamKind::Camera, true);
        sharer.on_signal(
            1,
            &Signal::Watch {
                sid: 1,
                kind: StreamKind::Screen,
            },
            now,
        );
        sharer.on_signal(
            2,
            &Signal::Watch {
                sid: 2,
                kind: StreamKind::Camera,
            },
            now,
        );
        drain(&mut sharer);
        sharer.set_sharing(StreamKind::Screen, false);
        let o = drain(&mut sharer);
        assert_eq!(sends(&o), vec![(1, Signal::Bye { sid: 1 })]);
        assert!(o.contains(&P2pOutput::Event(P2pEvent::Viewers { count: 1 })));
        assert_eq!(sharer.viewer_count(), 1);
    }

    #[test]
    fn bye_from_sharer_ends_viewer_session() {
        let now = Instant::now();
        let mut viewer = mgr(4);
        let sid = viewer.watch(2, StreamKind::Screen, now);
        drain(&mut viewer);
        viewer.on_signal(2, &Signal::Bye { sid }, now);
        assert_eq!(watch_states(&drain(&mut viewer)), vec![WatchState::Ended]);
        // A Bye from another peer with the same sid does nothing.
        let sid2 = viewer.watch(2, StreamKind::Screen, now);
        drain(&mut viewer);
        viewer.on_signal(3, &Signal::Bye { sid: sid2 }, now);
        assert!(viewer.is_watching(2, StreamKind::Screen));
    }

    #[test]
    fn unknown_offer_or_answer_gets_bye() {
        let now = Instant::now();
        let mut m = mgr(4);
        m.on_signal(
            4,
            &Signal::Offer {
                sid: 9,
                kind: StreamKind::Screen,
                sdp: "x".into(),
            },
            now,
        );
        m.on_signal(
            5,
            &Signal::Answer {
                sid: 8,
                sdp: "x".into(),
            },
            now,
        );
        let o = drain(&mut m);
        // Unsolicited: must be marked as best-effort replies.
        assert_eq!(
            replies(&o),
            vec![(4, Signal::Bye { sid: 9 }), (5, Signal::Bye { sid: 8 })]
        );
        assert_eq!(sends(&o).len(), 2);
    }

    #[test]
    fn rejects_are_best_effort_replies() {
        let now = Instant::now();
        let mut m = mgr(1);
        m.on_signal(
            1,
            &Signal::Watch {
                sid: 5,
                kind: StreamKind::Screen,
            },
            now,
        );
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(
            2,
            &Signal::Watch {
                sid: 6,
                kind: StreamKind::Screen,
            },
            now,
        );
        m.on_signal(
            3,
            &Signal::Watch {
                sid: 7,
                kind: StreamKind::Screen,
            },
            now,
        );
        let o = drain(&mut m);
        assert_eq!(
            replies(&o),
            vec![
                (
                    1,
                    Signal::Reject {
                        sid: 5,
                        reason: RejectReason::NotSharing
                    }
                ),
                (
                    3,
                    Signal::Reject {
                        sid: 7,
                        reason: RejectReason::TooManyViewers
                    }
                ),
            ]
        );
    }

    #[test]
    fn send_rejected_fails_only_that_session() {
        let now = Instant::now();
        let mut m = mgr(4);
        let a = m.watch(2, StreamKind::Screen, now);
        let b = m.watch(2, StreamKind::Camera, now);
        drain(&mut m);
        m.on_send_rejected(2, a, "not connected");
        let o = drain(&mut m);
        assert_eq!(
            watch_states(&o),
            vec![WatchState::Failed(
                "Mumble plugin could not send: not connected".into()
            )]
        );
        assert!(sends(&o).is_empty(), "no Bye for a refused session");
        assert!(!m.is_watching(2, StreamKind::Screen));
        assert!(m.is_watching(2, StreamKind::Camera));
        // Unknown sid / other peer: no effect.
        m.on_send_rejected(3, b, "x");
        m.on_send_rejected(2, 12345, "x");
        assert!(m.is_watching(2, StreamKind::Camera));
    }

    #[test]
    fn timeout_and_failures() {
        let now = Instant::now();
        let mut viewer = mgr(4);
        let sid = viewer.watch(2, StreamKind::Screen, now);
        drain(&mut viewer);
        assert_eq!(viewer.poll_timeout(), Some(now + Duration::from_secs(10)));
        viewer.handle_timeout(now + Duration::from_secs(5));
        assert!(viewer.is_watching(2, StreamKind::Screen));
        viewer.handle_timeout(now + Duration::from_secs(10));
        let o = drain(&mut viewer);
        assert_eq!(sends(&o), vec![(2, Signal::Bye { sid })]);
        assert_eq!(
            watch_states(&o),
            vec![WatchState::Failed("timed out".into())]
        );

        // Backend failure.
        let sid = viewer.watch(2, StreamKind::Screen, now);
        let key = SessionKey {
            peer: 2,
            sid,
            role: Role::Viewer,
        };
        drain(&mut viewer);
        viewer.on_backend_event(BackendEvent::Failed {
            key,
            error: "ice failed".into(),
        });
        let o = drain(&mut viewer);
        assert_eq!(
            watch_states(&o),
            vec![WatchState::Failed("ice failed".into())]
        );

        // Send failure fails negotiating sessions with that peer.
        viewer.watch(3, StreamKind::Camera, now);
        drain(&mut viewer);
        viewer.on_send_failed(&[3]);
        assert!(!viewer.is_watching(3, StreamKind::Camera));
    }

    #[test]
    fn roster_cleanup_and_reset() {
        let now = Instant::now();
        let mut m = mgr(4);
        m.set_sharing(StreamKind::Screen, true);
        m.watch(2, StreamKind::Screen, now);
        m.watch(3, StreamKind::Screen, now);
        m.on_signal(
            4,
            &Signal::Watch {
                sid: 1,
                kind: StreamKind::Screen,
            },
            now,
        );
        drain(&mut m);
        m.retain_peers(&HashSet::from([3]));
        assert!(!m.is_watching(2, StreamKind::Screen));
        assert!(m.is_watching(3, StreamKind::Screen));
        assert_eq!(m.viewer_count(), 0);
        let o = drain(&mut m);
        assert!(sends(&o).is_empty());
        m.reset();
        assert!(m.watching().is_empty());
    }

    #[test]
    fn watch_is_idempotent_and_sids_unique() {
        let now = Instant::now();
        let mut m = mgr(4);
        let a = m.watch(2, StreamKind::Screen, now);
        assert_eq!(m.watch(2, StreamKind::Screen, now), a);
        let b = m.watch(2, StreamKind::Camera, now);
        assert_ne!(a, b);
        assert_eq!(m.watching().len(), 2);
    }

    // ------------------------------------------------------------ consent

    fn mgr_with(max: usize, policy: DirectPolicy) -> P2pManager<Fake> {
        let mut m = mgr(max);
        m.cfg.policy = policy;
        m
    }

    fn watch_sig(sid: Sid, kind: StreamKind) -> Signal {
        Signal::Watch { sid, kind }
    }

    /// Offers or answers among the outputs (these carry our addresses).
    fn sdp_sends(outs: &[P2pOutput]) -> usize {
        sends(outs)
            .iter()
            .filter(|(_, s)| matches!(s, Signal::Offer { .. } | Signal::Answer { .. }))
            .count()
    }

    fn consent_requests(outs: &[P2pOutput]) -> Vec<Vec<(u32, StreamKind)>> {
        outs.iter()
            .filter_map(|o| match o {
                P2pOutput::Event(P2pEvent::ConsentRequests { requests }) => Some(requests.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn default_policy_asks() {
        assert_eq!(P2pConfig::default().policy, DirectPolicy::Ask);
        assert!(P2pConfig::default().consent_timeout < P2pConfig::default().negotiation_timeout);
    }

    /// Sharer: a Watch without consent creates no offer and sends nothing
    /// until the user allows direct connections; then it is served.
    #[test]
    fn sharer_holds_watch_until_allowed() {
        let now = Instant::now();
        let mut m = mgr_with(4, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        let o = drain(&mut m);
        assert!(sends(&o).is_empty(), "nothing may be sent before consent");
        assert!(m.backend().calls.is_empty(), "no offer before consent");
        assert_eq!(consent_requests(&o), vec![vec![(1, StreamKind::Screen)]]);
        assert_eq!(m.held_requests(), vec![(1, StreamKind::Screen)]);
        assert_eq!(m.viewer_count(), 0);
        // Duplicate delivery: still one request, no new event.
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        assert!(drain(&mut m).is_empty());

        m.set_policy(DirectPolicy::Allowed, now + Duration::from_secs(2));
        let key = SessionKey {
            peer: 1,
            sid: 7,
            role: Role::Sharer,
        };
        assert_eq!(
            m.backend().calls,
            vec![Call::Offer(key, StreamKind::Screen)]
        );
        let o = drain(&mut m);
        assert_eq!(consent_requests(&o), vec![vec![]]);
        assert!(m.held_requests().is_empty());
        m.on_backend_event(BackendEvent::LocalSdp {
            key,
            sdp: "OFFER".into(),
        });
        assert_eq!(sdp_sends(&drain(&mut m)), 1);
        // Later watches are served at once.
        m.on_signal(2, &watch_sig(8, StreamKind::Screen), now);
        assert_eq!(m.viewer_count(), 2);
    }

    #[test]
    fn declined_held_watch_is_rejected() {
        let now = Instant::now();
        let mut m = mgr_with(4, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        m.set_sharing(StreamKind::Camera, true);
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        m.on_signal(2, &watch_sig(8, StreamKind::Camera), now);
        drain(&mut m);
        m.decline_held(now);
        let o = drain(&mut m);
        assert!(replies(&o).is_empty(), "held rejects are not rate-limited");
        assert_eq!(
            held_replies(&o),
            vec![
                (
                    1,
                    Signal::Reject {
                        sid: 7,
                        reason: RejectReason::Other
                    }
                ),
                (
                    2,
                    Signal::Reject {
                        sid: 8,
                        reason: RejectReason::Other
                    }
                ),
            ]
        );
        assert_eq!(sdp_sends(&o), 0);
        assert_eq!(consent_requests(&o), vec![vec![]]);
        assert!(m.backend().calls.is_empty());
        assert_eq!(m.policy(), DirectPolicy::Ask);
        // Declining with nothing held is silent.
        m.decline_held(now);
        assert!(drain(&mut m).is_empty());
    }

    /// After a decline, the same viewer is turned away without asking for a
    /// while (repeated Watches cannot keep the prompt open); others are
    /// still asked about, and allowing ends the quiet time.
    #[test]
    fn declined_viewer_is_not_asked_again_for_a_while() {
        let now = Instant::now();
        let quiet = P2pConfig::default().decline_quiet;
        let mut m = mgr_with(4, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        drain(&mut m);
        m.decline_held(now);
        drain(&mut m);
        for (i, sid) in (20..25).enumerate() {
            let t = now + Duration::from_secs(i as u64);
            m.on_signal(1, &watch_sig(sid, StreamKind::Screen), t);
            let o = drain(&mut m);
            assert!(consent_requests(&o).is_empty(), "asked again");
            assert_eq!(
                replies(&o),
                vec![(
                    1,
                    Signal::Reject {
                        sid,
                        reason: RejectReason::Other
                    }
                )]
            );
        }
        assert!(m.held.is_empty());
        // Someone else is still asked about.
        m.on_signal(2, &watch_sig(30, StreamKind::Screen), now);
        assert_eq!(
            consent_requests(&drain(&mut m)),
            vec![vec![(2, StreamKind::Screen)]]
        );
        // After the quiet time the first viewer is asked about again.
        m.on_signal(1, &watch_sig(31, StreamKind::Screen), now + quiet);
        assert_eq!(m.held_requests().len(), 2);
        drain(&mut m);
        // Allowing clears the quiet list: a new decline-free viewer flow.
        m.decline_held(now + quiet);
        drain(&mut m);
        m.set_policy(DirectPolicy::Allowed, now + quiet);
        m.set_policy(DirectPolicy::Ask, now + quiet);
        m.on_signal(1, &watch_sig(32, StreamKind::Screen), now + quiet);
        assert_eq!(m.held_requests(), vec![(1, StreamKind::Screen)]);
        // Reset forgets declines as well.
        m.decline_held(now + quiet);
        m.reset();
        m.on_signal(1, &watch_sig(33, StreamKind::Screen), now + quiet);
        assert_eq!(m.held_requests(), vec![(1, StreamKind::Screen)]);
        assert_eq!(sdp_sends(&drain(&mut m)), 0);
        assert!(m.backend().calls.is_empty());
    }

    #[test]
    fn held_watch_times_out_with_reject() {
        let now = Instant::now();
        let mut m = mgr_with(4, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        drain(&mut m);
        assert_eq!(m.poll_timeout(), Some(now + Duration::from_secs(8)));
        m.handle_timeout(now + Duration::from_secs(7));
        assert!(drain(&mut m).is_empty());
        m.handle_timeout(now + Duration::from_secs(8));
        let o = drain(&mut m);
        assert_eq!(
            held_replies(&o),
            vec![(
                1,
                Signal::Reject {
                    sid: 7,
                    reason: RejectReason::Other
                }
            )]
        );
        assert_eq!(consent_requests(&o), vec![vec![]]);
        assert_eq!(m.poll_timeout(), None);
        // Allowing afterwards serves nothing.
        m.set_policy(DirectPolicy::Allowed, now + Duration::from_secs(9));
        assert!(m.backend().calls.is_empty());
    }

    #[test]
    fn held_watch_withdrawn_or_obsolete() {
        let now = Instant::now();
        let mut m = mgr_with(4, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        m.set_sharing(StreamKind::Camera, true);
        for (peer, sid) in [(1, 11), (2, 12), (3, 13)] {
            m.on_signal(peer, &watch_sig(sid, StreamKind::Screen), now);
        }
        m.on_signal(4, &watch_sig(14, StreamKind::Camera), now);
        drain(&mut m);
        // The viewer gives up.
        m.on_signal(1, &Signal::Unwatch { sid: 11 }, now);
        m.on_signal(2, &Signal::Bye { sid: 12 }, now);
        let o = drain(&mut m);
        assert!(sends(&o).is_empty());
        assert_eq!(
            m.held_requests(),
            vec![(3, StreamKind::Screen), (4, StreamKind::Camera)]
        );
        // A new Watch of the same viewer and kind replaces the old one.
        m.on_signal(3, &watch_sig(23, StreamKind::Screen), now);
        assert_eq!(m.held.len(), 2);
        assert!(m.held.iter().any(|h| h.sid == 23));
        // We stop sharing the camera: NotSharing.
        m.set_sharing(StreamKind::Camera, false);
        let o = drain(&mut m);
        assert_eq!(
            held_replies(&o),
            vec![(
                4,
                Signal::Reject {
                    sid: 14,
                    reason: RejectReason::NotSharing
                }
            )]
        );
        // The viewer leaves the channel: dropped silently.
        m.retain_peers(&HashSet::from([9]));
        let o = drain(&mut m);
        assert!(sends(&o).is_empty());
        assert_eq!(consent_requests(&o), vec![vec![]]);
        m.set_policy(DirectPolicy::Allowed, now);
        assert!(m.backend().calls.is_empty());
    }

    #[test]
    fn held_watches_are_capped_and_respect_viewer_cap() {
        let now = Instant::now();
        let mut m = mgr_with(1, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(1, &watch_sig(1, StreamKind::Screen), now);
        m.set_policy(DirectPolicy::Allowed, now);
        assert_eq!(m.viewer_count(), 1);
        m.set_policy(DirectPolicy::Ask, now);
        drain(&mut m);
        // Full: rejected right away instead of asking.
        m.on_signal(2, &watch_sig(2, StreamKind::Screen), now);
        assert_eq!(
            replies(&drain(&mut m)),
            vec![(
                2,
                Signal::Reject {
                    sid: 2,
                    reason: RejectReason::TooManyViewers
                }
            )]
        );
        let mut m = mgr_with(64, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        for peer in 0..(MAX_HELD as u32 + 2) {
            m.on_signal(
                peer,
                &watch_sig(u64::from(peer) + 1, StreamKind::Screen),
                now,
            );
        }
        assert_eq!(m.held.len(), MAX_HELD);
        assert_eq!(replies(&drain(&mut m)).len(), 2);
    }

    /// Headless without consent: refused at once, nothing is offered.
    #[test]
    fn refuse_policy_rejects_watch() {
        let now = Instant::now();
        let mut m = mgr_with(4, DirectPolicy::Refuse);
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        let o = drain(&mut m);
        assert_eq!(
            replies(&o),
            vec![(
                1,
                Signal::Reject {
                    sid: 7,
                    reason: RejectReason::Other
                }
            )]
        );
        assert!(m.backend().calls.is_empty());
        assert!(m.held_requests().is_empty());
        // Switching to Refuse rejects what was held.
        let mut m = mgr_with(4, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        drain(&mut m);
        m.set_policy(DirectPolicy::Refuse, now);
        assert_eq!(held_replies(&drain(&mut m)).len(), 1);
        assert!(m.backend().calls.is_empty());
    }

    /// Viewer: an offer is never applied (no answer, no connectivity checks
    /// from our addresses) without consent.
    #[test]
    fn viewer_does_not_answer_without_consent() {
        let now = Instant::now();
        for policy in [DirectPolicy::Ask, DirectPolicy::Refuse] {
            let mut v = mgr_with(4, policy);
            let sid = v.watch(2, StreamKind::Screen, now);
            drain(&mut v);
            v.on_signal(
                2,
                &Signal::Offer {
                    sid,
                    kind: StreamKind::Screen,
                    sdp: "OFFER".into(),
                },
                now,
            );
            let key = SessionKey {
                peer: 2,
                sid,
                role: Role::Viewer,
            };
            assert_eq!(
                v.backend().calls,
                vec![Call::Close(key)],
                "no create_answer"
            );
            let o = drain(&mut v);
            assert_eq!(sdp_sends(&o), 0);
            assert_eq!(sends(&o), vec![(2, Signal::Bye { sid })]);
            assert_eq!(
                watch_states(&o),
                vec![WatchState::Failed(NOT_ALLOWED.into())]
            );
        }
        // With consent the same flow answers.
        let mut v = mgr_with(4, DirectPolicy::Ask);
        v.set_policy(DirectPolicy::Allowed, now);
        let sid = v.watch(2, StreamKind::Screen, now);
        v.on_signal(
            2,
            &Signal::Offer {
                sid,
                kind: StreamKind::Screen,
                sdp: "OFFER".into(),
            },
            now,
        );
        assert!(matches!(v.backend().calls[..], [Call::Answer(..)]));
    }

    /// Safety net: local SDP produced while consent is missing is dropped.
    #[test]
    fn local_sdp_is_not_sent_without_consent() {
        let now = Instant::now();
        let mut m = mgr_with(4, DirectPolicy::Allowed);
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        drain(&mut m);
        m.set_policy(DirectPolicy::Ask, now);
        let key = SessionKey {
            peer: 1,
            sid: 7,
            role: Role::Sharer,
        };
        m.on_backend_event(BackendEvent::LocalSdp {
            key,
            sdp: "OFFER".into(),
        });
        let o = drain(&mut m);
        assert_eq!(sdp_sends(&o), 0);
        assert_eq!(sends(&o), vec![(1, Signal::Bye { sid: 7 })]);
        assert_eq!(m.viewer_count(), 0);
    }

    #[test]
    fn reset_and_shutdown_clear_held() {
        let now = Instant::now();
        let mut m = mgr_with(4, DirectPolicy::Ask);
        m.set_sharing(StreamKind::Screen, true);
        m.on_signal(1, &watch_sig(7, StreamKind::Screen), now);
        drain(&mut m);
        m.reset();
        let o = drain(&mut m);
        assert!(sends(&o).is_empty());
        assert_eq!(consent_requests(&o), vec![vec![]]);
        m.on_signal(1, &watch_sig(8, StreamKind::Screen), now);
        drain(&mut m);
        m.shutdown();
        assert_eq!(held_replies(&drain(&mut m)).len(), 1);
        assert!(m.backend().calls.is_empty());
    }

    // ------------------------------------------------------------- relaying

    /// Several managers wired together: signals are delivered at once, the
    /// fake backend completes every negotiation, and connected viewers get
    /// frames (refreshed by [`Net::advance`] unless the node is stalled).
    mod relay_net {
        use super::*;
        use mvid_proto::relay::RelayRefusal;
        use std::collections::BTreeMap;

        const O: u32 = 1;
        const SCREEN: StreamKind = StreamKind::Screen;

        struct Net {
            now: Instant,
            nodes: BTreeMap<u32, P2pManager<Fake>>,
            events: Vec<(u32, P2pEvent)>,
            sent: Vec<(u32, u32, Signal)>,
            calls_done: HashMap<u32, (usize, usize)>,
            /// Messages from .0 to .1 are lost.
            drop: HashSet<(u32, u32)>,
            /// Nodes whose upstream delivers no frames.
            stalled: HashSet<u32>,
            sharing: HashMap<u32, (bool, bool)>,
            no_app: HashSet<u32>,
        }

        fn relay_cfg(max: usize, cap: usize) -> P2pConfig {
            P2pConfig {
                max_viewers: max,
                policy: DirectPolicy::Allowed,
                relay: true,
                relay_capacity: cap,
                ..P2pConfig::default()
            }
        }

        impl Net {
            fn new() -> Self {
                Self {
                    now: Instant::now(),
                    nodes: BTreeMap::new(),
                    events: Vec::new(),
                    sent: Vec::new(),
                    calls_done: HashMap::new(),
                    drop: HashSet::new(),
                    stalled: HashSet::new(),
                    sharing: HashMap::new(),
                    no_app: HashSet::new(),
                }
            }

            fn add(&mut self, id: u32, cfg: P2pConfig) {
                let mut m = P2pManager::new(Fake::default(), cfg, u64::from(id) * 7919);
                m.set_local_session(Some(id));
                self.nodes.insert(id, m);
                self.roster();
            }

            fn m(&mut self, id: u32) -> &mut P2pManager<Fake> {
                self.nodes.get_mut(&id).unwrap()
            }

            fn share(&mut self, id: u32, kind: StreamKind, on: bool) {
                self.m(id).set_sharing(kind, on);
                let e = self.sharing.entry(id).or_default();
                match kind {
                    StreamKind::Screen => e.0 = on,
                    StreamKind::Camera => e.1 = on,
                }
            }

            /// Give every node a roster of all the others.
            fn roster(&mut self) {
                let ids: Vec<u32> = self.nodes.keys().copied().collect();
                for &me in &ids {
                    let peers: Vec<RosterPeer> = ids
                        .iter()
                        .filter(|&&p| p != me)
                        .map(|&p| {
                            let (screen, camera) =
                                self.sharing.get(&p).copied().unwrap_or_default();
                            RosterPeer {
                                session: p,
                                hash: format!("h{p}"),
                                app: !self.no_app.contains(&p),
                                screen,
                                camera,
                            }
                        })
                        .collect();
                    self.m(me).set_roster(peers);
                }
            }

            /// `id` leaves the channel (its manager is dropped, no Bye).
            fn leave(&mut self, id: u32) {
                self.nodes.remove(&id);
                self.sharing.remove(&id);
                self.roster();
                self.pump();
            }

            fn pump(&mut self) {
                for _ in 0..200 {
                    let mut progress = false;
                    let mut queue = Vec::new();
                    let ids: Vec<u32> = self.nodes.keys().copied().collect();
                    for &id in &ids {
                        let m = self.nodes.get_mut(&id).unwrap();
                        m.handle_timeout(self.now);
                        while let Some(o) = m.poll_output() {
                            progress = true;
                            match o {
                                P2pOutput::Event(e) => self.events.push((id, e)),
                                P2pOutput::Send { to, signal }
                                | P2pOutput::Unreliable { to, signal }
                                | P2pOutput::Reply { to, signal }
                                | P2pOutput::RelayReply { to, signal }
                                | P2pOutput::HeldReply { to, signal } => {
                                    self.sent.push((id, to, signal.clone()));
                                    if !self.drop.contains(&(id, to)) {
                                        queue.push((id, to, signal));
                                    }
                                }
                            }
                        }
                    }
                    for (from, to, signal) in queue {
                        if let Some(m) = self.nodes.get_mut(&to) {
                            m.on_signal(from, &signal, self.now);
                        }
                    }
                    // Complete backend work.
                    for &id in &ids {
                        let Some(m) = self.nodes.get_mut(&id) else {
                            continue;
                        };
                        let (done, answers) = self.calls_done.get(&id).copied().unwrap_or_default();
                        let calls: Vec<Call> = m.backend().calls[done..].to_vec();
                        let mut answers_seen = answers;
                        let mut evs = Vec::new();
                        for c in &calls {
                            match c {
                                Call::Offer(key, _) | Call::RelayOffer(key, _, _) => {
                                    evs.push(BackendEvent::LocalSdp {
                                        key: *key,
                                        sdp: "OFFER".into(),
                                    });
                                }
                                Call::Answer(key, kind, _) => {
                                    let origin = m.backend().answer_origins[answers_seen];
                                    answers_seen += 1;
                                    if !self.stalled.contains(&id) {
                                        m.backend_mut().frames.insert((origin, *kind), self.now);
                                    }
                                    evs.push(BackendEvent::LocalSdp {
                                        key: *key,
                                        sdp: "ANSWER".into(),
                                    });
                                    evs.push(BackendEvent::Connected { key: *key });
                                }
                                Call::SetAnswer(key, _) => {
                                    evs.push(BackendEvent::Connected { key: *key })
                                }
                                Call::Close(_) => {}
                            }
                        }
                        let n = m.backend().calls.len();
                        self.calls_done.insert(id, (n, answers_seen));
                        if !evs.is_empty() {
                            progress = true;
                        }
                        for e in evs {
                            m.on_backend_event(e);
                        }
                    }
                    if !progress {
                        return;
                    }
                }
                panic!("network did not settle");
            }

            /// Let time pass (frames keep flowing except to stalled nodes).
            fn advance(&mut self, d: Duration) {
                self.now += d;
                let now = self.now;
                for (id, m) in self.nodes.iter_mut() {
                    if !self.stalled.contains(id) {
                        for t in m.backend_mut().frames.values_mut() {
                            *t = now;
                        }
                    }
                }
                self.pump();
            }

            /// Run for a while in steps of one second.
            fn run(&mut self, secs: u64) {
                for _ in 0..secs {
                    self.advance(Duration::from_secs(1));
                }
            }

            fn watch(&mut self, id: u32, origin: u32) {
                let now = self.now;
                self.m(id).watch(origin, SCREEN, now);
                self.pump();
            }

            fn states(&self, id: u32) -> Vec<(WatchState, Option<u32>)> {
                self.events
                    .iter()
                    .filter(|(n, _)| *n == id)
                    .filter_map(|(_, e)| match e {
                        P2pEvent::Watch { state, via, .. } => Some((state.clone(), *via)),
                        _ => None,
                    })
                    .collect()
            }

            fn connected(&self, id: u32, origin: u32) -> bool {
                let m = &self.nodes[&id];
                m.find_viewer(origin, SCREEN)
                    .and_then(|k| m.sessions.get(&k))
                    .is_some_and(|s| s.established())
            }

            fn via(&self, id: u32) -> Option<u32> {
                self.nodes[&id].watch_via(O, SCREEN)
            }

            fn tunnel_sent(&self, from: u32, to: u32) -> Vec<RelayMsg> {
                self.sent
                    .iter()
                    .filter(|(f, t, _)| *f == from && *t == to)
                    .filter_map(|(_, _, s)| rp::decode_tunnel(s))
                    .collect()
            }
        }

        /// O (max 1 direct), relays with capacity 2: 2 direct, 3 and 4
        /// through 2, 5 through 3 (2 is full).
        fn tree() -> Net {
            let mut n = Net::new();
            n.add(O, relay_cfg(1, 2));
            for id in 2..=5 {
                n.add(id, relay_cfg(4, 2));
            }
            n.share(O, SCREEN, true);
            n.roster();
            for id in 2..=5 {
                n.watch(id, O);
                n.advance(Duration::from_secs(3));
            }
            n
        }

        #[test]
        fn full_origin_redirects_newcomers_to_relays() {
            let mut n = tree();
            for id in 2..=5 {
                assert!(n.connected(id, O), "{id} not connected");
            }
            assert_eq!(n.via(2), None);
            assert_eq!(n.via(3), Some(2));
            assert_eq!(n.via(4), Some(2));
            assert_eq!(n.via(5), Some(3), "2 is full: the shallowest free relay");
            // The relayed stream lands on the origin's tile.
            assert_eq!(n.nodes[&3].backend().answer_origins, vec![O]);
            assert_eq!(n.nodes[&O].viewer_count(), 1);
            assert_eq!(n.nodes[&2].relay_count(), 2);
            assert_eq!(
                n.nodes[&2].viewer_count(),
                0,
                "relays are not direct viewers"
            );
            assert_eq!(n.nodes[&3].relay_count(), 1);
            // 3 first sent a plain watch (O's support unknown), got rejected
            // and probed; the probe was redirected.
            let to_o = n.tunnel_sent(3, O);
            assert!(
                matches!(to_o.first(), Some(RelayMsg::Watch { .. })),
                "{to_o:?}"
            );
            // 2 re-publishes O's stream.
            assert!(matches!(
                n.nodes[&2]
                    .backend()
                    .calls
                    .iter()
                    .find(|c| matches!(c, Call::RelayOffer(..))),
                Some(Call::RelayOffer(_, O, StreamKind::Screen))
            ));
            // Depth through Path: 5 is at depth 3.
            let w = &n.nodes[&5].watches[&(O, SCREEN)];
            assert_eq!(w.path, vec![O, 2, 3]);
            assert_eq!(w.depth, 3);
            // UI events name the origin and the relay; no failures.
            let st = n.states(5);
            assert!(st.contains(&(WatchState::Connected, Some(3))), "{st:?}");
            for id in 2..=5 {
                assert!(
                    n.states(id).iter().all(|(s, _)| !s.is_terminal()),
                    "{id}: {:?}",
                    n.states(id)
                );
            }
            // The origin learns about its relayed viewers from Status.
            n.run(5);
            let relayed = n
                .events
                .iter()
                .filter_map(|(id, e)| match e {
                    P2pEvent::RelayedViewers { count } if *id == O => Some(*count),
                    _ => None,
                })
                .next_back();
            assert_eq!(relayed, Some(3));
            // Relaying events at the relays.
            assert!(n.events.contains(&(
                2,
                P2pEvent::Relaying {
                    origin: O,
                    kind: SCREEN,
                    to: vec![3, 4]
                }
            )));
            // Sid 0 is never a session.
            for m in n.nodes.values() {
                assert!(m.sessions.keys().all(|k| k.sid != 0));
            }
        }

        #[test]
        fn known_origin_gets_relay_watch_directly() {
            let mut n = tree();
            // 3 unwatches and watches again: O is known now, so the first
            // request is relay-aware (no plain watch, no reject).
            n.m(3).unwatch(O, SCREEN);
            n.pump();
            let before = n.sent.len();
            n.watch(3, O);
            n.advance(Duration::from_secs(1));
            let first_to_o = n.sent[before..]
                .iter()
                .find(|(f, t, _)| *f == 3 && *t == O)
                .map(|(_, _, s)| s.clone())
                .unwrap();
            assert!(rp::decode_tunnel(&first_to_o).is_some(), "{first_to_o:?}");
            assert!(n.connected(3, O));
            assert!(n.via(3).is_some());
        }

        #[test]
        fn relay_leaving_reroutes_its_children() {
            let mut n = tree();
            n.leave(2);
            // 3 and 4 re-route (no failure shown), 5 is untouched (via 3).
            for id in [3, 4] {
                assert!(
                    n.states(id).contains(&(WatchState::Rerouting, None)),
                    "{id}: {:?}",
                    n.states(id)
                );
            }
            // One takes the free slot at once; the other may be refused
            // until that one is up, and retries after a back-off.
            n.run(6);
            for id in [3, 4, 5] {
                assert!(n.connected(id, O), "{id} not reconnected");
                assert!(
                    n.states(id).iter().all(|(s, _)| !s.is_terminal()),
                    "{id}: {:?}",
                    n.states(id)
                );
            }
            // One of them took the freed direct slot; the other is relayed.
            let direct: Vec<u32> = [3, 4].into_iter().filter(|&i| n.via(i).is_none()).collect();
            assert_eq!(direct.len(), 1, "{direct:?}");
            assert_eq!(n.nodes[&O].viewer_count(), 1);
            // 3 kept relaying to 5 while it re-routed (5 never re-requested).
            assert_eq!(n.via(5), Some(3));
            assert!(!n.states(5).iter().any(|(s, _)| *s == WatchState::Rerouting));
            // The re-request avoided the relay that left.
            let avoided = n
                .tunnel_sent(4, O)
                .iter()
                .any(|m| matches!(m, RelayMsg::Watch { avoid, .. } if avoid.contains(&2)))
                || n.tunnel_sent(3, O)
                    .iter()
                    .any(|m| matches!(m, RelayMsg::Watch { avoid, .. } if avoid.contains(&2)));
            assert!(avoided);
        }

        #[test]
        fn relay_bye_and_unwatch_reroute_children() {
            let mut n = tree();
            n.m(2).unwatch(O, SCREEN);
            n.pump();
            // 2's children got Bye and re-route; its hub is dropped.
            assert_eq!(n.nodes[&2].backend().dropped_hubs, vec![(O, SCREEN)]);
            assert_eq!(n.nodes[&2].relay_count(), 0);
            n.run(4);
            for id in [3, 4, 5] {
                assert!(n.connected(id, O), "{id}");
            }
            assert!(!n.nodes[&2].is_watching(O, SCREEN));
        }

        #[test]
        fn origin_stopping_ends_everyone_without_rerequests() {
            let mut n = tree();
            n.share(O, SCREEN, false);
            n.roster();
            n.pump();
            let before = n.sent.len();
            n.run(5);
            for id in 2..=5 {
                assert!(!n.nodes[&id].is_watching(O, SCREEN), "{id}");
                let st = n.states(id);
                assert_eq!(
                    st.last().map(|s| s.0.clone()),
                    Some(WatchState::Ended),
                    "{id}"
                );
            }
            assert!(
                n.sent[before..]
                    .iter()
                    .all(|(_, _, s)| !matches!(s, Signal::Watch { .. })
                        && !matches!(rp::decode_tunnel(s), Some(RelayMsg::Watch { .. }))),
                "{:?}",
                &n.sent[before..]
            );
        }

        #[test]
        fn origin_leaving_ends_relayed_viewers() {
            let mut n = tree();
            n.leave(O);
            n.run(3);
            for id in 2..=5 {
                assert!(!n.nodes[&id].is_watching(O, SCREEN), "{id}");
                assert_eq!(n.nodes[&id].relay_count(), 0);
            }
        }

        #[test]
        fn crashed_relay_app_reroutes_at_once() {
            let mut n = tree();
            n.no_app.insert(2);
            n.roster();
            n.pump();
            for id in [3, 4] {
                assert!(
                    n.states(id).contains(&(WatchState::Rerouting, None)),
                    "{id}"
                );
            }
            n.run(6);
            assert!(n.connected(3, O) && n.connected(4, O));
            // Never back to the relay whose app is gone.
            assert_ne!(n.via(3), Some(2));
            assert_ne!(n.via(4), Some(2));
        }

        #[test]
        fn stalled_relay_reparents_without_bye_to_children() {
            let mut n = tree();
            // Room for 3 directly once it leaves its parent.
            n.m(O).set_max_viewers(2);
            n.stalled.insert(3);
            let before = n.sent.len();
            n.run(31);
            n.stalled.remove(&3);
            n.run(3);
            // 3 left its parent 2 (Bye to 2) but kept 5.
            assert!(
                n.sent[before..]
                    .iter()
                    .any(|(f, t, s)| *f == 3 && *t == 2 && matches!(s, Signal::Bye { .. }))
            );
            assert!(
                !n.sent[before..]
                    .iter()
                    .any(|(f, t, s)| *f == 3 && *t == 5 && matches!(s, Signal::Bye { .. }))
            );
            assert_eq!(n.via(5), Some(3));
            assert!(n.connected(3, O));
            assert_eq!(n.via(3), None);
            assert!(n.states(5).iter().all(|(s, _)| !s.is_terminal()));
        }

        #[test]
        fn relay_capacity_lowered_ends_surplus_with_bye() {
            let mut n = tree();
            let byes = |n: &Net| {
                n.sent
                    .iter()
                    .filter(|(f, t, s)| {
                        *f == 2 && [3, 4].contains(t) && matches!(s, Signal::Bye { .. })
                    })
                    .count()
            };
            n.m(2).set_relay_capacity(1);
            n.pump();
            assert_eq!(n.nodes[&2].relay_count(), 1);
            assert_eq!(byes(&n), 1);
            n.m(2).set_relay_capacity(0);
            n.pump();
            assert_eq!(n.nodes[&2].relay_count(), 0);
            assert_eq!(byes(&n), 2);
            // The cut children look for another way (not a failure).
            for id in [3, 4] {
                assert!(
                    n.states(id).contains(&(WatchState::Rerouting, None)),
                    "{id}"
                );
            }
        }

        #[test]
        fn legacy_origin_gets_one_probe_and_the_reject_stands() {
            let mut n = Net::new();
            // An old app: no relay protocol (answers tunnel messages with Bye).
            n.add(
                O,
                P2pConfig {
                    max_viewers: 1,
                    policy: DirectPolicy::Allowed,
                    ..P2pConfig::default()
                },
            );
            n.add(2, relay_cfg(4, 2));
            n.add(3, relay_cfg(4, 2));
            n.share(O, SCREEN, true);
            n.roster();
            n.watch(2, O);
            assert!(n.connected(2, O));
            n.watch(3, O);
            n.advance(Duration::from_secs(1));
            // One probe, answered with Bye{0}; the reject is shown.
            let probes = n.tunnel_sent(3, O);
            assert_eq!(probes.len(), 1, "{probes:?}");
            assert!(
                n.sent
                    .iter()
                    .any(|(f, t, s)| *f == O && *t == 3 && *s == Signal::Bye { sid: 0 })
            );
            assert_eq!(
                n.states(3).last().map(|s| s.0.clone()),
                Some(WatchState::Rejected(RejectReason::TooManyViewers))
            );
            // No tunnel message to the old app afterwards.
            n.watch(3, O);
            n.advance(Duration::from_secs(10));
            assert_eq!(n.tunnel_sent(3, O).len(), 1);
            // The old app never saw an SDP attribute it could not handle?
            // (It saw 2's Answer with the attribute: tolerated, see rtc tests.)
        }

        #[test]
        fn silent_probe_times_out_as_legacy() {
            let mut n = Net::new();
            n.add(
                O,
                P2pConfig {
                    max_viewers: 1,
                    policy: DirectPolicy::Allowed,
                    ..P2pConfig::default()
                },
            );
            n.add(2, relay_cfg(4, 2));
            n.add(3, relay_cfg(4, 2));
            n.share(O, SCREEN, true);
            n.roster();
            n.watch(2, O);
            n.drop.insert((O, 3));
            n.watch(3, O);
            // The reject was lost too: after 8 s without any answer, 3 probes.
            n.advance(Duration::from_secs(9));
            assert_eq!(n.tunnel_sent(3, O).len(), 1);
            assert!(n.nodes[&3].is_watching(O, SCREEN));
            // The probe got no answer either: legacy; the watch goes on until
            // its own timeout.
            n.advance(Duration::from_secs(9));
            assert_eq!(n.nodes[&3].speaks_relay(O), Some(false));
            n.run(30);
            assert!(!n.nodes[&3].is_watching(O, SCREEN));
            assert_eq!(n.tunnel_sent(3, O).len(), 1);
        }

        #[test]
        fn new_app_never_answers_a_tunnel_message_with_bye() {
            let mut n = Net::new();
            n.add(O, relay_cfg(1, 2));
            n.add(2, relay_cfg(1, 2));
            let garbage = Signal::Answer {
                sid: 0,
                sdp: "mvid-relay:1:{nonsense".into(),
            };
            let now = n.now;
            n.m(O).on_signal(2, &garbage, now);
            n.m(O).on_signal(
                2,
                &rp::encode_tunnel(&RelayMsg::RelayReject {
                    sid: 99,
                    reason: RelayRefusal::Full,
                }),
                now,
            );
            assert!(drain(n.m(O)).is_empty());
        }

        #[test]
        fn watch_with_sid_zero_is_rejected() {
            let mut n = Net::new();
            n.add(O, relay_cfg(4, 2));
            n.share(O, SCREEN, true);
            let now = n.now;
            n.m(O).on_signal(
                2,
                &Signal::Watch {
                    sid: 0,
                    kind: SCREEN,
                },
                now,
            );
            n.m(O).on_signal(
                2,
                &rp::encode_tunnel(&RelayMsg::RelayWatch {
                    sid: 0,
                    origin: 9,
                    kind: SCREEN,
                    depth: 2,
                    cap: 0,
                    serving: 0,
                    height: 0,
                }),
                now,
            );
            let o = drain(n.m(O));
            assert_eq!(
                replies(&o),
                vec![
                    (
                        2,
                        Signal::Reject {
                            sid: 0,
                            reason: RejectReason::Other
                        }
                    ),
                    (
                        2,
                        Signal::Reject {
                            sid: 0,
                            reason: RejectReason::Other
                        }
                    )
                ]
            );
            assert!(n.nodes[&O].sessions.is_empty());
            assert!(n.nodes[&O].backend().calls.is_empty());
        }

        #[test]
        fn redirects_from_strangers_are_ignored() {
            let mut n = tree();
            n.add(6, relay_cfg(4, 2));
            n.add(7, relay_cfg(4, 2));
            n.roster();
            n.drop.insert((O, 6)); // O's own answers do not arrive
            n.watch(6, O);
            let sid = n.nodes[&6].watches[&(O, SCREEN)].cur.unwrap().1;
            let redirect = |via| {
                rp::encode_tunnel(&RelayMsg::Redirect {
                    sid,
                    kind: SCREEN,
                    origin: O,
                    via,
                    depth: 2,
                })
            };
            let now = n.now;
            // From someone else than the origin.
            n.m(6).on_signal(7, &redirect(7), now);
            // From the origin, but naming a non-member / the origin / itself.
            n.m(6).on_signal(O, &redirect(42), now);
            n.m(6).on_signal(O, &redirect(O), now);
            n.m(6).on_signal(O, &redirect(6), now);
            assert_eq!(n.nodes[&6].watches[&(O, SCREEN)].cur, Some((O, sid)));
            // A legitimate one is followed.
            n.m(6).on_signal(O, &redirect(4), now);
            assert_eq!(n.nodes[&6].watches[&(O, SCREEN)].cur.map(|c| c.0), Some(4));
        }

        #[test]
        fn relay_without_consent_refuses_without_prompting() {
            let mut n = tree();
            let now = n.now;
            n.m(2).set_policy(DirectPolicy::Ask, now);
            n.pump();
            n.m(2).on_signal(
                6,
                &rp::encode_tunnel(&RelayMsg::RelayWatch {
                    sid: 77,
                    origin: O,
                    kind: SCREEN,
                    depth: 2,
                    cap: 0,
                    serving: 0,
                    height: 0,
                }),
                now,
            );
            let o = drain(n.m(2));
            assert!(consent_requests(&o).is_empty(), "a relay never prompts");
            let refusals: Vec<RelayMsg> = o
                .iter()
                .filter_map(|x| match x {
                    P2pOutput::RelayReply { signal, .. } => rp::decode_tunnel(signal),
                    _ => None,
                })
                .collect();
            assert_eq!(
                refusals,
                vec![RelayMsg::RelayReject {
                    sid: 77,
                    reason: RelayRefusal::NotRelaying
                }]
            );
        }

        #[test]
        fn full_origin_redirects_while_its_consent_prompt_is_open() {
            let mut n = tree();
            let now = n.now;
            n.m(O).set_policy(DirectPolicy::Ask, now);
            n.add(6, relay_cfg(4, 2));
            n.roster();
            n.watch(6, O);
            n.advance(Duration::from_secs(1));
            assert!(n.connected(6, O));
            assert!(n.via(6).is_some());
            assert!(n.nodes[&O].held_requests().is_empty());
        }

        /// Make `id` wait for an answer to a `RelayWatch` it sent to
        /// `relay` (as if the origin had redirected it there).
        fn ask(n: &mut Net, id: u32, relay: u32) -> Sid {
            let now = n.now;
            let m = n.m(id);
            m.watches.insert((O, SCREEN), WatchIntent::new());
            let sid = m.next_sid();
            let key = SessionKey {
                peer: relay,
                sid,
                role: Role::Viewer,
            };
            m.sessions.insert(
                key,
                Session::new(
                    SCREEN,
                    Phase::AwaitOffer,
                    now + Duration::from_secs(20),
                    Some(O),
                ),
            );
            m.mark_relay(O, None);
            if let Some(w) = m.watches.get_mut(&(O, SCREEN)) {
                w.cur = Some((relay, sid));
                w.req = Req::Ask;
            }
            sid
        }

        #[test]
        fn relay_refusal_reroutes_with_avoid() {
            let mut n = tree();
            n.add(6, relay_cfg(4, 2));
            n.roster();
            let sid = ask(&mut n, 6, 4);
            let now = n.now;
            n.m(6).on_signal(
                4,
                &rp::encode_tunnel(&RelayMsg::RelayReject {
                    sid,
                    reason: RelayRefusal::Full,
                }),
                now,
            );
            n.pump();
            // Never connected: shown as still requesting, not re-routing.
            let st = n.states(6);
            assert!(st.contains(&(WatchState::Requesting, None)), "{st:?}");
            assert!(!st.iter().any(|(s, _)| *s == WatchState::Rerouting));
            n.run(3);
            assert!(n.connected(6, O));
            assert_ne!(n.via(6), Some(4));
            assert!(
                n.tunnel_sent(6, O)
                    .iter()
                    .any(|m| matches!(m, RelayMsg::Watch { avoid, .. } if avoid == &vec![4]))
            );
        }

        #[test]
        fn own_share_and_relaying_do_not_disturb_each_other() {
            let mut n = tree();
            // 2 also shares its own screen; 3 watches it directly while
            // watching O's screen through 2.
            n.share(2, SCREEN, true);
            n.roster();
            n.watch(3, 2);
            assert!(n.connected(3, 2));
            assert!(n.connected(3, O));
            assert_eq!(n.nodes[&2].viewer_count(), 1);
            assert_eq!(n.nodes[&2].relay_count(), 2);
            // 2 stops its own share: its relay children stay.
            n.share(2, SCREEN, false);
            n.roster();
            n.pump();
            assert_eq!(n.nodes[&2].viewer_count(), 0);
            assert_eq!(n.nodes[&2].relay_count(), 2);
            assert!(n.connected(3, O));
            assert_eq!(n.via(3), Some(2));
            assert!(!n.nodes[&3].is_watching(2, SCREEN));
        }

        #[test]
        fn redirect_to_child_when_relay_is_full() {
            let mut n = tree();
            // Ask 2 (full: 3, 4) directly, as if O's view were stale.
            n.add(6, relay_cfg(4, 2));
            n.roster();
            let sid = ask(&mut n, 6, 2);
            let now = n.now;
            n.m(2).on_signal(
                6,
                &rp::encode_tunnel(&RelayMsg::RelayWatch {
                    sid,
                    origin: O,
                    kind: SCREEN,
                    depth: 2,
                    cap: 0,
                    serving: 0,
                    height: 0,
                }),
                now,
            );
            n.pump();
            n.run(2);
            assert!(n.connected(6, O));
            let via = n.via(6).unwrap();
            assert!(
                [3, 4].contains(&via),
                "redirected to a child of 2, got {via}"
            );
        }

        #[test]
        fn reservations_keep_one_member_from_booking_all_slots() {
            let mut n = tree();
            // 6 asks O again and again (never following the redirect).
            n.add(6, relay_cfg(4, 2));
            n.add(7, relay_cfg(4, 2));
            n.roster();
            let now = n.now;
            for sid in 100..110 {
                n.m(O).on_signal(
                    6,
                    &rp::encode_tunnel(&RelayMsg::Watch {
                        sid,
                        kind: SCREEN,
                        cap: 0,
                        serving: 0,
                        height: 0,
                        avoid: vec![],
                    }),
                    now,
                );
            }
            drain(n.m(O));
            // 7 still gets a relay.
            n.watch(7, O);
            n.run(2);
            assert!(n.connected(7, O));
        }

        fn relayed_at_origin(n: &Net) -> usize {
            n.nodes[&O]
                .trees
                .get(&SCREEN)
                .map_or(0, |t| t.relayed_count())
        }

        #[test]
        fn relayed_viewer_whose_app_goes_is_dropped_by_the_origin_at_once() {
            let mut n = tree();
            n.run(5);
            assert_eq!(relayed_at_origin(&n), 3);
            // 5 (through 3) quits its app but stays in the channel.
            n.no_app.insert(5);
            n.roster();
            n.pump();
            assert_eq!(relayed_at_origin(&n), 2);
            assert!(n.nodes[&O].trees[&SCREEN].node(5).is_none());
            assert_eq!(n.nodes[&O].last_relayed, 2);
            // 3's slot is free again for the origin.
            n.run(3);
            let now = n.now;
            assert_eq!(n.nodes[&O].trees[&SCREEN].spare(3, 9, now), 2);
        }

        #[test]
        fn relayed_viewer_shutting_down_tells_the_origin() {
            let mut n = tree();
            n.run(5);
            let before = n.sent.len();
            n.m(5).shutdown();
            n.pump();
            assert!(
                n.sent[before..].iter().any(|(f, t, s)| *f == 5
                    && *t == O
                    && matches!(
                        rp::decode_tunnel(s),
                        Some(RelayMsg::Status { parent: None, .. })
                    )),
                "{:?}",
                &n.sent[before..]
            );
            assert_eq!(relayed_at_origin(&n), 2);
            assert!(n.nodes[&O].trees[&SCREEN].node(5).is_none());
        }

        #[test]
        fn relayed_watch_ending_without_unwatch_tells_the_origin() {
            let mut n = tree();
            n.run(5);
            // 5's watch ends without `unwatch` (as when its re-request
            // budget runs out or a final reject comes).
            let before = n.sent.len();
            n.m(5)
                .finish_watch(O, SCREEN, WatchState::Rejected(RejectReason::Other));
            n.pump();
            assert!(n.sent[before..].iter().any(|(f, t, s)| *f == 5
                && *t == O
                && matches!(
                    rp::decode_tunnel(s),
                    Some(RelayMsg::Status { parent: None, .. })
                )));
            assert_eq!(relayed_at_origin(&n), 2);
            // A direct viewer ending sends no such Status (the origin's own
            // session keeps it).
            let before = n.sent.len();
            n.m(2)
                .finish_watch(O, SCREEN, WatchState::Rejected(RejectReason::Other));
            n.pump();
            assert!(!n.sent[before..].iter().any(|(f, t, s)| *f == 2
                && *t == O
                && matches!(
                    rp::decode_tunnel(s),
                    Some(RelayMsg::Status { parent: None, .. })
                )));
        }

        #[test]
        fn reset_sends_nothing() {
            let mut n = tree();
            n.run(5);
            let before = n.sent.len();
            n.m(5).reset();
            n.pump();
            assert!(
                n.sent[before..].iter().all(|(f, _, _)| *f != 5),
                "{:?}",
                &n.sent[before..]
            );
        }

        #[test]
        fn origin_uses_the_latest_status_cap_not_the_answer() {
            let mut n = Net::new();
            n.add(O, relay_cfg(1, 2));
            n.add(2, relay_cfg(4, 2));
            n.add(3, relay_cfg(4, 2));
            n.share(O, SCREEN, true);
            n.roster();
            n.watch(2, O);
            n.run(5);
            assert!(n.connected(2, O));
            // 2 stops relaying; its Status (cap 0) reaches O.
            n.m(2).set_relay_capacity(0);
            n.run(3);
            let before = n.sent.len();
            n.watch(3, O);
            n.run(15);
            // O never sends 3 to 2, and 3 learns it is full.
            assert!(
                !n.sent[before..].iter().any(|(f, t, s)| *f == O
                    && *t == 3
                    && matches!(rp::decode_tunnel(s), Some(RelayMsg::Redirect { .. }))),
                "{:?}",
                &n.sent[before..]
            );
            assert!(n.tunnel_sent(3, 2).is_empty(), "{:?}", n.tunnel_sent(3, 2));
            assert!(!n.nodes[&3].is_watching(O, SCREEN));
        }

        #[test]
        fn sharing_keeps_running_relays_but_accepts_no_more() {
            let mut n = tree();
            assert_eq!(n.nodes[&2].relay_count(), 2);
            n.share(2, StreamKind::Camera, true);
            n.roster();
            n.pump();
            // Running children are not cut off...
            assert_eq!(n.nodes[&2].relay_count(), 2);
            // ...but 2 now offers no free slot.
            assert_eq!(n.nodes[&2].stream_cap(O, SCREEN), 1);
            assert_eq!(n.nodes[&2].effective_cap(), 1);
        }

        #[test]
        fn unchanged_child_status_does_not_make_the_parent_resend() {
            let mut n = tree();
            n.run(10);
            let s = n.nodes[&2].watches[&(O, SCREEN)].status_sent;
            // 3's periodic refresh with nothing new.
            n.m(3).mark_status_dirty(O, SCREEN);
            n.run(4);
            assert!(!n.nodes[&2].watches[&(O, SCREEN)].status_dirty);
            assert_eq!(n.nodes[&2].watches[&(O, SCREEN)].status_sent, s);
        }
    }
}
