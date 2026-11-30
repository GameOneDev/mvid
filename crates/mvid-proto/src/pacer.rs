//! Client-side token bucket for Mumble plugin messages.
//!
//! Murmur rate-limits plugin messages per user (code defaults: 4/s, burst 15;
//! admins may lower to 1/s, burst 1) and drops excess messages *silently*.
//! We pace below the default and adapt down when reliable messages go
//! unacknowledged, recovering slowly after sustained success.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct PacerConfig {
    /// Tokens per second at full speed.
    pub rate: f64,
    /// Bucket size at full speed.
    pub burst: f64,
    /// Floor when backing off.
    pub min_rate: f64,
    pub min_burst: f64,
    /// Consecutive successes needed before stepping back up.
    pub recover_after: u32,
}

impl Default for PacerConfig {
    fn default() -> Self {
        Self {
            rate: 2.0,
            burst: 8.0,
            min_rate: 0.8,
            min_burst: 1.0,
            recover_after: 20,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Pacer {
    cfg: PacerConfig,
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
    successes: u32,
}

impl Pacer {
    pub fn new(cfg: PacerConfig, now: Instant) -> Self {
        Self {
            rate: cfg.rate,
            burst: cfg.burst,
            // Start half-full so a reconnect storm does not instantly burst.
            tokens: (cfg.burst / 2.0).max(1.0),
            last: now,
            successes: 0,
            cfg,
        }
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        self.last = now;
    }

    /// Take one token if available.
    pub fn try_take(&mut self, now: Instant) -> bool {
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// When the next token will be available.
    pub fn next_ready(&mut self, now: Instant) -> Instant {
        self.refill(now);
        if self.tokens >= 1.0 {
            now
        } else {
            let need = 1.0 - self.tokens;
            now + Duration::from_secs_f64(need / self.rate)
        }
    }

    /// A reliable message needed a retransmit: assume we hit the server limit.
    pub fn on_loss(&mut self) {
        self.rate = (self.rate / 2.0).max(self.cfg.min_rate);
        self.burst = (self.burst / 2.0).max(self.cfg.min_burst);
        self.tokens = self.tokens.min(self.burst);
        self.successes = 0;
    }

    /// A reliable message was acknowledged without retransmit.
    pub fn on_success(&mut self) {
        self.successes += 1;
        if self.successes >= self.cfg.recover_after {
            self.successes = 0;
            self.rate = (self.rate * 1.5).min(self.cfg.rate);
            self.burst = (self.burst + 1.0).min(self.cfg.burst);
        }
    }

    pub fn current_rate(&self) -> f64 {
        self.rate
    }

    pub fn current_burst(&self) -> f64 {
        self.burst
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_burst_and_rate() {
        let t0 = Instant::now();
        let mut p = Pacer::new(PacerConfig::default(), t0);
        let mut n = 0;
        while p.try_take(t0) {
            n += 1;
        }
        assert_eq!(n, 4); // half of burst 8
        // After 1 s at 2/s we get exactly 2 more.
        let t1 = t0 + Duration::from_secs(1);
        let mut m = 0;
        while p.try_take(t1) {
            m += 1;
        }
        assert_eq!(m, 2);
        assert!(p.next_ready(t1) > t1);
    }

    #[test]
    fn never_exceeds_murmur_default_over_a_window() {
        // Over any 10 s window we must stay under 4/s * 10 + 15 burst.
        let t0 = Instant::now();
        let mut p = Pacer::new(PacerConfig::default(), t0);
        let mut sent = 0;
        let mut t = t0;
        while t < t0 + Duration::from_secs(10) {
            if p.try_take(t) {
                sent += 1;
            }
            t += Duration::from_millis(10);
        }
        assert!(sent <= 4 * 10 + 15, "sent {sent}");
    }

    #[test]
    fn backs_off_and_recovers() {
        let t0 = Instant::now();
        let mut p = Pacer::new(PacerConfig::default(), t0);
        for _ in 0..5 {
            p.on_loss();
        }
        assert!((p.current_rate() - 0.8).abs() < 1e-9);
        assert!((p.current_burst() - 1.0).abs() < 1e-9);
        for _ in 0..200 {
            p.on_success();
        }
        assert!((p.current_rate() - 2.0).abs() < 1e-9);
        assert!((p.current_burst() - 8.0).abs() < 1e-9);
    }
}
