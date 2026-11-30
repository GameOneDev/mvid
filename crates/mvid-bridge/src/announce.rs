//! `mvid/bridge-hello` announcement planning (pure logic).
//!
//! Murmur charges one rate-limit token per plugin message regardless of the
//! number of receivers, so announcements go to as many receivers per message
//! as possible: everyone at once after sync and periodically, and joiners
//! batched over a short window.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// Max receivers listed in one plugin message.
pub const MAX_RECEIVERS_PER_MESSAGE: usize = 100;

/// Everyone except the bridge itself, sorted and de-duplicated.
pub fn announce_targets(sessions: impl IntoIterator<Item = u32>, own: Option<u32>) -> Vec<u32> {
    let set: BTreeSet<u32> = sessions.into_iter().filter(|s| Some(*s) != own).collect();
    set.into_iter().collect()
}

/// Splits receivers into groups of at most `max` (at least 1 per group).
pub fn chunk_receivers(receivers: &[u32], max: usize) -> Vec<Vec<u32>> {
    receivers.chunks(max.max(1)).map(<[u32]>::to_vec).collect()
}

/// Collects sessions that joined within a window into one announcement.
///
/// The window starts with the first joiner; everyone who joins before it
/// closes is announced to together.
#[derive(Debug)]
pub struct JoinBatcher {
    window: Duration,
    pending: BTreeSet<u32>,
    deadline: Option<Instant>,
}

impl JoinBatcher {
    /// A batcher with the given window.
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            pending: BTreeSet::new(),
            deadline: None,
        }
    }

    /// A session joined.
    pub fn add(&mut self, session: u32, now: Instant) {
        self.pending.insert(session);
        if self.deadline.is_none() {
            self.deadline = Some(now + self.window);
        }
    }

    /// A session left before being announced to.
    pub fn remove(&mut self, session: u32) {
        self.pending.remove(&session);
        if self.pending.is_empty() {
            self.deadline = None;
        }
    }

    /// When [`Self::poll`] will next return something.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// The batch, once the window has closed.
    pub fn poll(&mut self, now: Instant) -> Option<Vec<u32>> {
        match self.deadline {
            Some(d) if d <= now => {
                self.deadline = None;
                let batch: Vec<u32> = std::mem::take(&mut self.pending).into_iter().collect();
                (!batch.is_empty()).then_some(batch)
            }
            _ => None,
        }
    }

    /// Drops everything (disconnected, or a full announcement superseded it).
    pub fn clear(&mut self) {
        self.pending.clear();
        self.deadline = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_exclude_self_and_sort() {
        assert_eq!(announce_targets([5, 1, 3, 5, 2], Some(3)), vec![1, 2, 5]);
        assert_eq!(announce_targets([4], Some(4)), Vec::<u32>::new());
        assert_eq!(announce_targets([2, 1], None), vec![1, 2]);
    }

    #[test]
    fn chunking() {
        let all: Vec<u32> = (1..=250).collect();
        let chunks = chunk_receivers(&all, MAX_RECEIVERS_PER_MESSAGE);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), 100);
        assert_eq!(chunks[1].len(), 100);
        assert_eq!(chunks[2], (201..=250).collect::<Vec<_>>());
        assert!(chunk_receivers(&[], 100).is_empty());
        assert_eq!(chunk_receivers(&[1, 2], 0), vec![vec![1], vec![2]]);
        assert_eq!(
            chunk_receivers(&(1..=100).collect::<Vec<_>>(), 100).len(),
            1
        );
    }

    #[test]
    fn batches_joiners_within_window() {
        let t0 = Instant::now();
        let w = Duration::from_secs(2);
        let mut b = JoinBatcher::new(w);
        assert_eq!(b.deadline(), None);
        b.add(10, t0);
        b.add(11, t0 + Duration::from_millis(500));
        b.add(12, t0 + Duration::from_millis(1900));
        // Window anchored at the first joiner.
        assert_eq!(b.deadline(), Some(t0 + w));
        assert_eq!(b.poll(t0 + Duration::from_millis(1999)), None);
        assert_eq!(b.poll(t0 + w), Some(vec![10, 11, 12]));
        assert_eq!(b.deadline(), None);
        assert_eq!(b.poll(t0 + Duration::from_secs(10)), None);

        // A new window starts with the next joiner.
        let t1 = t0 + Duration::from_secs(5);
        b.add(13, t1);
        assert_eq!(b.deadline(), Some(t1 + w));
        assert_eq!(b.poll(t1 + w), Some(vec![13]));
    }

    #[test]
    fn leaver_is_dropped() {
        let t0 = Instant::now();
        let mut b = JoinBatcher::new(Duration::from_secs(2));
        b.add(1, t0);
        b.add(2, t0);
        b.remove(1);
        assert_eq!(b.poll(t0 + Duration::from_secs(2)), Some(vec![2]));
        b.add(3, t0);
        b.remove(3);
        assert_eq!(b.deadline(), None);
        b.add(4, t0);
        b.clear();
        assert_eq!(b.poll(t0 + Duration::from_secs(9)), None);
    }
}
