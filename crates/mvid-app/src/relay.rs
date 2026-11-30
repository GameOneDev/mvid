//! Pure decision logic of P2P relaying (see `docs/design/p2p-relay.md`):
//! where the origin sends a newcomer ([`RelayTree::choose_parent`]), whether a
//! relay serves a request ([`accept_relay_watch`]) and the re-request budget
//! of a viewer ([`RetryBudget`]). No I/O; driven by [`crate::p2p`].

use std::collections::HashMap;
use std::time::{Duration, Instant};

use mvid_proto::relay::RelayRefusal;

/// How long a redirect reserves a slot at the chosen relay.
pub const RESERVATION: Duration = Duration::from_secs(20);
/// Tree entries not refreshed by a `Status` for this long are dropped
/// (direct viewers are kept by their session).
pub const ENTRY_TTL: Duration = Duration::from_secs(120);
/// Re-requests allowed per [`RETRY_WINDOW`].
pub const RETRY_ATTEMPTS: usize = 3;
pub const RETRY_WINDOW: Duration = Duration::from_secs(60);

/// What the origin knows about one viewer of one of its streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    /// Parent viewer; `None` = the origin itself (a direct viewer).
    pub parent: Option<u32>,
    pub depth: u8,
    /// Slots it offers for this stream (used + free).
    pub cap: u8,
    /// Children it reported.
    pub children: u8,
    /// Depth of its subtree.
    pub height: u8,
    /// Upstream established and receiving.
    pub up: bool,
    /// Served directly by us (kept by our session, not by `Status`).
    pub direct: bool,
    /// `cap` came from a `Status` (newer than the SDP answer's attribute,
    /// which then no longer overrides it).
    pub cap_from_status: bool,
    pub updated: Instant,
}

/// The origin's view of the relay tree of one stream.
#[derive(Debug, Default)]
pub struct RelayTree {
    nodes: HashMap<u32, Node>,
    /// Requester → (relay it was sent to, expiry).
    reservations: HashMap<u32, (u32, Instant)>,
}

impl RelayTree {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.reservations.is_empty()
    }

    pub fn node(&self, viewer: u32) -> Option<&Node> {
        self.nodes.get(&viewer)
    }

    /// Viewers not served directly (reached through relays).
    pub fn relayed_count(&self) -> usize {
        self.nodes.values().filter(|n| !n.direct).count()
    }

    /// Our direct viewers of this stream now: `(viewer, established, cap)`.
    /// `cap` comes from the viewer's answer (`None`: unknown yet); it only
    /// counts until the viewer's first `Status`, which is newer.
    pub fn sync_direct(&mut self, direct: &[(u32, bool, Option<u8>)], now: Instant) {
        self.nodes
            .retain(|id, n| !n.direct || direct.iter().any(|(v, _, _)| v == id));
        for &(v, up, cap) in direct {
            let n = self.nodes.entry(v).or_insert(Node {
                parent: None,
                depth: 1,
                cap: 0,
                children: 0,
                height: 0,
                up,
                direct: true,
                cap_from_status: false,
                updated: now,
            });
            if !n.direct {
                // Was relayed, now served by us: a new answer, a new cap.
                n.cap_from_status = false;
            }
            n.direct = true;
            n.parent = None;
            n.depth = 1;
            n.up = up;
            if let Some(c) = cap
                && !n.cap_from_status
            {
                n.cap = c;
            }
        }
    }

    /// A `Status` from `from`. `parent: None` (stopped watching) removes it;
    /// a parent that is the origin itself is passed as `Some(None)`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_status(
        &mut self,
        from: u32,
        parent: Option<Option<u32>>,
        depth: u8,
        children: u8,
        cap: u8,
        height: u8,
        up: bool,
        now: Instant,
    ) {
        self.reservations.remove(&from);
        let Some(parent) = parent else {
            self.nodes.remove(&from);
            return;
        };
        let direct = self.nodes.get(&from).is_some_and(|n| n.direct);
        let n = self.nodes.entry(from).or_insert(Node {
            parent,
            depth,
            cap,
            children,
            height,
            up,
            direct,
            cap_from_status: true,
            updated: now,
        });
        if !direct {
            n.parent = parent;
            n.depth = depth.max(1);
            n.up = up;
        }
        n.cap = cap;
        n.cap_from_status = true;
        n.children = children;
        n.height = height;
        n.updated = now;
    }

    /// Forget `viewer` (its app is gone): its node, its reservation and
    /// reservations at it.
    pub fn remove(&mut self, viewer: u32) {
        self.nodes.remove(&viewer);
        self.reservations
            .retain(|req, (via, _)| *req != viewer && *via != viewer);
    }

    /// Keep only these viewers (roster update).
    pub fn retain(&mut self, present: impl Fn(u32) -> bool) {
        self.nodes.retain(|id, _| present(*id));
        self.reservations
            .retain(|req, (via, _)| present(*req) && present(*via));
    }

    /// `requester` was redirected to `via`: one pending child there. A new
    /// request of the same requester replaces its old reservation.
    pub fn reserve(&mut self, requester: u32, via: u32, now: Instant) {
        self.reservations
            .insert(requester, (via, now + RESERVATION));
    }

    /// Drop stale entries and reservations.
    pub fn expire(&mut self, now: Instant) {
        self.reservations.retain(|_, (_, until)| *until > now);
        self.nodes
            .retain(|_, n| n.direct || now.saturating_duration_since(n.updated) < ENTRY_TTL);
    }

    /// Earliest time [`Self::expire`] changes something.
    pub fn next_expiry(&self) -> Option<Instant> {
        let r = self.reservations.values().map(|(_, t)| *t);
        let n = self
            .nodes
            .values()
            .filter(|n| !n.direct)
            .map(|n| n.updated + ENTRY_TTL);
        r.chain(n).min()
    }

    fn pending(&self, via: u32, requester: u32, now: Instant) -> u8 {
        self.reservations
            .iter()
            .filter(|(req, (v, until))| *v == via && **req != requester && *until > now)
            .count()
            .min(u8::MAX as usize) as u8
    }

    fn known_children(&self, id: u32) -> u8 {
        self.nodes
            .values()
            .filter(|n| n.parent == Some(id))
            .count()
            .min(u8::MAX as usize) as u8
    }

    /// Whether `id` lies in the subtree of `ancestor` (walking parent links).
    fn descends_from(&self, id: u32, ancestor: u32) -> bool {
        let mut cur = self.nodes.get(&id).and_then(|n| n.parent);
        for _ in 0..=self.nodes.len() {
            match cur {
                None => return false,
                Some(p) if p == ancestor => return true,
                Some(p) => cur = self.nodes.get(&p).and_then(|n| n.parent),
            }
        }
        true // a cycle in stale data: treat as unsafe
    }

    /// Free slots at `id` for `requester` (0 when none).
    pub fn spare(&self, id: u32, requester: u32, now: Instant) -> u8 {
        let Some(n) = self.nodes.get(&id) else {
            return 0;
        };
        let used = n
            .children
            .max(self.known_children(id))
            .saturating_add(self.pending(id, requester, now));
        n.cap.saturating_sub(used)
    }

    /// A relay for `requester` (whose subtree is `height` deep), avoiding
    /// `avoid`: `(via, depth the requester will have)`. Lowest depth first,
    /// then most spare slots, then lowest session id. Never the requester
    /// or one of its descendants.
    pub fn choose_parent(
        &self,
        requester: u32,
        height: u8,
        avoid: &[u32],
        max_depth: u8,
        now: Instant,
    ) -> Option<(u32, u8)> {
        let mut best: Option<(u8, std::cmp::Reverse<u8>, u32)> = None;
        for (&id, n) in &self.nodes {
            if id == requester || avoid.contains(&id) || n.cap == 0 || !n.up {
                continue;
            }
            if u16::from(n.depth) + 1 + u16::from(height) > u16::from(max_depth) {
                continue;
            }
            let spare = self.spare(id, requester, now);
            if spare == 0 || self.descends_from(id, requester) {
                continue;
            }
            let k = (n.depth, std::cmp::Reverse(spare), id);
            if best.is_none_or(|b| k < b) {
                best = Some(k);
            }
        }
        best.map(|(depth, _, id)| (id, depth + 1))
    }
}

/// What a relay knows about one of its children (from the child's `Status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildView {
    pub id: u32,
    pub cap: u8,
    pub children: u8,
    pub height: u8,
    pub up: bool,
}

/// Input of [`accept_relay_watch`].
#[derive(Clone, Debug)]
pub struct RelayCheck<'a> {
    /// Our effective relay capacity (0 = off).
    pub capacity: usize,
    /// Relay sessions we serve now (all streams).
    pub used: usize,
    /// Direct connections are allowed (`DirectPolicy::Allowed`).
    pub allowed: bool,
    /// We watch the stream: `Some(ready)` with ready = upstream established
    /// and frames arrived; `None` = not watching.
    pub upstream: Option<bool>,
    /// Our ancestry for the stream: origin … our parent (may be incomplete
    /// until the parent's `Path` arrived).
    pub path: &'a [u32],
    /// Our depth (direct viewers: 1).
    pub depth: u8,
    pub requester: u32,
    pub requester_height: u8,
    pub requester_serving: u8,
    /// Our children for this stream.
    pub children: &'a [ChildView],
    pub max_depth: u8,
}

/// The relay's answer to a `RelayWatch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayDecision {
    Accept,
    RedirectToChild { via: u32, depth: u8 },
    Refuse(RelayRefusal),
}

/// Decide a `RelayWatch` (checks in the order of the design, §3.3 step 5).
pub fn accept_relay_watch(c: &RelayCheck<'_>) -> RelayDecision {
    if c.capacity == 0 || !c.allowed {
        return RelayDecision::Refuse(RelayRefusal::NotRelaying);
    }
    if c.upstream != Some(true) {
        return RelayDecision::Refuse(RelayRefusal::NotReady);
    }
    if c.path.contains(&c.requester) {
        return RelayDecision::Refuse(RelayRefusal::Loop);
    }
    let depth = usize::from(c.depth.max(c.path.len() as u8)) + 1; // the requester's depth under us
    if depth + usize::from(c.requester_height) > usize::from(c.max_depth) {
        return RelayDecision::Refuse(RelayRefusal::Depth);
    }
    if c.used < c.capacity {
        return RelayDecision::Accept;
    }
    if c.requester_serving == 0
        && depth + 1 + usize::from(c.requester_height) <= usize::from(c.max_depth)
    {
        let child = c
            .children
            .iter()
            .filter(|ch| ch.id != c.requester && ch.up && ch.cap > ch.children)
            .max_by_key(|ch| (ch.cap - ch.children, std::cmp::Reverse(ch.id)));
        if let Some(ch) = child {
            return RelayDecision::RedirectToChild {
                via: ch.id,
                depth: (depth + 1) as u8,
            };
        }
    }
    RelayDecision::Refuse(RelayRefusal::Full)
}

/// Re-request budget of one watch: [`RETRY_ATTEMPTS`] per [`RETRY_WINDOW`].
#[derive(Clone, Debug, Default)]
pub struct RetryBudget {
    attempts: Vec<Instant>,
}

impl RetryBudget {
    /// Use one attempt; false when the budget is spent.
    pub fn take(&mut self, now: Instant) -> bool {
        self.attempts
            .retain(|t| now.saturating_duration_since(*t) < RETRY_WINDOW);
        if self.attempts.len() >= RETRY_ATTEMPTS {
            return false;
        }
        self.attempts.push(now);
        true
    }

    /// Attempts used in the current window.
    pub fn used(&self) -> usize {
        self.attempts.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: u8 = 3;

    fn tree_with(now: Instant) -> RelayTree {
        // O -> 1 (cap 2), 2 (cap 1); 1 -> 3 (cap 2)
        let mut t = RelayTree::default();
        t.sync_direct(&[(1, true, Some(2)), (2, true, Some(1))], now);
        t.on_status(3, Some(Some(1)), 2, 0, 2, 0, true, now);
        t
    }

    #[test]
    fn lowest_depth_then_spare_then_id() {
        let now = Instant::now();
        let mut t = tree_with(now);
        // 1 has 1 child (3) of 2 → spare 1; 2 spare 1; depth tie, spare tie → id 1.
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), Some((1, 2)));
        // 2 with more spare wins.
        t.sync_direct(&[(1, true, Some(2)), (2, true, Some(3))], now);
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), Some((2, 2)));
        // Avoided relays are skipped.
        assert_eq!(t.choose_parent(9, 0, &[2], MAX, now), Some((1, 2)));
        assert_eq!(t.choose_parent(9, 0, &[1, 2], MAX, now), Some((3, 3)));
        // Depth limit with the requester's subtree height.
        assert_eq!(t.choose_parent(9, 1, &[1, 2], MAX, now), None);
    }

    #[test]
    fn status_cap_overrides_the_answer_cap() {
        let now = Instant::now();
        let mut t = RelayTree::default();
        // Bob answered with cap 2, then turned relaying off (Status cap 0).
        t.sync_direct(&[(1, true, Some(2))], now);
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), Some((1, 2)));
        t.on_status(1, Some(None), 1, 0, 0, 0, true, now);
        // The origin syncs its direct sessions before every choice: the
        // answer's stale cap must not come back.
        t.sync_direct(&[(1, true, Some(2))], now);
        assert_eq!(t.node(1).map(|n| n.cap), Some(0));
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), None);
        // Turned back on.
        t.on_status(1, Some(None), 1, 0, 1, 0, true, now);
        t.sync_direct(&[(1, true, Some(2))], now);
        assert_eq!(t.node(1).map(|n| n.cap), Some(1));
        // A relayed viewer that becomes direct takes its new answer's cap.
        t.on_status(3, Some(Some(1)), 2, 0, 0, 0, true, now);
        t.sync_direct(&[(1, true, Some(2)), (3, true, Some(2))], now);
        assert_eq!(t.node(3).map(|n| n.cap), Some(2));
        assert!(t.node(3).is_some_and(|n| n.direct));
    }

    #[test]
    fn cap_zero_and_not_up_are_skipped() {
        let now = Instant::now();
        let mut t = RelayTree::default();
        t.sync_direct(&[(1, true, Some(0)), (2, false, Some(2))], now);
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), None);
        t.sync_direct(&[(1, true, Some(0)), (2, true, Some(2))], now);
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), Some((2, 2)));
        // Unknown cap (no attribute) counts as 0.
        let mut t = RelayTree::default();
        t.sync_direct(&[(1, true, None)], now);
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), None);
    }

    #[test]
    fn reservations_count_per_requester_and_expire() {
        let now = Instant::now();
        let mut t = RelayTree::default();
        t.sync_direct(&[(1, true, Some(1))], now);
        assert_eq!(t.choose_parent(8, 0, &[], MAX, now), Some((1, 2)));
        t.reserve(8, 1, now);
        // Full for others now...
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), None);
        // ...but the same requester asking again does not book a second slot.
        assert_eq!(t.choose_parent(8, 0, &[], MAX, now), Some((1, 2)));
        t.reserve(8, 1, now);
        t.reserve(8, 1, now);
        assert_eq!(t.reservations.len(), 1);
        // Expires after 20 s.
        let later = now + RESERVATION + Duration::from_millis(1);
        t.expire(later);
        assert_eq!(t.choose_parent(9, 0, &[], MAX, later), Some((1, 2)));
        // A Status from the requester clears it.
        t.reserve(8, 1, now);
        t.on_status(8, Some(Some(1)), 2, 0, 0, 0, true, now);
        assert!(t.reservations.is_empty());
        // ... and 8 is now a known child of 1, so 1 is full again.
        assert_eq!(t.choose_parent(9, 0, &[], MAX, now), None);
    }

    #[test]
    fn requester_and_its_descendants_are_never_chosen() {
        let now = Instant::now();
        let mut t = RelayTree::default();
        // A(1) direct → B(2) → C(3), all with free slots.
        t.sync_direct(&[(1, true, Some(4))], now);
        t.on_status(2, Some(Some(1)), 2, 1, 4, 1, true, now);
        t.on_status(3, Some(Some(2)), 3, 0, 4, 0, true, now);
        // A re-requests (its direct session failed): B and C are below it.
        t.sync_direct(&[], now);
        t.on_status(1, Some(Some(99)), 2, 1, 4, 2, true, now);
        assert_eq!(t.choose_parent(1, 2, &[], 10, now), None);
        // Others can still use them.
        assert_eq!(t.choose_parent(7, 0, &[], 10, now).map(|c| c.0), Some(1));
        // A stale cycle in the data does not loop forever; its members are
        // not used.
        t.on_status(99, Some(Some(3)), 3, 1, 4, 0, true, now);
        assert_eq!(t.choose_parent(7, 0, &[], 10, now), None);
    }

    #[test]
    fn status_none_removes_and_entries_expire() {
        let now = Instant::now();
        let mut t = tree_with(now);
        assert_eq!(t.relayed_count(), 1);
        t.on_status(3, None, 0, 0, 0, 0, false, now);
        assert_eq!(t.relayed_count(), 0);
        t.on_status(4, Some(Some(1)), 2, 0, 2, 0, true, now);
        assert!(t.next_expiry().is_some());
        t.expire(now + ENTRY_TTL);
        assert!(t.node(4).is_none());
        // Direct viewers stay.
        assert!(t.node(1).is_some());
        // Leaving the roster.
        t.retain(|id| id != 1);
        assert!(t.node(1).is_none());
    }

    fn check<'a>(path: &'a [u32], children: &'a [ChildView]) -> RelayCheck<'a> {
        RelayCheck {
            capacity: 2,
            used: 0,
            allowed: true,
            upstream: Some(true),
            path,
            depth: path.len() as u8,
            requester: 9,
            requester_height: 0,
            requester_serving: 0,
            children,
            max_depth: MAX,
        }
    }

    #[test]
    fn relay_side_decisions() {
        let path = [1u32];
        assert_eq!(
            accept_relay_watch(&check(&path, &[])),
            RelayDecision::Accept
        );
        let c = RelayCheck {
            capacity: 0,
            ..check(&path, &[])
        };
        assert_eq!(
            accept_relay_watch(&c),
            RelayDecision::Refuse(RelayRefusal::NotRelaying)
        );
        let c = RelayCheck {
            allowed: false,
            ..check(&path, &[])
        };
        assert_eq!(
            accept_relay_watch(&c),
            RelayDecision::Refuse(RelayRefusal::NotRelaying)
        );
        for up in [None, Some(false)] {
            let c = RelayCheck {
                upstream: up,
                ..check(&path, &[])
            };
            assert_eq!(
                accept_relay_watch(&c),
                RelayDecision::Refuse(RelayRefusal::NotReady)
            );
        }
        // Requester upstream of us (stale tree at the origin).
        let deep = [1u32, 9];
        assert_eq!(
            accept_relay_watch(&check(&deep, &[])),
            RelayDecision::Refuse(RelayRefusal::Loop)
        );
        // Depth: we are at 2, requester would be at 3 with a subtree of 1.
        let p2 = [1u32, 5];
        let c = RelayCheck {
            requester_height: 1,
            ..check(&p2, &[])
        };
        assert_eq!(
            accept_relay_watch(&c),
            RelayDecision::Refuse(RelayRefusal::Depth)
        );
    }

    #[test]
    fn full_relay_redirects_fresh_viewers_to_a_child() {
        let path = [1u32];
        let kids = [
            ChildView {
                id: 4,
                cap: 2,
                children: 2,
                height: 0,
                up: true,
            },
            ChildView {
                id: 5,
                cap: 2,
                children: 1,
                height: 0,
                up: true,
            },
        ];
        let c = RelayCheck {
            used: 2,
            ..check(&path, &kids)
        };
        assert_eq!(
            accept_relay_watch(&c),
            RelayDecision::RedirectToChild { via: 5, depth: 3 }
        );
        // Not for a viewer that serves others itself.
        let c = RelayCheck {
            used: 2,
            requester_serving: 1,
            ..check(&path, &kids)
        };
        assert_eq!(
            accept_relay_watch(&c),
            RelayDecision::Refuse(RelayRefusal::Full)
        );
        // Not beyond the depth limit (we are at depth 2: children at 3).
        let p2 = [1u32, 6];
        let c = RelayCheck {
            used: 2,
            ..check(&p2, &kids)
        };
        assert_eq!(
            accept_relay_watch(&c),
            RelayDecision::Refuse(RelayRefusal::Full)
        );
    }

    #[test]
    fn retry_budget() {
        let now = Instant::now();
        let mut b = RetryBudget::default();
        assert!(b.take(now));
        assert!(b.take(now));
        assert!(b.take(now));
        assert!(!b.take(now + Duration::from_secs(30)));
        assert!(b.take(now + RETRY_WINDOW));
    }
}
