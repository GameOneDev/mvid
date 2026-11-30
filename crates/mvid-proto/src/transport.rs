//! Sans-IO reliable transport over Mumble plugin data.
//!
//! Mumble plugin messages are tiny (≤1000 B), rate limited per user, and
//! dropped silently when over the limit. This transport adds:
//!
//! * chunking + reassembly ([`crate::frame`]),
//! * pacing ([`crate::pacer`]) — one token per Mumble message, regardless of
//!   how many receivers it is addressed to,
//! * optional reliability: per-receiver ACKs, retransmission with exponential
//!   backoff, and duplicate suppression,
//! * adaptive back-off when retransmits indicate we exceeded the server limit.
//!
//! The owner drives it: feed received plugin data with [`Transport::on_packet`],
//! queue messages with [`Transport::send`], pull wire packets with
//! [`Transport::poll_transmit`], call [`Transport::handle_timeout`] at
//! [`Transport::poll_timeout`], and drain [`Transport::poll_event`].
//!
//! Only send reliable messages to peers known to run mvid (they answered a
//! `Hello`): a peer without the plugin never ACKs, which would needlessly push
//! the pacer into back-off.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::frame::{self, Reassembler};
use crate::pacer::{Pacer, PacerConfig};
use crate::{DATA_ID_PREFIX, ProtoError, Signal};

#[derive(Debug, Clone, Copy)]
pub struct TransportConfig {
    pub pacer: PacerConfig,
    /// First retransmit timeout, doubled on each retry.
    pub retransmit_base: Duration,
    /// Give up after this many retransmits.
    pub max_retries: u8,
    /// How long received message ids are remembered for duplicate suppression.
    pub dedupe_ttl: Duration,
    /// Max ids in one Ack message.
    pub max_ack_ids: usize,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            pacer: PacerConfig::default(),
            retransmit_base: Duration::from_millis(1500),
            max_retries: 4,
            dedupe_ttl: Duration::from_secs(120),
            max_ack_ids: 64,
        }
    }
}

/// One Mumble plugin message to hand to `sendData` (or a protobuf
/// `PluginDataTransmission`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub receivers: Vec<u32>,
    pub data_id: &'static str,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A complete, de-duplicated signal from `from` (Mumble session id).
    Received { from: u32, signal: Signal },
    /// Every receiver acknowledged reliable message `msg_id`.
    Delivered { msg_id: u32 },
    /// Gave up on `msg_id` for these receivers.
    Failed { msg_id: u32, receivers: Vec<u32> },
}

struct Queued {
    packet: Packet,
    /// Set on the last chunk of a reliable message so the retransmit timer
    /// starts only once it actually left.
    arm_msg: Option<u32>,
}

struct Inflight {
    data_id: &'static str,
    chunks: Vec<Vec<u8>>,
    pending: BTreeSet<u32>,
    attempts: u8,
    next_retry: Option<Instant>,
    retransmitted: bool,
}

pub struct Transport {
    cfg: TransportConfig,
    pacer: Pacer,
    next_id: u32,
    acks: VecDeque<(u32, Vec<u32>)>,
    outq: VecDeque<Queued>,
    inflight: HashMap<u32, Inflight>,
    reasm: Reassembler,
    seen: HashMap<(u32, u32), Instant>,
    events: VecDeque<Event>,
}

impl Transport {
    /// `seed` should differ across restarts (e.g. derived from the clock) so
    /// message ids from a previous run are not mistaken for duplicates.
    pub fn new(cfg: TransportConfig, seed: u32, now: Instant) -> Self {
        Self {
            pacer: Pacer::new(cfg.pacer, now),
            cfg,
            next_id: seed.max(1),
            acks: VecDeque::new(),
            outq: VecDeque::new(),
            inflight: HashMap::new(),
            reasm: Reassembler::new(),
            seen: HashMap::new(),
            events: VecDeque::new(),
        }
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    /// Queue `signal` for `receivers`. Returns the message id.
    pub fn send(
        &mut self,
        receivers: Vec<u32>,
        signal: &Signal,
        reliable: bool,
        now: Instant,
    ) -> Result<u32, ProtoError> {
        let _ = now;
        let mut receivers = receivers;
        receivers.sort_unstable();
        receivers.dedup();
        if receivers.is_empty() {
            return Err(ProtoError::NoReceivers);
        }
        let body = frame::encode_signal(signal)?;
        let id = self.alloc_id();
        let chunks = frame::chunk(&body, id, reliable)?;
        let data_id = signal.data_id();
        let n = chunks.len();
        for (i, c) in chunks.iter().enumerate() {
            self.outq.push_back(Queued {
                packet: Packet {
                    receivers: receivers.clone(),
                    data_id,
                    data: c.clone(),
                },
                arm_msg: (reliable && i + 1 == n).then_some(id),
            });
        }
        if reliable {
            self.inflight.insert(
                id,
                Inflight {
                    data_id,
                    chunks,
                    pending: receivers.into_iter().collect(),
                    attempts: 0,
                    next_retry: None,
                    retransmitted: false,
                },
            );
        }
        Ok(id)
    }

    /// Feed one received Mumble plugin message. Non-mvid data ids are ignored.
    pub fn on_packet(&mut self, sender: u32, data_id: &str, data: &[u8], now: Instant) {
        if !data_id.starts_with(DATA_ID_PREFIX) {
            return;
        }
        let Ok((hdr, chunk)) = frame::parse_chunk(data) else {
            return;
        };
        let Some(msg) = self.reasm.push(sender, hdr, chunk, now) else {
            return;
        };
        if msg.need_ack {
            self.queue_ack(sender, msg.msg_id);
        }
        if self.seen.contains_key(&(sender, msg.msg_id)) {
            return;
        }
        let Ok(signal) = frame::decode_signal(&msg.body) else {
            return;
        };
        self.seen.insert((sender, msg.msg_id), now);
        if self.seen.len() > 4096 {
            let ttl = self.cfg.dedupe_ttl / 4;
            self.seen.retain(|_, t| now.duration_since(*t) < ttl);
        }
        match signal {
            Signal::Ack { ids } => self.on_ack(sender, &ids),
            signal => self.events.push_back(Event::Received {
                from: sender,
                signal,
            }),
        }
    }

    fn queue_ack(&mut self, to: u32, id: u32) {
        if let Some((_, ids)) = self
            .acks
            .iter_mut()
            .find(|(peer, ids)| *peer == to && ids.len() < self.cfg.max_ack_ids)
        {
            if !ids.contains(&id) {
                ids.push(id);
            }
        } else {
            self.acks.push_back((to, vec![id]));
        }
    }

    fn on_ack(&mut self, from: u32, ids: &[u32]) {
        for id in ids {
            let done = match self.inflight.get_mut(id) {
                Some(inf) => {
                    inf.pending.remove(&from);
                    inf.pending.is_empty()
                }
                None => false,
            };
            if done {
                let inf = self.inflight.remove(id).expect("present");
                if !inf.retransmitted {
                    self.pacer.on_success();
                }
                self.events.push_back(Event::Delivered { msg_id: *id });
            }
        }
    }

    /// Next packet to send, if the pacer allows one now. ACKs go first.
    pub fn poll_transmit(&mut self, now: Instant) -> Option<Packet> {
        if self.acks.is_empty() && self.outq.is_empty() {
            return None;
        }
        if !self.pacer.try_take(now) {
            return None;
        }
        if let Some((to, ids)) = self.acks.pop_front() {
            let sig = Signal::Ack { ids };
            let body = frame::encode_signal(&sig).ok()?;
            let id = self.alloc_id();
            let mut chunks = frame::chunk(&body, id, false).ok()?;
            debug_assert_eq!(chunks.len(), 1);
            return Some(Packet {
                receivers: vec![to],
                data_id: sig.data_id(),
                data: chunks.swap_remove(0),
            });
        }
        let q = self.outq.pop_front()?;
        if let Some(inf) = q.arm_msg.and_then(|id| self.inflight.get_mut(&id)) {
            let backoff = self.cfg.retransmit_base * 2u32.pow(inf.attempts as u32);
            inf.next_retry = Some(now + backoff);
        }
        Some(q.packet)
    }

    /// Process timers: retransmits, reassembly and dedupe expiry.
    pub fn handle_timeout(&mut self, now: Instant) {
        let due: Vec<u32> = self
            .inflight
            .iter()
            .filter(|(_, inf)| inf.next_retry.is_some_and(|t| t <= now))
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            let inf = self.inflight.get_mut(&id).expect("present");
            if inf.attempts >= self.cfg.max_retries {
                let inf = self.inflight.remove(&id).expect("present");
                self.events.push_back(Event::Failed {
                    msg_id: id,
                    receivers: inf.pending.into_iter().collect(),
                });
                continue;
            }
            inf.attempts += 1;
            inf.retransmitted = true;
            inf.next_retry = None;
            let receivers: Vec<u32> = inf.pending.iter().copied().collect();
            let n = inf.chunks.len();
            let data_id = inf.data_id;
            let chunks = inf.chunks.clone();
            self.pacer.on_loss();
            for (i, c) in chunks.into_iter().enumerate() {
                self.outq.push_back(Queued {
                    packet: Packet {
                        receivers: receivers.clone(),
                        data_id,
                        data: c,
                    },
                    arm_msg: (i + 1 == n).then_some(id),
                });
            }
        }
        self.reasm.expire(now);
        let ttl = self.cfg.dedupe_ttl;
        self.seen.retain(|_, t| now.duration_since(*t) < ttl);
    }

    /// When [`Self::handle_timeout`] or [`Self::poll_transmit`] should next run.
    pub fn poll_timeout(&mut self, now: Instant) -> Option<Instant> {
        let mut t: Option<Instant> = None;
        let mut take = |c: Instant| t = Some(t.map_or(c, |x| x.min(c)));
        if !self.acks.is_empty() || !self.outq.is_empty() {
            take(self.pacer.next_ready(now));
        }
        for inf in self.inflight.values() {
            if let Some(r) = inf.next_retry {
                take(r);
            }
        }
        if let Some(d) = self.reasm.earliest_deadline() {
            take(d);
        }
        if let Some(oldest) = self.seen.values().min() {
            take(*oldest + self.cfg.dedupe_ttl);
        }
        t
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// A user left: stop waiting on them and drop their partial state.
    pub fn forget_peer(&mut self, session: u32) {
        self.reasm.forget_sender(session);
        self.seen.retain(|(s, _), _| *s != session);
        self.acks.retain(|(to, _)| *to != session);
        let mut done = vec![];
        for (id, inf) in self.inflight.iter_mut() {
            inf.pending.remove(&session);
            if inf.pending.is_empty() {
                done.push(*id);
            }
        }
        for id in done {
            self.inflight.remove(&id);
        }
        for q in self.outq.iter_mut() {
            q.packet.receivers.retain(|r| *r != session);
        }
        self.outq.retain(|q| !q.packet.receivers.is_empty());
    }

    /// Disconnected from the server: drop everything except the id counter.
    pub fn reset(&mut self, now: Instant) {
        self.acks.clear();
        self.outq.clear();
        self.inflight.clear();
        self.reasm = Reassembler::new();
        self.seen.clear();
        self.events.clear();
        self.pacer = Pacer::new(self.cfg.pacer, now);
    }

    /// Number of queued wire packets (for diagnostics / tests).
    pub fn queued(&self) -> usize {
        self.acks.len() + self.outq.len()
    }

    pub fn pacer(&self) -> &Pacer {
        &self.pacer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StreamKind;

    /// Pump packets from `a` to `b` (and back) with a lossy link.
    fn pump(
        a: &mut (u32, Transport),
        b: &mut (u32, Transport),
        now: Instant,
        drop: &mut dyn FnMut(&Packet) -> bool,
    ) {
        for _ in 0..1000 {
            let m1 = flow(a, b, now, drop);
            let m2 = flow(b, a, now, drop);
            if !m1 && !m2 {
                break;
            }
        }
    }

    fn flow(
        src: &mut (u32, Transport),
        dst: &mut (u32, Transport),
        now: Instant,
        drop: &mut dyn FnMut(&Packet) -> bool,
    ) -> bool {
        let mut moved = false;
        while let Some(p) = src.1.poll_transmit(now) {
            moved = true;
            assert!(p.data.len() <= crate::MUMBLE_MAX_DATA_LENGTH);
            if p.receivers.contains(&dst.0) && !drop(&p) {
                dst.1.on_packet(src.0, p.data_id, &p.data, now);
            }
        }
        moved
    }

    fn sdp_offer() -> Signal {
        let mut sdp = String::new();
        for i in 0..80 {
            sdp.push_str(&format!(
                "a=candidate:{i} 1 udp {} 10.0.{}.{} {} typ host\r\n",
                2122260223u64 - i * 977,
                i % 7,
                i * 3 % 250,
                40000 + i * 91
            ));
        }
        Signal::Offer {
            sid: 1,
            kind: StreamKind::Camera,
            sdp,
        }
    }

    fn fast_cfg() -> TransportConfig {
        TransportConfig {
            pacer: PacerConfig {
                rate: 1000.0,
                burst: 1000.0,
                min_rate: 1000.0,
                min_burst: 1000.0,
                recover_after: 1,
            },
            ..Default::default()
        }
    }

    #[test]
    fn reliable_delivery_with_loss_and_retransmit() {
        let t0 = Instant::now();
        let mut a = (1u32, Transport::new(fast_cfg(), 100, t0));
        let mut b = (2u32, Transport::new(fast_cfg(), 900, t0));
        let sig = sdp_offer();
        let id = a.1.send(vec![2], &sig, true, t0).unwrap();

        // First transmission: drop everything a sends.
        let mut drop_all_from_a = |p: &Packet| p.data_id == "mvid/sig";
        pump(&mut a, &mut b, t0, &mut drop_all_from_a);
        assert!(b.1.poll_event().is_none());

        // Retransmit after timeout; now deliver.
        let t1 = t0 + Duration::from_secs(2);
        a.1.handle_timeout(t1);
        let mut no_drop = |_: &Packet| false;
        pump(&mut a, &mut b, t1, &mut no_drop);
        assert_eq!(
            b.1.poll_event(),
            Some(Event::Received {
                from: 1,
                signal: sig.clone()
            })
        );
        assert_eq!(a.1.poll_event(), Some(Event::Delivered { msg_id: id }));

        // A late duplicate retransmit is suppressed at b but still ACKed.
        let t2 = t1 + Duration::from_secs(10);
        a.1.handle_timeout(t2);
        pump(&mut a, &mut b, t2, &mut no_drop);
        assert!(b.1.poll_event().is_none());
    }

    #[test]
    fn duplicate_suppression_when_ack_lost() {
        let t0 = Instant::now();
        let mut a = (1u32, Transport::new(fast_cfg(), 100, t0));
        let mut b = (2u32, Transport::new(fast_cfg(), 900, t0));
        a.1.send(vec![2], &Signal::Bye { sid: 9 }, true, t0)
            .unwrap();
        let mut drop_acks = |p: &Packet| p.data_id == "mvid/ack";
        pump(&mut a, &mut b, t0, &mut drop_acks);
        assert!(matches!(b.1.poll_event(), Some(Event::Received { .. })));
        let t1 = t0 + Duration::from_secs(2);
        a.1.handle_timeout(t1);
        let mut no_drop = |_: &Packet| false;
        pump(&mut a, &mut b, t1, &mut no_drop);
        assert!(b.1.poll_event().is_none(), "duplicate must be suppressed");
        assert!(matches!(a.1.poll_event(), Some(Event::Delivered { .. })));
    }

    #[test]
    fn gives_up_after_max_retries() {
        let t0 = Instant::now();
        let mut a = Transport::new(fast_cfg(), 1, t0);
        let id = a
            .send(vec![5, 6], &Signal::Bye { sid: 1 }, true, t0)
            .unwrap();
        let mut t = t0;
        for _ in 0..20 {
            while a.poll_transmit(t).is_some() {}
            t += Duration::from_secs(60);
            a.handle_timeout(t);
        }
        let mut failed = None;
        while let Some(e) = a.poll_event() {
            if let Event::Failed { msg_id, receivers } = e {
                failed = Some((msg_id, receivers));
            }
        }
        assert_eq!(failed, Some((id, vec![5, 6])));
    }

    #[test]
    fn multi_receiver_partial_ack_retransmits_only_to_missing() {
        let t0 = Instant::now();
        let mut a = Transport::new(fast_cfg(), 1, t0);
        let mut b = Transport::new(fast_cfg(), 500, t0);
        let id = a
            .send(vec![2, 3], &Signal::Bye { sid: 1 }, true, t0)
            .unwrap();
        let p = a.poll_transmit(t0).unwrap();
        assert_eq!(p.receivers, vec![2, 3]);
        b.on_packet(1, p.data_id, &p.data, t0);
        let ack = b.poll_transmit(t0).unwrap();
        a.on_packet(2, ack.data_id, &ack.data, t0);
        let t1 = t0 + Duration::from_secs(2);
        a.handle_timeout(t1);
        let re = a.poll_transmit(t1).unwrap();
        assert_eq!(re.receivers, vec![3]);
        while a.poll_event().is_some() {}
        a.forget_peer(3);
        assert_eq!(a.poll_event(), None, "forgetting a peer emits no event");
        // After forgetting 3 nothing is pending for this id.
        let t2 = t1 + Duration::from_secs(60);
        a.handle_timeout(t2);
        while let Some(e) = a.poll_event() {
            assert_ne!(
                e,
                Event::Failed {
                    msg_id: id,
                    receivers: vec![3]
                }
            );
        }
    }

    #[test]
    fn pacing_limits_burst_and_backs_off_on_loss() {
        let t0 = Instant::now();
        let mut a = Transport::new(TransportConfig::default(), 1, t0);
        for i in 0..20 {
            a.send(vec![2], &Signal::Bye { sid: i }, false, t0).unwrap();
        }
        let mut n = 0;
        while a.poll_transmit(t0).is_some() {
            n += 1;
        }
        assert_eq!(n, 4, "initial bucket is half of burst 8");
        let next = a.poll_timeout(t0).unwrap();
        assert!(next > t0);

        // Loss halves the rate.
        let rate0 = a.pacer().current_rate();
        a.send(vec![2], &Signal::Bye { sid: 99 }, true, t0).unwrap();
        let mut t = t0;
        while a.queued() > 0 {
            t += Duration::from_millis(100);
            while a.poll_transmit(t).is_some() {}
        }
        a.handle_timeout(t + Duration::from_secs(5));
        assert!(a.pacer().current_rate() < rate0);
    }

    #[test]
    fn ignores_foreign_data_ids() {
        let t0 = Instant::now();
        let mut a = Transport::new(fast_cfg(), 1, t0);
        a.on_packet(3, "other-plugin/x", &[1, 0, 0, 0, 0, 1, 0, 1], t0);
        assert!(a.poll_event().is_none());
        assert_eq!(a.queued(), 0);
    }
}
