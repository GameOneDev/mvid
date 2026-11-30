//! Murmur's `LeakyBucket` rate limiter (`src/murmur/RateLimiter` in upstream
//! Mumble), used for `PluginDataTransmission` (`pluginmessagelimit` /
//! `pluginmessageburst`).
//!
//! Semantics reproduced exactly, including the quirk that the drain timer only
//! restarts once at least one whole token has drained (sub-token remainders are
//! lost on restart):
//!
//! ```text
//! drain = elapsed_ms * tokens_per_sec / 1000
//! if drain > 0 { restart timer }
//! current = max(0, current - drain)
//! limited = current > max_tokens - tokens
//! if !limited { current += tokens }
//! ```

use tokio::time::Instant;

/// A leaky bucket: `tokens_per_sec` drain rate, `max_tokens` capacity (burst).
#[derive(Debug, Clone)]
pub struct LeakyBucket {
    tokens_per_sec: u64,
    max_tokens: u64,
    current: u64,
    timer: Instant,
}

impl LeakyBucket {
    /// Creates an empty bucket. Both parameters are clamped to at least 1
    /// (Murmur cannot disable the limit either).
    pub fn new(tokens_per_sec: u32, max_tokens: u32) -> Self {
        Self::new_at(tokens_per_sec, max_tokens, Instant::now())
    }

    /// [`LeakyBucket::new`] with an explicit start time.
    pub fn new_at(tokens_per_sec: u32, max_tokens: u32, now: Instant) -> Self {
        Self {
            tokens_per_sec: u64::from(tokens_per_sec.max(1)),
            max_tokens: u64::from(max_tokens.max(1)),
            current: 0,
            timer: now,
        }
    }

    /// Returns `true` if adding `tokens` now would overflow the bucket (the
    /// message must be dropped); otherwise adds them and returns `false`.
    pub fn ratelimit(&mut self, tokens: u64) -> bool {
        self.ratelimit_at(tokens, Instant::now())
    }

    /// [`LeakyBucket::ratelimit`] at an explicit time.
    pub fn ratelimit_at(&mut self, tokens: u64, now: Instant) -> bool {
        let elapsed_ms = u64::try_from(now.saturating_duration_since(self.timer).as_millis())
            .unwrap_or(u64::MAX);
        let drain = elapsed_ms.saturating_mul(self.tokens_per_sec) / 1000;
        if drain > 0 {
            self.timer = now;
        }
        self.current = self.current.saturating_sub(drain);
        // Murmur: `current > (long)max - tokens`, computed in signed arithmetic.
        let limited = i128::from(self.current) > i128::from(self.max_tokens) - i128::from(tokens);
        if !limited {
            self.current += tokens;
        }
        limited
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn burst_then_steady_rate() {
        let t0 = Instant::now();
        let mut b = LeakyBucket::new_at(4, 15, t0);
        let allowed = (0..20).filter(|_| !b.ratelimit_at(1, t0)).count();
        assert_eq!(allowed, 15);
        // 250 ms drains exactly one token at 4/s.
        assert!(!b.ratelimit_at(1, t0 + Duration::from_millis(250)));
        assert!(b.ratelimit_at(1, t0 + Duration::from_millis(250)));
        // one second later: 4 more
        let t1 = t0 + Duration::from_millis(1250);
        let allowed = (0..10).filter(|_| !b.ratelimit_at(1, t1)).count();
        assert_eq!(allowed, 4);
    }

    #[test]
    fn limit_one_burst_one() {
        let t0 = Instant::now();
        let mut b = LeakyBucket::new_at(1, 1, t0);
        let allowed = (0..5).filter(|_| !b.ratelimit_at(1, t0)).count();
        assert_eq!(allowed, 1);
        assert!(b.ratelimit_at(1, t0 + Duration::from_millis(999)));
        assert!(!b.ratelimit_at(1, t0 + Duration::from_millis(1100)));
    }

    #[test]
    fn sub_token_remainder_does_not_restart_timer() {
        let t0 = Instant::now();
        let mut b = LeakyBucket::new_at(1, 1, t0);
        assert!(!b.ratelimit_at(1, t0));
        // 600 ms: no whole token drained, timer keeps running from t0
        assert!(b.ratelimit_at(1, t0 + Duration::from_millis(600)));
        // so at 1000 ms one token has drained
        assert!(!b.ratelimit_at(1, t0 + Duration::from_millis(1000)));
    }

    #[test]
    fn zero_parameters_are_clamped() {
        let t0 = Instant::now();
        let mut b = LeakyBucket::new_at(0, 0, t0);
        assert!(!b.ratelimit_at(1, t0));
        assert!(b.ratelimit_at(1, t0));
        assert!(!b.ratelimit_at(1, t0 + Duration::from_secs(1)));
    }
}
