//! Validation of `mvid/tok-req` token requests.
//!
//! Everything about the requester is taken from the bridge's Mumble state
//! mirror, keyed by the server-stamped sender session: the request only
//! contributes its public key and request id.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use mvid_mumble::State;

use crate::config::ChannelRef;
use crate::token::TokenSubject;

/// Why a token request was refused. [`Denial::reason`] is what goes into
/// `Signal::TokenError::reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// The sender session is not in the mirror (or is the bridge itself).
    UnknownSession,
    /// `pk` is not a 32-byte X25519 public key.
    BadPublicKey,
    /// The sender's channel is not in `bridge.allowed_channels`.
    ChannelNotAllowed,
    /// The sender has no client certificate and `bridge.require_cert` is set.
    CertRequired,
    /// Too many requests. `notify` is false for repeated violations within the
    /// same window: those are dropped without a reply so a flood cannot use
    /// up the bridge's own plugin-message budget.
    RateLimited {
        /// Whether to send a `TokenError` for this one.
        notify: bool,
    },
    /// Minting or sealing failed (bridge misconfiguration).
    Internal,
    /// The bridge's outbound queue is full; the client will retry.
    Busy,
}

impl Denial {
    /// Short machine-readable reason sent to the client.
    pub fn reason(&self) -> &'static str {
        match self {
            Denial::UnknownSession => "unknown_session",
            Denial::BadPublicKey => "bad_public_key",
            Denial::ChannelNotAllowed => "channel_not_allowed",
            Denial::CertRequired => "cert_required",
            Denial::RateLimited { .. } => "rate_limited",
            Denial::Internal => "internal_error",
            Denial::Busy => "busy",
        }
    }

    /// Whether a `TokenError` reply should be sent.
    pub fn should_reply(&self) -> bool {
        !matches!(self, Denial::RateLimited { notify: false } | Denial::Busy)
    }
}

/// Who may get tokens: which channels, and whether a client certificate is
/// required.
///
/// The default allows every channel and requires a certificate (as
/// `bridge.require_cert` does by default).
#[derive(Debug, Clone)]
pub struct ChannelPolicy {
    allowed: Option<Vec<ChannelRef>>,
    require_cert: bool,
}

impl Default for ChannelPolicy {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ChannelPolicy {
    /// `None` allows every channel. A certificate is required; see
    /// [`Self::with_require_cert`].
    pub fn new(allowed: Option<Vec<ChannelRef>>) -> Self {
        Self {
            allowed,
            require_cert: true,
        }
    }

    /// Sets whether users without a client certificate are refused.
    ///
    /// Certificate-less users all get the identity `s<session>-nocert`, so
    /// the webhook cannot tell a former occupant of a reused session id from
    /// the current one; requiring a certificate closes that gap.
    pub fn with_require_cert(mut self, require: bool) -> Self {
        self.require_cert = require;
        self
    }

    /// Whether users without a client certificate are refused.
    pub fn require_cert(&self) -> bool {
        self.require_cert
    }

    /// Whether `channel_id` is allowed (names are resolved via `state`).
    pub fn allows(&self, state: &State, channel_id: u32) -> bool {
        let Some(list) = &self.allowed else {
            return true;
        };
        list.iter().any(|r| match r {
            ChannelRef::Id(id) => *id == channel_id,
            ChannelRef::Name(name) => state.channel(channel_id).is_some_and(|c| &c.name == name),
        })
    }
}

/// Sliding-window rate limiter keyed by session.
#[derive(Debug)]
pub struct RateLimiter {
    limit: usize,
    window: Duration,
    hits: HashMap<u32, VecDeque<Instant>>,
    notified: HashSet<u32>,
}

impl RateLimiter {
    /// At most `limit` requests per `window` per session.
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit: limit.max(1) as usize,
            window,
            hits: HashMap::new(),
            notified: HashSet::new(),
        }
    }

    /// Records a request. `Ok(())` if allowed; `Err(notify)` if limited, with
    /// `notify` true only for the first rejection while limited.
    pub fn check(&mut self, session: u32, now: Instant) -> Result<(), bool> {
        let q = self.hits.entry(session).or_default();
        while q
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= self.window)
        {
            q.pop_front();
        }
        if q.len() >= self.limit {
            return Err(self.notified.insert(session));
        }
        q.push_back(now);
        self.notified.remove(&session);
        Ok(())
    }

    /// Drops all state for a session (it left; ids get reused).
    pub fn forget(&mut self, session: u32) {
        self.hits.remove(&session);
        self.notified.remove(&session);
    }

    /// Drops sessions with no requests in the current window.
    pub fn prune(&mut self, now: Instant) {
        let window = self.window;
        self.hits.retain(|_, q| {
            q.back()
                .is_some_and(|t| now.saturating_duration_since(*t) < window)
        });
        let hits = &self.hits;
        self.notified.retain(|s| hits.contains_key(s));
    }

    /// Number of tracked sessions (diagnostics/tests).
    pub fn tracked(&self) -> usize {
        self.hits.len()
    }
}

/// Validates a token request from `sender`. On success returns the subject to
/// mint a token for. The request's public key is checked separately, with
/// [`public_key`].
pub fn validate_request(
    state: &State,
    sender: u32,
    policy: &ChannelPolicy,
    limiter: &mut RateLimiter,
    now: Instant,
) -> Result<TokenSubject, Denial> {
    // Count every request, valid or not, so floods are throttled early.
    limiter
        .check(sender, now)
        .map_err(|notify| Denial::RateLimited { notify })?;
    validate_subject(state, sender, policy)
}

/// [`validate_request`] without the rate limit (for a retransmission of a
/// request that was already charged).
pub fn validate_subject(
    state: &State,
    sender: u32,
    policy: &ChannelPolicy,
) -> Result<TokenSubject, Denial> {
    if state.session == Some(sender) {
        return Err(Denial::UnknownSession);
    }
    let user = state.user(sender).ok_or(Denial::UnknownSession)?;
    let hash = user.hash.as_deref().unwrap_or("");
    if policy.require_cert() && hash.is_empty() {
        return Err(Denial::CertRequired);
    }
    if !policy.allows(state, user.channel_id) {
        return Err(Denial::ChannelNotAllowed);
    }
    Ok(TokenSubject {
        session: sender,
        cert_hash: hash.to_ascii_lowercase(),
        name: user.name.clone(),
        channel_id: user.channel_id,
    })
}

/// The request's X25519 public key, if it has the right length.
///
/// Kept out of [`validate_subject`] on purpose: a function that takes a slice
/// but only reads its length has a dead data-pointer argument, and with
/// `lto = "thin"` and several codegen units LLVM (rustc 1.92 / LLVM 21) turned
/// that into a miscompile. Dead-argument elimination passed `poison` for the
/// pointer in the defining module, a caller imported into another module kept
/// that `poison` while the declaration there still said `noundef`, and the
/// optimizer deleted the success path as undefined behaviour: release builds
/// refused every token request with `unknown_session`
/// (`tests/binary.rs` checks the built executable). Returning the reference
/// keeps the argument live.
pub fn public_key(pk: &[u8]) -> Result<&[u8; 32], Denial> {
    pk.try_into().map_err(|_| Denial::BadPublicKey)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mvid_mumble::{Channel, User};

    pub(crate) fn state_with(users: &[(u32, &str, u32, Option<&str>)]) -> State {
        let mut st = State {
            session: Some(1),
            synced: true,
            ..Default::default()
        };
        for (id, name) in [(0u32, "Root"), (7, "Gaming"), (9, "Secret")] {
            st.channels.insert(
                id,
                Channel {
                    id,
                    parent: (id != 0).then_some(0),
                    name: name.into(),
                    ..Default::default()
                },
            );
        }
        st.users.insert(
            1,
            User {
                session: 1,
                name: "mvid-bridge".into(),
                ..Default::default()
            },
        );
        for (session, name, ch, hash) in users {
            st.users.insert(
                *session,
                User {
                    session: *session,
                    name: (*name).into(),
                    channel_id: *ch,
                    hash: hash.map(|h| h.to_string()),
                    ..Default::default()
                },
            );
        }
        st
    }

    fn limiter() -> RateLimiter {
        RateLimiter::new(6, Duration::from_secs(60))
    }

    #[test]
    fn accepts_known_user() {
        let st = state_with(&[(5, "Alice", 7, Some("ABCDEF"))]);
        let s = validate_request(
            &st,
            5,
            &ChannelPolicy::default(),
            &mut limiter(),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(
            s,
            TokenSubject {
                session: 5,
                cert_hash: "abcdef".into(),
                name: "Alice".into(),
                channel_id: 7
            }
        );
    }

    #[test]
    fn rejects_unknown_session_and_self() {
        let st = state_with(&[(5, "Alice", 7, None)]);
        let now = Instant::now();
        let p = ChannelPolicy::default();
        assert_eq!(
            validate_request(&st, 6, &p, &mut limiter(), now),
            Err(Denial::UnknownSession)
        );
        assert_eq!(
            validate_request(&st, 1, &p, &mut limiter(), now),
            Err(Denial::UnknownSession)
        );
    }

    #[test]
    fn rejects_bad_pk() {
        for pk in [&[][..], &[0u8; 31][..], &[0u8; 33][..]] {
            assert_eq!(public_key(pk), Err(Denial::BadPublicKey));
        }
        let pk = [7u8; 32];
        assert_eq!(public_key(&pk), Ok(&pk));
    }

    #[test]
    fn channel_allow_list_by_id_and_name() {
        let st = state_with(&[
            (5, "A", 7, Some("aa")),
            (6, "B", 9, Some("bb")),
            (8, "C", 0, Some("cc")),
        ]);
        let now = Instant::now();
        let p = ChannelPolicy::new(Some(vec![
            ChannelRef::Id(0),
            ChannelRef::Name("Gaming".into()),
        ]));
        let mut l = limiter();
        assert!(validate_request(&st, 5, &p, &mut l, now).is_ok());
        assert!(validate_request(&st, 8, &p, &mut l, now).is_ok());
        assert_eq!(
            validate_request(&st, 6, &p, &mut l, now),
            Err(Denial::ChannelNotAllowed)
        );
        let none = ChannelPolicy::new(Some(vec![]));
        assert_eq!(
            validate_request(&st, 5, &none, &mut l, now),
            Err(Denial::ChannelNotAllowed)
        );
    }

    #[test]
    fn rate_limit_six_per_minute() {
        let st = state_with(&[(5, "A", 7, Some("aa")), (6, "B", 7, Some("bb"))]);
        let t0 = Instant::now();
        let p = ChannelPolicy::default();
        let mut l = limiter();
        for i in 0..6 {
            assert!(validate_request(&st, 5, &p, &mut l, t0 + Duration::from_secs(i)).is_ok());
        }
        let t = t0 + Duration::from_secs(10);
        assert_eq!(
            validate_request(&st, 5, &p, &mut l, t),
            Err(Denial::RateLimited { notify: true })
        );
        assert_eq!(
            validate_request(&st, 5, &p, &mut l, t),
            Err(Denial::RateLimited { notify: false })
        );
        // Other sessions are unaffected.
        assert!(validate_request(&st, 6, &p, &mut l, t).is_ok());
        // The window slides: the first request expires at t0+60.
        assert!(validate_request(&st, 5, &p, &mut l, t0 + Duration::from_secs(60)).is_ok());
        // forget() clears a session completely.
        l.forget(5);
        l.prune(t0 + Duration::from_secs(200));
        assert_eq!(l.tracked(), 0);
    }

    #[test]
    fn certificate_required_by_default() {
        let st = state_with(&[(5, "A", 7, None), (6, "B", 7, Some("BB"))]);
        let now = Instant::now();
        let p = ChannelPolicy::default();
        assert!(p.require_cert());
        assert_eq!(
            validate_request(&st, 5, &p, &mut limiter(), now),
            Err(Denial::CertRequired)
        );
        assert_eq!(Denial::CertRequired.reason(), "cert_required");
        assert!(Denial::CertRequired.should_reply());
        assert!(validate_request(&st, 6, &p, &mut limiter(), now).is_ok());
        // Opt-out: cert-less users get `s<n>-nocert` identities.
        let lax = ChannelPolicy::default().with_require_cert(false);
        let s = validate_subject(&st, 5, &lax).unwrap();
        assert_eq!(s.cert_hash, "");
    }

    #[test]
    fn denial_reasons() {
        assert_eq!(Denial::BadPublicKey.reason(), "bad_public_key");
        assert!(Denial::RateLimited { notify: true }.should_reply());
        assert!(!Denial::RateLimited { notify: false }.should_reply());
        assert!(!Denial::Busy.should_reply());
    }
}
