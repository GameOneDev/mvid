//! The bridge's protocol logic, without I/O.
//!
//! [`Core`] consumes Mumble events (with a view of the state mirror) and
//! produces plugin-data packets ([`Core::poll_transmit`]) and LiveKit removals
//! ([`Core::take_removals`]). The connection loop in [`crate::runner`] feeds
//! it and performs the I/O; tests drive it directly.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mvid_mumble::{State, User};
use mvid_proto::frame::{self, FLAG_NEED_ACK};
use mvid_proto::pacer::PacerConfig;
use mvid_proto::transport::{Event, Packet, Transport, TransportConfig};
use mvid_proto::{PROTOCOL_VERSION, Signal};
use tracing::{debug, info, warn};

use crate::announce::{JoinBatcher, MAX_RECEIVERS_PER_MESSAGE, announce_targets, chunk_receivers};
use crate::enforce::{Verdict, check_participant, removals_for_user};
use crate::request::{Denial, RateLimiter, public_key, validate_request, validate_subject};
use crate::rooms::Removal;
use crate::shared::Shared;
use crate::token::{TokenMinter, TokenSubject};

/// How often rate-limiter and tracker state is pruned.
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_secs(60);

/// Data ids the bridge accepts. Everything else (peer-to-peer signalling,
/// ACKs, junk) is dropped before it reaches the transport.
const ACCEPTED_DATA_IDS: [&str; 2] = ["mvid/tok-req", "mvid/hello"];

/// How long a token reply is remembered so client retransmissions of the
/// same request (same `req` and key) are recognised.
const REPLY_MEMORY: Duration = Duration::from_secs(60);

/// Retransmissions of one request answered without charging the rate limit
/// (mvid-app sends a request at most 1 + 3 times).
const MAX_FREE_RETRIES: u8 = 3;

/// A session that probed with `Hello` (or was announced to as a joiner) is
/// not sent another `BridgeHello` because of a probe within this time.
const HELLO_ANSWER_INTERVAL: Duration = Duration::from_secs(30);

/// A token or token-error reply sent for (session, req).
#[derive(Debug)]
struct ReplyRecord {
    pk: Vec<u8>,
    msg_id: u32,
    at: Instant,
    free_retries: u8,
}

/// Tuning for [`Core`].
#[derive(Debug, Clone)]
pub struct CoreConfig {
    /// LiveKit URL sent in `BridgeHello` and `Token`.
    pub public_url: String,
    /// Period of the announcement to everyone.
    pub announce_interval: Duration,
    /// Joiner batching window.
    pub join_window: Duration,
    /// Outbound pacing (must stay under Murmur's plugin message limit).
    pub pacer: PacerConfig,
    /// Token requests per session per minute.
    pub token_requests_per_minute: u32,
    /// Token requests are refused (silently, without charging the rate
    /// limit; clients retry) while more than this many packets wait in the
    /// outbound queue.
    pub max_queued_packets: usize,
}

impl CoreConfig {
    /// Builds the core configuration from the bridge config.
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        let b = &cfg.bridge;
        Self {
            public_url: cfg.livekit.public_url.clone(),
            announce_interval: b.announce_interval(),
            join_window: b.join_batch_window(),
            pacer: PacerConfig {
                rate: b.pacer_rate,
                burst: b.pacer_burst,
                // The bridge never sends reliably, so the pacer never backs
                // off (Murmur's drops are silent; there is no feedback to
                // adapt to). The configured values must therefore be at or
                // below the server's limits; see `Config::validate`.
                min_rate: b.pacer_rate,
                min_burst: b.pacer_burst,
                ..PacerConfig::default()
            },
            token_requests_per_minute: b.token_requests_per_minute,
            // About ten seconds of sending: a reply queued behind more than
            // that would arrive after the client gave up.
            max_queued_packets: ((b.pacer_rate * 10.0).ceil() as usize).clamp(16, 64),
        }
    }
}

/// Sans-IO bridge logic for one Mumble server (survives reconnects).
pub struct Core {
    cfg: CoreConfig,
    shared: Arc<Shared>,
    minter: TokenMinter,
    transport: Transport,
    limiter: RateLimiter,
    batcher: JoinBatcher,
    own_session: Option<u32>,
    synced: bool,
    next_announce: Option<Instant>,
    next_housekeeping: Instant,
    removals: Vec<Removal>,
    /// Recent token replies by (session, req).
    replies: HashMap<(u32, u32), ReplyRecord>,
    /// Message ids of token replies still waiting in the outbound queue.
    unsent: HashSet<u32>,
    /// When each session was last announced to as a joiner or probe sender.
    hello_answered: HashMap<u32, Instant>,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("own_session", &self.own_session)
            .field("synced", &self.synced)
            .field("queued", &self.transport.queued())
            .finish_non_exhaustive()
    }
}

fn transport_seed() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32).rotate_left(16))
        .unwrap_or(1)
}

impl Core {
    /// Creates the core.
    pub fn new(cfg: CoreConfig, shared: Arc<Shared>, minter: TokenMinter, now: Instant) -> Self {
        let tcfg = TransportConfig {
            pacer: cfg.pacer,
            ..TransportConfig::default()
        };
        Self {
            transport: Transport::new(tcfg, transport_seed(), now),
            limiter: RateLimiter::new(cfg.token_requests_per_minute, Duration::from_secs(60)),
            batcher: JoinBatcher::new(cfg.join_window),
            cfg,
            shared,
            minter,
            own_session: None,
            synced: false,
            next_announce: None,
            next_housekeeping: now + HOUSEKEEPING_INTERVAL,
            removals: Vec::new(),
            replies: HashMap::new(),
            unsent: HashSet::new(),
            hello_answered: HashMap::new(),
        }
    }

    /// Whether the current connection is synced.
    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// `ServerSync` received: announce to everyone and reconcile rooms that
    /// were joined while we were disconnected.
    pub fn on_synced(&mut self, state: &State, now: Instant) {
        self.own_session = state.session;
        self.synced = true;
        self.batcher.clear();
        self.announce_all(state, now);
        self.next_announce = Some(now + self.cfg.announce_interval);

        let pairs = self.shared.tracker().joined_pairs();
        let mut removed = 0usize;
        for (identity, room) in pairs {
            let verdict = check_participant(
                Some(state),
                self.shared.server_key(),
                self.shared.policy(),
                &room,
                &identity,
            );
            if let Verdict::Remove(reason) = verdict {
                // The pair stays tracked until LiveKit confirms the removal.
                self.removals.push(Removal {
                    room,
                    identity,
                    reason,
                });
                removed += 1;
            }
        }
        info!(session = ?state.session, users = state.users.len(), stale_participants = removed, "synced with Mumble");
    }

    /// A user appeared or changed (`state` already reflects the change).
    pub fn on_user_updated(
        &mut self,
        user: &User,
        previous_channel: Option<u32>,
        is_new: bool,
        now: Instant,
    ) {
        if !self.synced || Some(user.session) == self.own_session {
            return;
        }
        if is_new {
            debug!(session = user.session, name = %user.name, "user joined; queueing announcement");
            self.batcher.add(user.session, now);
            // Its plugin probes everyone in its channel right after joining;
            // the joiner announcement already answers that.
            self.hello_answered.insert(user.session, now);
        }
        if let Some(prev) = previous_channel.filter(|p| *p != user.channel_id) {
            let hash = user.hash.as_deref().unwrap_or("");
            let removals = removals_for_user(
                &mut self.shared.tracker(),
                self.shared.server_key(),
                user.session,
                hash,
                Some(user.channel_id),
                Some(prev),
            );
            debug!(
                session = user.session,
                from = prev,
                to = user.channel_id,
                removals = removals.len(),
                "user changed channel"
            );
            self.removals.extend(removals);
        }
    }

    /// A user left.
    pub fn on_user_removed(&mut self, session: u32, user: Option<&User>, _now: Instant) {
        self.batcher.remove(session);
        self.limiter.forget(session);
        self.transport.forget_peer(session);
        self.hello_answered.remove(&session);
        let unsent = &mut self.unsent;
        self.replies.retain(|(s, _), r| {
            if *s == session {
                unsent.remove(&r.msg_id);
            }
            *s != session
        });
        if !self.synced || Some(session) == self.own_session {
            return;
        }
        let hash = user.and_then(|u| u.hash.as_deref()).unwrap_or("");
        let removals = removals_for_user(
            &mut self.shared.tracker(),
            self.shared.server_key(),
            session,
            hash,
            None,
            user.map(|u| u.channel_id),
        );
        self.removals.extend(removals);
    }

    /// Plugin data from `sender` (stamped by the server).
    pub fn on_plugin_data(
        &mut self,
        state: &State,
        sender: u32,
        data_id: &str,
        data: &[u8],
        now: Instant,
    ) {
        if Some(sender) == self.own_session || !ACCEPTED_DATA_IDS.contains(&data_id) {
            return;
        }
        // Nothing the bridge receives needs a transport ACK (token requests
        // and hellos are unreliable), and ACKs would share the bridge's small
        // outbound budget with token replies and announcements: anyone could
        // starve those by sending frames with the ACK flag. Clear the flag so
        // the transport never queues an ACK.
        let mut owned;
        let data = match data.get(1) {
            Some(flags) if flags & FLAG_NEED_ACK != 0 => {
                owned = data.to_vec();
                owned[1] &= !FLAG_NEED_ACK;
                &owned[..]
            }
            _ => data,
        };
        self.transport.on_packet(sender, data_id, data, now);
        self.drain_events(state, now);
    }

    fn drain_events(&mut self, state: &State, now: Instant) {
        while let Some(ev) = self.transport.poll_event() {
            match ev {
                Event::Received { from, signal } => self.on_signal(state, from, signal, now),
                Event::Delivered { .. } => {}
                Event::Failed { msg_id, receivers } => {
                    debug!(msg_id, ?receivers, "reliable message failed");
                }
            }
        }
    }

    fn on_signal(&mut self, state: &State, from: u32, signal: Signal, now: Instant) {
        match signal {
            Signal::TokenRequest { req, pk } => self.on_token_request(state, from, req, &pk, now),
            // A probe (the sender's plugin just started, synced or moved
            // into our channel) or an app that just connected to its plugin:
            // either may have missed earlier announcements.
            Signal::Hello { reply, app, .. } if !reply || app => {
                self.on_hello_probe(state, from, now)
            }
            other => debug!(
                from,
                data_id = other.data_id(),
                "ignoring signal not meant for the bridge"
            ),
        }
    }

    fn on_hello_probe(&mut self, state: &State, from: u32, now: Instant) {
        if !self.synced || !state.users.contains_key(&from) {
            return;
        }
        if self
            .hello_answered
            .get(&from)
            .is_some_and(|t| now.saturating_duration_since(*t) < HELLO_ANSWER_INTERVAL)
        {
            return;
        }
        if self.transport.queued() > self.cfg.max_queued_packets / 2 {
            return;
        }
        debug!(session = from, "hello probe; queueing announcement");
        self.hello_answered.insert(from, now);
        // Batched with joiners: one message for everyone probing at once.
        self.batcher.add(from, now);
    }

    fn on_token_request(&mut self, state: &State, from: u32, req: u32, pk: &[u8], now: Instant) {
        if !self.synced {
            return;
        }
        // A retransmission of a request we already answered (the client did
        // not get the reply, or it is still queued here)?
        let mut free = false;
        if let Some(prev) = self.replies.get_mut(&(from, req))
            && prev.pk == pk
            && now.saturating_duration_since(prev.at) < REPLY_MEMORY
        {
            if self.unsent.contains(&prev.msg_id) {
                debug!(
                    session = from,
                    req, "token request retransmitted; reply still queued"
                );
                return;
            }
            if prev.free_retries < MAX_FREE_RETRIES {
                prev.free_retries += 1;
                free = true;
            }
        }
        if self.transport.queued() > self.cfg.max_queued_packets {
            // Dropped silently and not charged: the client retries.
            info!(
                session = from,
                req,
                reason = Denial::Busy.reason(),
                "token request refused"
            );
            return;
        }
        let validated = if free {
            validate_subject(state, from, self.shared.policy())
        } else {
            validate_request(state, from, self.shared.policy(), &mut self.limiter, now)
        };
        // Retransmissions of a rate-limited request must stay charged, so
        // that reply is not remembered.
        let mut remember = true;
        let reply = match validated.and_then(|subject| {
            let pk = public_key(pk)?;
            self.issue_token(req, pk, &subject, now)
        }) {
            Ok(signal) => signal,
            Err(denial) => {
                info!(
                    session = from,
                    req,
                    reason = denial.reason(),
                    "token request refused"
                );
                if !denial.should_reply() {
                    return;
                }
                remember = !matches!(denial, Denial::RateLimited { .. });
                Signal::TokenError {
                    req,
                    reason: denial.reason().to_string(),
                }
            }
        };
        match self.transport.send(vec![from], &reply, false, now) {
            Ok(msg_id) => {
                self.unsent.insert(msg_id);
                if !remember {
                    return;
                }
                let record = self
                    .replies
                    .entry((from, req))
                    .or_insert_with(|| ReplyRecord {
                        pk: pk.to_vec(),
                        msg_id,
                        at: now,
                        free_retries: 0,
                    });
                if record.pk != pk || now.saturating_duration_since(record.at) >= REPLY_MEMORY {
                    // The same `req` with another key (or much later) is a new
                    // request.
                    *record = ReplyRecord {
                        pk: pk.to_vec(),
                        msg_id,
                        at: now,
                        free_retries: 0,
                    };
                } else {
                    record.msg_id = msg_id;
                }
            }
            Err(e) => warn!(session = from, error = %e, "cannot send token reply"),
        }
    }

    fn issue_token(
        &mut self,
        req: u32,
        pk: &[u8; 32],
        subject: &TokenSubject,
        now: Instant,
    ) -> Result<Signal, Denial> {
        let token = self
            .minter
            .mint(self.shared.server_key(), subject)
            .map_err(|e| {
                warn!(error = %e, "minting LiveKit token failed");
                Denial::Internal
            })?;
        let sealed = mvid_proto::seal::seal(pk.as_slice(), token.jwt.as_bytes()).map_err(|e| {
            warn!(error = %e, "sealing token failed");
            Denial::Internal
        })?;
        self.shared
            .tracker()
            .token_issued(&token.identity, &token.room, now);
        info!(session = subject.session, name = %subject.name, room = %token.room, identity = %token.identity, "issued LiveKit token");
        Ok(Signal::Token {
            req,
            url: self.cfg.public_url.clone(),
            room: token.room,
            identity: token.identity,
            sealed,
            exp: token.exp,
        })
    }

    fn bridge_hello(&self) -> Signal {
        Signal::BridgeHello {
            v: PROTOCOL_VERSION,
            url: self.cfg.public_url.clone(),
        }
    }

    fn send_hello(&mut self, receivers: &[u32], now: Instant) {
        let hello = self.bridge_hello();
        for chunk in chunk_receivers(receivers, MAX_RECEIVERS_PER_MESSAGE) {
            // Never reliable: users without the plugin never ACK.
            if let Err(e) = self.transport.send(chunk, &hello, false, now) {
                warn!(error = %e, "cannot queue bridge announcement");
            }
        }
    }

    fn announce_all(&mut self, state: &State, now: Instant) {
        let targets = announce_targets(state.users.keys().copied(), self.own_session);
        debug!(receivers = targets.len(), "announcing bridge to everyone");
        self.send_hello(&targets, now);
    }

    /// Timers: retransmits, joiner batches, periodic announcements,
    /// housekeeping. `state` is `None` while not synced.
    pub fn handle_timeout(&mut self, state: Option<&State>, now: Instant) {
        self.transport.handle_timeout(now);
        if let Some(st) = state {
            self.drain_events(st, now);
        }
        if let (true, Some(st)) = (self.synced, state) {
            if self.next_announce.is_some_and(|t| t <= now) {
                self.batcher.clear();
                self.announce_all(st, now);
                self.next_announce = Some(now + self.cfg.announce_interval);
            } else if let Some(batch) = self.batcher.poll(now) {
                let present: Vec<u32> = batch
                    .into_iter()
                    .filter(|s| st.users.contains_key(s))
                    .collect();
                if !present.is_empty() {
                    debug!(receivers = ?present, "announcing bridge to joiners");
                    self.send_hello(&present, now);
                }
            }
        }
        if now >= self.next_housekeeping {
            self.next_housekeeping = now + HOUSEKEEPING_INTERVAL;
            self.limiter.prune(now);
            let unsent = &mut self.unsent;
            self.replies.retain(|_, r| {
                let keep = now.saturating_duration_since(r.at) < REPLY_MEMORY;
                if !keep {
                    unsent.remove(&r.msg_id);
                }
                keep
            });
            self.hello_answered
                .retain(|_, t| now.saturating_duration_since(*t) < HELLO_ANSWER_INTERVAL);
            self.shared
                .tracker()
                .prune(now, self.minter.ttl() + Duration::from_secs(60));
        }
    }

    /// Next packet to send, if the pacer allows.
    pub fn poll_transmit(&mut self, now: Instant) -> Option<Packet> {
        let p = self.transport.poll_transmit(now)?;
        if !self.unsent.is_empty()
            && let Ok((hdr, _)) = frame::parse_chunk(&p.data)
            && hdr.idx + 1 == hdr.total
        {
            self.unsent.remove(&hdr.msg_id);
        }
        Some(p)
    }

    /// When [`Self::handle_timeout`] / [`Self::poll_transmit`] should run next.
    pub fn poll_timeout(&mut self, now: Instant) -> Instant {
        let mut t = self.next_housekeeping;
        for c in [
            self.transport.poll_timeout(now),
            self.batcher.deadline(),
            self.next_announce,
        ]
        .into_iter()
        .flatten()
        {
            t = t.min(c);
        }
        t
    }

    /// LiveKit removals decided since the last call.
    pub fn take_removals(&mut self) -> Vec<Removal> {
        std::mem::take(&mut self.removals)
    }

    /// The Mumble connection ended.
    pub fn on_disconnected(&mut self, now: Instant) {
        self.synced = false;
        self.own_session = None;
        self.next_announce = None;
        self.batcher.clear();
        self.transport.reset(now);
        self.replies.clear();
        self.unsent.clear();
        self.hello_answered.clear();
    }

    /// Packets waiting for the pacer (diagnostics).
    pub fn queued(&self) -> usize {
        self.transport.queued()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChannelRef, Secret};
    use crate::request::ChannelPolicy;
    use crate::request::tests::state_with;
    use crate::rooms::{RecordingRooms, execute_removal};
    use livekit_api::access_token::TokenVerifier;
    use mvid_proto::seal::EphemeralKey;

    const H: &str = "0123456789abcdef0123456789abcdef01234567";
    const URL: &str = "wss://sfu.example.org";

    fn fast_pacer() -> PacerConfig {
        PacerConfig {
            rate: 1000.0,
            burst: 1000.0,
            min_rate: 1000.0,
            min_burst: 1000.0,
            recover_after: 1,
        }
    }

    fn core_with(policy: ChannelPolicy) -> (Core, Arc<Shared>) {
        let shared = Arc::new(Shared::new("key", policy));
        let cfg = CoreConfig {
            public_url: URL.into(),
            announce_interval: Duration::from_secs(300),
            join_window: Duration::from_secs(2),
            pacer: fast_pacer(),
            token_requests_per_minute: 6,
            max_queued_packets: 64,
        };
        let minter = TokenMinter::new("APIkey", Secret::new("topsecret"), Duration::from_secs(120));
        (
            Core::new(cfg, shared.clone(), minter, Instant::now()),
            shared,
        )
    }

    /// The client side: encodes requests and decodes what the bridge sent.
    struct Peer {
        session: u32,
        t: Transport,
    }

    impl Peer {
        fn new(session: u32) -> Self {
            let cfg = TransportConfig {
                pacer: fast_pacer(),
                ..Default::default()
            };
            Self {
                session,
                t: Transport::new(cfg, 7000 + session, Instant::now()),
            }
        }

        fn send_to_core(&mut self, core: &mut Core, st: &State, sig: &Signal, now: Instant) {
            self.t.send(vec![1], sig, false, now).unwrap();
            while let Some(p) = self.t.poll_transmit(now) {
                core.on_plugin_data(st, self.session, p.data_id, &p.data, now);
            }
        }

        fn receive(&mut self, packets: &[Packet], now: Instant) -> Vec<Signal> {
            for p in packets
                .iter()
                .filter(|p| p.receivers.contains(&self.session))
            {
                self.t.on_packet(1, p.data_id, &p.data, now);
            }
            let mut out = vec![];
            while let Some(Event::Received { signal, .. }) = self.t.poll_event() {
                out.push(signal);
            }
            out
        }
    }

    fn drain(core: &mut Core, now: Instant) -> Vec<Packet> {
        std::iter::from_fn(|| core.poll_transmit(now)).collect()
    }

    #[test]
    fn announces_to_everyone_on_sync_in_one_message() {
        let (mut core, _) = core_with(ChannelPolicy::default());
        let st = state_with(&[(5, "A", 0, None), (6, "B", 7, None), (8, "C", 9, None)]);
        let now = Instant::now();
        core.on_synced(&st, now);
        let pkts = drain(&mut core, now);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].receivers, vec![5, 6, 8]);
        assert_eq!(pkts[0].data_id, "mvid/bridge-hello");
        let got = Peer::new(6).receive(&pkts, now);
        assert_eq!(
            got,
            vec![Signal::BridgeHello {
                v: PROTOCOL_VERSION,
                url: URL.into()
            }]
        );
    }

    #[test]
    fn announce_chunks_large_servers_and_repeats_periodically() {
        let (mut core, _) = core_with(ChannelPolicy::default());
        let users: Vec<(u32, &str, u32, Option<&str>)> =
            (10..260).map(|s| (s, "u", 0, None)).collect();
        let st = state_with(&users);
        let t0 = Instant::now();
        core.on_synced(&st, t0);
        let pkts = drain(&mut core, t0);
        assert_eq!(
            pkts.iter().map(|p| p.receivers.len()).collect::<Vec<_>>(),
            vec![100, 100, 50]
        );

        assert!(core.poll_timeout(t0) <= t0 + Duration::from_secs(300));
        core.handle_timeout(Some(&st), t0 + Duration::from_secs(299));
        assert!(drain(&mut core, t0 + Duration::from_secs(299)).is_empty());
        let t1 = t0 + Duration::from_secs(300);
        core.handle_timeout(Some(&st), t1);
        assert_eq!(drain(&mut core, t1).len(), 3);
    }

    #[test]
    fn batches_joiners() {
        let (mut core, _) = core_with(ChannelPolicy::default());
        let mut st = state_with(&[(5, "A", 0, None)]);
        let t0 = Instant::now();
        core.on_synced(&st, t0);
        drain(&mut core, t0);
        for (i, s) in [20u32, 21, 22].into_iter().enumerate() {
            st.users.insert(
                s,
                User {
                    session: s,
                    name: format!("n{s}"),
                    ..Default::default()
                },
            );
            let u = st.users[&s].clone();
            core.on_user_updated(&u, None, true, t0 + Duration::from_millis(400 * i as u64));
        }
        // 22 leaves before the window closes.
        let u22 = st.users.remove(&22);
        core.on_user_removed(22, u22.as_ref(), t0);
        assert_eq!(core.poll_timeout(t0), t0 + Duration::from_secs(2));
        core.handle_timeout(Some(&st), t0 + Duration::from_millis(1500));
        assert!(drain(&mut core, t0).is_empty());
        let t1 = t0 + Duration::from_secs(2);
        core.handle_timeout(Some(&st), t1);
        let pkts = drain(&mut core, t1);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].receivers, vec![20, 21]);
    }

    #[test]
    fn token_request_end_to_end_with_sealed_jwt() {
        let (mut core, shared) = core_with(ChannelPolicy::default());
        let st = state_with(&[(5, "Alice", 7, Some(H))]);
        let now = Instant::now();
        core.on_synced(&st, now);
        drain(&mut core, now);

        let key = EphemeralKey::generate();
        let mut alice = Peer::new(5);
        alice.send_to_core(
            &mut core,
            &st,
            &Signal::TokenRequest {
                req: 77,
                pk: key.public_bytes(),
            },
            now,
        );
        let pkts = drain(&mut core, now);
        assert!(
            pkts.iter()
                .all(|p| p.receivers == vec![5] && p.data_id == "mvid/tok")
        );
        let got = alice.receive(&pkts, now);
        let [
            Signal::Token {
                req,
                url,
                room,
                identity,
                sealed,
                exp,
            },
        ] = got.as_slice()
        else {
            panic!("expected one token, got {got:?}");
        };
        assert_eq!(*req, 77);
        assert_eq!(url, URL);
        assert_eq!(room, "mvid-key-ch7");
        assert_eq!(identity, &format!("s5-{H}"));
        let jwt = String::from_utf8(key.open(sealed).expect("opens with the app's key")).unwrap();
        let claims = TokenVerifier::with_api_key("APIkey", "topsecret")
            .verify(&jwt)
            .unwrap();
        assert_eq!(claims.sub, *identity);
        assert_eq!(claims.name, "Alice");
        assert_eq!(claims.video.room, *room);
        assert_eq!(claims.exp as u64, *exp);
        // Another key cannot open it.
        assert!(EphemeralKey::generate().open(sealed).is_err());
        // The issued token is tracked.
        assert!(shared.tracker().contains(identity, room));
    }

    #[test]
    fn token_errors_and_rate_limit() {
        let (mut core, _) = core_with(ChannelPolicy::new(Some(vec![ChannelRef::Id(0)])));
        let st = state_with(&[
            (5, "A", 0, Some(H)),
            (6, "B", 7, Some(H)),
            (7, "C", 0, None),
        ]);
        let now = Instant::now();
        core.on_synced(&st, now);
        drain(&mut core, now);

        let mut b = Peer::new(6);
        b.send_to_core(
            &mut core,
            &st,
            &Signal::TokenRequest {
                req: 1,
                pk: vec![0; 32],
            },
            now,
        );
        let got = b.receive(&drain(&mut core, now), now);
        assert_eq!(
            got,
            vec![Signal::TokenError {
                req: 1,
                reason: "channel_not_allowed".into()
            }]
        );

        let mut a = Peer::new(5);
        a.send_to_core(
            &mut core,
            &st,
            &Signal::TokenRequest {
                req: 2,
                pk: vec![0; 5],
            },
            now,
        );
        let got = a.receive(&drain(&mut core, now), now);
        assert_eq!(
            got,
            vec![Signal::TokenError {
                req: 2,
                reason: "bad_public_key".into()
            }]
        );

        // Five valid requests fill the window of 6 per minute (the bad-key one counted too).
        let pk = EphemeralKey::generate().public_bytes();
        for req in 3..=8 {
            a.send_to_core(
                &mut core,
                &st,
                &Signal::TokenRequest {
                    req,
                    pk: pk.clone(),
                },
                now,
            );
        }
        let got = a.receive(&drain(&mut core, now), now);
        assert_eq!(
            got.iter()
                .filter(|s| matches!(s, Signal::Token { .. }))
                .count(),
            5
        );
        assert_eq!(
            got.last(),
            Some(&Signal::TokenError {
                req: 8,
                reason: "rate_limited".into()
            })
        );
        // Further requests in the same window get no reply at all.
        a.send_to_core(
            &mut core,
            &st,
            &Signal::TokenRequest {
                req: 9,
                pk: pk.clone(),
            },
            now,
        );
        assert!(drain(&mut core, now).is_empty());

        // No certificate.
        let mut c = Peer::new(7);
        c.send_to_core(
            &mut core,
            &st,
            &Signal::TokenRequest {
                req: 12,
                pk: pk.clone(),
            },
            now,
        );
        let got = c.receive(&drain(&mut core, now), now);
        assert_eq!(
            got,
            vec![Signal::TokenError {
                req: 12,
                reason: "cert_required".into()
            }]
        );

        // Unknown sender.
        let mut ghost = Peer::new(99);
        ghost.send_to_core(&mut core, &st, &Signal::TokenRequest { req: 10, pk }, now);
        let got = ghost.receive(&drain(&mut core, now), now);
        assert_eq!(
            got,
            vec![Signal::TokenError {
                req: 10,
                reason: "unknown_session".into()
            }]
        );
    }

    #[tokio::test]
    async fn channel_change_removes_from_old_room() {
        let (mut core, shared) = core_with(ChannelPolicy::default());
        let mut st = state_with(&[(5, "Alice", 7, Some(H))]);
        let now = Instant::now();
        core.on_synced(&st, now);
        drain(&mut core, now);
        shared
            .tracker()
            .joined(&format!("s5-{H}"), "mvid-key-ch7", now);

        // Alice moves 7 -> 9.
        let u = st.users.get_mut(&5).unwrap();
        u.channel_id = 9;
        let u = u.clone();
        core.on_user_updated(&u, Some(7), false, now);
        let removals = core.take_removals();
        let rooms = RecordingRooms::default();
        for r in &removals {
            execute_removal(&rooms, r).await.unwrap();
        }
        assert_eq!(
            rooms.calls(),
            vec![("mvid-key-ch7".to_string(), format!("s5-{H}"))]
        );
        assert!(
            !shared
                .tracker()
                .contains(&format!("s5-{H}"), "mvid-key-ch7")
        );

        // Non-channel updates (e.g. mute) remove nothing.
        core.on_user_updated(&u, None, false, now);
        assert!(core.take_removals().is_empty());

        // Leaving removes from the current room too.
        let gone = st.users.remove(&5);
        core.on_user_removed(5, gone.as_ref(), now);
        let removals = core.take_removals();
        assert_eq!(removals.len(), 1);
        assert_eq!(removals[0].room, "mvid-key-ch9");
    }

    #[test]
    fn reconcile_after_reconnect() {
        let (mut core, shared) = core_with(ChannelPolicy::default());
        let now = Instant::now();
        // Joined while the bridge was disconnected: one valid, one stale.
        shared
            .tracker()
            .joined(&format!("s5-{H}"), "mvid-key-ch7", now);
        shared.tracker().joined("s6-nocert", "mvid-key-ch7", now);
        let st = state_with(&[(5, "Alice", 7, Some(H)), (6, "Bob", 0, None)]);
        core.on_synced(&st, now);
        let removals = core.take_removals();
        assert_eq!(removals.len(), 1);
        assert_eq!(removals[0].identity, "s6-nocert");
        assert!(
            shared
                .tracker()
                .contains(&format!("s5-{H}"), "mvid-key-ch7")
        );
    }

    #[test]
    fn ignores_before_sync_and_resets_on_disconnect() {
        let (mut core, _) = core_with(ChannelPolicy::default());
        let st = state_with(&[(5, "A", 0, None)]);
        let now = Instant::now();
        let mut a = Peer::new(5);
        a.send_to_core(
            &mut core,
            &st,
            &Signal::TokenRequest {
                req: 1,
                pk: vec![0; 32],
            },
            now,
        );
        assert!(drain(&mut core, now).is_empty());
        core.on_synced(&st, now);
        core.on_disconnected(now);
        assert_eq!(core.queued(), 0);
        assert!(!core.is_synced());
    }

    fn core_cfg(pacer: PacerConfig, max_queued: usize) -> (Core, Arc<Shared>) {
        let shared = Arc::new(Shared::new("key", ChannelPolicy::default()));
        let cfg = CoreConfig {
            public_url: URL.into(),
            announce_interval: Duration::from_secs(300),
            join_window: Duration::from_secs(2),
            pacer,
            token_requests_per_minute: 6,
            max_queued_packets: max_queued,
        };
        let minter = TokenMinter::new("APIkey", Secret::new("topsecret"), Duration::from_secs(120));
        (
            Core::new(cfg, shared.clone(), minter, Instant::now()),
            shared,
        )
    }

    fn fixed_pacer(rate: f64, burst: f64) -> PacerConfig {
        PacerConfig {
            rate,
            burst,
            min_rate: rate,
            min_burst: burst,
            ..PacerConfig::default()
        }
    }

    fn tok_req(req: u32, pk: &[u8]) -> Signal {
        Signal::TokenRequest {
            req,
            pk: pk.to_vec(),
        }
    }

    #[test]
    fn accepted_data_ids_match_signals() {
        assert_eq!(ACCEPTED_DATA_IDS[0], tok_req(0, &[]).data_id());
        let hello = Signal::Hello {
            v: PROTOCOL_VERSION,
            caps: Default::default(),
            reply: false,
            app: false,
        };
        assert_eq!(ACCEPTED_DATA_IDS[1], hello.data_id());
    }

    /// Regression: frames with the NEED_ACK flag from any user made the
    /// bridge queue ACKs ahead of everything else, so three senders within
    /// Murmur's per-user limit starved token replies indefinitely.
    #[test]
    fn ack_flagged_flood_does_not_starve_token_replies() {
        let (mut core, _) = core_cfg(fixed_pacer(2.0, 8.0), 20);
        let mut users: Vec<(u32, &str, u32, Option<&str>)> = vec![(5, "Victim", 7, Some(H))];
        users.extend([10u32, 11, 12].map(|s| (s, "x", 7, Some(H))));
        let st = state_with(&users);
        let t0 = Instant::now();
        core.on_synced(&st, t0);
        drain(&mut core, t0);

        let garbage = frame::chunk(b"garbage", 1, true).unwrap().remove(0);
        let mut attackers: Vec<Transport> = (0..3)
            .map(|i| {
                Transport::new(
                    TransportConfig {
                        pacer: fast_pacer(),
                        ..Default::default()
                    },
                    900 + i,
                    t0,
                )
            })
            .collect();
        let key = EphemeralKey::generate();
        let mut victim = Peer::new(5);
        let mut sent = Vec::new();
        let mut msg_id = 1u32;
        for step in 0..120u64 {
            let now = t0 + Duration::from_millis(250 * step);
            for (i, sender) in [10u32, 11, 12].into_iter().enumerate() {
                // Undecodable bodies and reliable (ACK-requesting) hellos.
                msg_id += 1;
                let mut g = garbage.clone();
                g[2..6].copy_from_slice(&msg_id.to_be_bytes());
                core.on_plugin_data(&st, sender, "mvid/tok-req", &g, now);
                core.on_plugin_data(&st, sender, "mvid/sig", &g, now);
                let hello = Signal::Hello {
                    v: PROTOCOL_VERSION,
                    caps: Default::default(),
                    reply: true,
                    app: false,
                };
                attackers[i].send(vec![1], &hello, true, now).unwrap();
                while let Some(p) = attackers[i].poll_transmit(now) {
                    core.on_plugin_data(&st, sender, p.data_id, &p.data, now);
                }
            }
            if step == 20 {
                victim.send_to_core(&mut core, &st, &tok_req(3, &key.public_bytes()), now);
            }
            core.handle_timeout(Some(&st), now);
            sent.extend(drain(&mut core, now).into_iter().map(|p| (now, p)));
        }
        assert!(
            sent.iter().all(|(_, p)| p.data_id != "mvid/ack"),
            "the bridge must not send ACKs"
        );
        let token_at: Vec<Instant> = sent
            .iter()
            .filter(|(_, p)| p.data_id == "mvid/tok" && p.receivers == vec![5])
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(token_at, vec![t0 + Duration::from_millis(250 * 20)]);
        let pkts: Vec<Packet> = sent.into_iter().map(|(_, p)| p).collect();
        assert!(matches!(
            victim.receive(&pkts, t0).as_slice(),
            [Signal::Token { req: 3, .. }]
        ));
    }

    #[test]
    fn retransmitted_requests_are_answered_without_charging_the_limit() {
        let (mut core, _) = core_with(ChannelPolicy::default());
        let st = state_with(&[(5, "A", 7, Some(H))]);
        let now = Instant::now();
        core.on_synced(&st, now);
        drain(&mut core, now);
        let pk = EphemeralKey::generate().public_bytes();
        let mut a = Peer::new(5);
        // The original plus three retransmissions (replies lost on the way).
        for _ in 0..4 {
            a.send_to_core(&mut core, &st, &tok_req(1, &pk), now);
            let got = a.receive(&drain(&mut core, now), now);
            assert!(matches!(got.as_slice(), [Signal::Token { req: 1, .. }]));
        }
        // Only the original was charged: five more requests fit in 6/min.
        for req in 2..=6 {
            a.send_to_core(&mut core, &st, &tok_req(req, &pk), now);
        }
        let got = a.receive(&drain(&mut core, now), now);
        assert_eq!(got.len(), 5);
        assert!(got.iter().all(|s| matches!(s, Signal::Token { .. })));
        a.send_to_core(&mut core, &st, &tok_req(7, &pk), now);
        assert_eq!(
            a.receive(&drain(&mut core, now), now),
            vec![Signal::TokenError {
                req: 7,
                reason: "rate_limited".into()
            }]
        );
        // Retransmitting the rate-limited request does not get it answered.
        for _ in 0..3 {
            a.send_to_core(&mut core, &st, &tok_req(7, &pk), now);
            assert!(drain(&mut core, now).is_empty());
        }
        // A "retransmission" with another key is a new request (and charged).
        a.send_to_core(
            &mut core,
            &st,
            &tok_req(1, &EphemeralKey::generate().public_bytes()),
            now,
        );
        assert!(drain(&mut core, now).is_empty());
    }

    #[test]
    fn retransmission_while_reply_is_queued_is_not_duplicated() {
        let (mut core, _) = core_cfg(fixed_pacer(0.01, 1.0), 64);
        let st = state_with(&[(5, "A", 7, Some(H))]);
        let t0 = Instant::now();
        core.on_synced(&st, t0);
        assert_eq!(drain(&mut core, t0).len(), 1); // the hello used the burst
        let pk = EphemeralKey::generate().public_bytes();
        let mut a = Peer::new(5);
        a.send_to_core(&mut core, &st, &tok_req(1, &pk), t0);
        assert_eq!(core.queued(), 1);
        a.send_to_core(
            &mut core,
            &st,
            &tok_req(1, &pk),
            t0 + Duration::from_secs(3),
        );
        assert_eq!(core.queued(), 1);
        // Once sent, a further retransmission is answered again.
        let t1 = t0 + Duration::from_secs(100);
        let got = a.receive(&drain(&mut core, t1), t1);
        assert!(matches!(got.as_slice(), [Signal::Token { req: 1, .. }]));
        a.send_to_core(&mut core, &st, &tok_req(1, &pk), t1);
        assert_eq!(core.queued(), 1);
    }

    #[test]
    fn busy_drops_are_not_charged() {
        let (mut core, _) = core_cfg(fixed_pacer(0.01, 1.0), 1);
        let users: Vec<(u32, &str, u32, Option<&str>)> =
            (10..260).map(|s| (s, "u", 7, Some(H))).collect();
        let st = state_with(&users);
        let t0 = Instant::now();
        core.on_synced(&st, t0); // three hello messages queued; one fits the burst
        drain(&mut core, t0);
        assert_eq!(core.queued(), 2);
        let pk = EphemeralKey::generate().public_bytes();
        let mut a = Peer::new(10);
        for req in 0..10 {
            a.send_to_core(&mut core, &st, &tok_req(req, &pk), t0);
        }
        assert_eq!(core.queued(), 2);
        assert_eq!(core.limiter.tracked(), 0);
    }

    #[test]
    fn hello_probes_get_a_batched_bridge_hello() {
        let (mut core, _) = core_with(ChannelPolicy::default());
        let mut st = state_with(&[(5, "A", 0, Some(H)), (6, "B", 0, Some(H))]);
        let t0 = Instant::now();
        core.on_synced(&st, t0);
        drain(&mut core, t0);
        let probe = |reply, app| Signal::Hello {
            v: PROTOCOL_VERSION,
            caps: Default::default(),
            reply,
            app,
        };
        let mut a = Peer::new(5);
        let mut b = Peer::new(6);
        // 5's plugin starts (probe); 6's app connects (reply + app flag).
        a.send_to_core(&mut core, &st, &probe(false, false), t0);
        b.send_to_core(&mut core, &st, &probe(true, true), t0);
        assert!(drain(&mut core, t0).is_empty());
        let t1 = t0 + Duration::from_secs(2);
        core.handle_timeout(Some(&st), t1);
        let pkts = drain(&mut core, t1);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].receivers, vec![5, 6]);
        assert!(matches!(
            a.receive(&pkts, t1).as_slice(),
            [Signal::BridgeHello { .. }]
        ));

        // Not again within the answer interval; plain replies never.
        let t2 = t1 + Duration::from_secs(5);
        a.send_to_core(&mut core, &st, &probe(false, false), t2);
        b.send_to_core(&mut core, &st, &probe(true, false), t2);
        core.handle_timeout(Some(&st), t2 + Duration::from_secs(3));
        assert!(drain(&mut core, t2 + Duration::from_secs(3)).is_empty());

        // A joiner's own probe is covered by the joiner announcement.
        st.users.insert(
            8,
            User {
                session: 8,
                name: "C".into(),
                hash: Some(H.into()),
                ..Default::default()
            },
        );
        let t3 = t2 + Duration::from_secs(10);
        let u = st.users[&8].clone();
        core.on_user_updated(&u, None, true, t3);
        core.handle_timeout(Some(&st), t3 + Duration::from_secs(2));
        assert_eq!(drain(&mut core, t3 + Duration::from_secs(2)).len(), 1);
        let mut c = Peer::new(8);
        let t4 = t3 + Duration::from_secs(4);
        c.send_to_core(&mut core, &st, &probe(false, false), t4);
        core.handle_timeout(Some(&st), t4 + Duration::from_secs(2));
        assert!(drain(&mut core, t4 + Duration::from_secs(2)).is_empty());
    }
}
