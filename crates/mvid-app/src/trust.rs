//! Bridge trust and transport mode selection.
//!
//! A bridge announces itself with `Signal::BridgeHello`. We only use it when
//! the sender's certificate hash (`from_hash`, as reported by Mumble at receipt
//! time) is trusted by one of:
//!
//! 1. the tag in the root channel description ([`TrustSource::RootTag`]),
//! 2. a hash the user pinned for this server ([`TrustSource::Pinned`]),
//! 3. a hash listed in the config for every server ([`TrustSource::Config`]).
//!
//! Trust is re-evaluated on every bridge message because Mumble session ids
//! get reused: a message from the bridge's old session id but a different
//! certificate is ignored.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use mvid_proto::tag::hash_eq;

use crate::config::Config;

/// Why a bridge is trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustSource {
    RootTag,
    Pinned,
    Config,
}

impl TrustSource {
    /// Short human-readable label.
    pub fn label(self) -> &'static str {
        match self {
            TrustSource::RootTag => "server tag",
            TrustSource::Pinned => "pinned",
            TrustSource::Config => "config",
        }
    }
}

/// Inputs to a trust decision.
#[derive(Clone, Copy, Debug)]
pub struct TrustInputs<'a> {
    /// Bridge hash from the root channel description tag, if read.
    pub root_tag: Option<&'a str>,
    /// `getServerHash` of the current server.
    pub server_hash: Option<&'a str>,
    pub config: &'a Config,
}

/// Decide whether a sender certificate hash is a trusted bridge.
pub fn evaluate(from_hash: &str, inp: TrustInputs<'_>) -> Option<TrustSource> {
    if from_hash.is_empty() {
        return None;
    }
    if inp.root_tag.is_some_and(|t| hash_eq(t, from_hash)) {
        return Some(TrustSource::RootTag);
    }
    if let Some(server) = inp.server_hash
        && inp
            .config
            .pinned_bridge(server)
            .is_some_and(|p| hash_eq(p, from_hash))
    {
        return Some(TrustSource::Pinned);
    }
    if inp
        .config
        .trusted_bridges
        .iter()
        .any(|h| hash_eq(h, from_hash))
    {
        return Some(TrustSource::Config);
    }
    None
}

/// Transport used for video.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Direct WebRTC between apps, negotiated over plugin data.
    P2p,
    /// LiveKit room via a trusted mvid-bridge.
    Sfu { bridge_session: u32, url: String },
}

impl Mode {
    pub fn label(&self) -> &'static str {
        match self {
            Mode::P2p => "P2P",
            Mode::Sfu { .. } => "SFU",
        }
    }
}

/// The most recent bridge announcement we saw on this server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownBridge {
    pub session: u32,
    pub hash: String,
    pub url: String,
    pub trusted: Option<TrustSource>,
    pub last_seen: Instant,
}

/// A trust-on-first-use question for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TofuPrompt {
    pub server_hash: String,
    pub bridge_hash: String,
    pub url: String,
    /// Mumble name of the announcing user (anyone can announce a bridge, so
    /// the user needs this to tell candidates apart).
    pub from_name: String,
}

/// Untrusted bridge announcements kept per server (oldest evicted).
const MAX_CANDIDATES: usize = 8;

/// What changed after feeding a bridge message to [`BridgeTracker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeUpdate {
    /// Nothing relevant changed.
    Unchanged,
    /// The effective [`Mode`] may have changed; re-read [`BridgeTracker::mode`].
    ModeChanged,
    /// An untrusted bridge appeared; ask the user.
    AskUser(TofuPrompt),
}

/// Tracks the bridge for the current server and decides the [`Mode`].
#[derive(Debug, Default)]
pub struct BridgeTracker {
    bridge: Option<KnownBridge>,
    /// Untrusted announcers on this server by certificate hash, so a later
    /// pin or root tag can promote the right one (with its own session and
    /// URL) even after another announcer replaced `bridge`.
    candidates: HashMap<String, KnownBridge>,
    root_tag: Option<String>,
    server_hash: Option<String>,
    /// Bridge hashes the user declined this run (per server).
    declined: HashSet<(String, String)>,
    /// Prompts raised on the current server connection, so each candidate
    /// is asked once. The caller must queue (not drop) every
    /// [`BridgeUpdate::AskUser`]; this is cleared on server change, together
    /// with the caller's prompt queue.
    asked: HashSet<(String, String)>,
    /// Set when token requests to the bridge failed; forces P2P until the
    /// bridge announces itself again.
    unreachable: bool,
}

impl BridgeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current server changed (or disconnected): forget everything per-server.
    pub fn set_server(&mut self, server_hash: Option<String>) {
        if self.server_hash != server_hash {
            self.server_hash = server_hash;
            self.bridge = None;
            self.candidates.clear();
            self.asked.clear();
            self.root_tag = None;
            self.unreachable = false;
        }
    }

    pub fn server_hash(&self) -> Option<&str> {
        self.server_hash.as_deref()
    }

    pub fn root_tag(&self) -> Option<&str> {
        self.root_tag.as_deref()
    }

    pub fn bridge(&self) -> Option<&KnownBridge> {
        self.bridge.as_ref()
    }

    /// New root-description tag result. Returns true if the mode may change.
    pub fn set_root_tag(&mut self, tag: Option<String>, cfg: &Config) -> bool {
        self.root_tag = tag;
        self.reevaluate(cfg)
    }

    /// Re-check the stored bridge against the current trust inputs (after a
    /// config change, a pin, or a new root tag). If it is not trusted, an
    /// untrusted candidate that is trusted now is promoted. Returns true if
    /// the effective bridge or its trust changed.
    pub fn reevaluate(&mut self, cfg: &Config) -> bool {
        let inputs = TrustInputs {
            root_tag: self.root_tag.as_deref(),
            server_hash: self.server_hash.as_deref(),
            config: cfg,
        };
        let mut changed = false;
        if let Some(b) = &mut self.bridge {
            let t = evaluate(&b.hash, inputs);
            if t != b.trusted {
                b.trusted = t;
                changed = true;
            }
        }
        if self.bridge.as_ref().is_some_and(|b| b.trusted.is_some()) {
            return changed;
        }
        // Most recently seen trusted candidate wins.
        let promoted = self
            .candidates
            .values()
            .filter_map(|c| evaluate(&c.hash, inputs).map(|t| (c, t)))
            .max_by_key(|(c, _)| c.last_seen)
            .map(|(c, t)| KnownBridge {
                trusted: Some(t),
                ..c.clone()
            });
        if let Some(b) = promoted {
            tracing::info!(session = b.session, hash = %b.hash, "bridge candidate is trusted now");
            self.candidates.remove(&b.hash);
            if let Some(old) = self.bridge.take() {
                self.remember_candidate(old);
            }
            self.bridge = Some(b);
            self.unreachable = false;
            changed = true;
        }
        changed
    }

    fn remember_candidate(&mut self, b: KnownBridge) {
        if b.hash.is_empty() {
            return;
        }
        self.candidates.insert(b.hash.clone(), b);
        while self.candidates.len() > MAX_CANDIDATES {
            let Some(oldest) = self
                .candidates
                .values()
                .min_by_key(|c| c.last_seen)
                .map(|c| c.hash.clone())
            else {
                break;
            };
            self.candidates.remove(&oldest);
        }
    }

    /// Feed a `BridgeHello` from session `from` with certificate `from_hash`.
    pub fn on_bridge_hello(
        &mut self,
        from: u32,
        from_hash: &str,
        from_name: &str,
        url: &str,
        cfg: &Config,
        now: Instant,
    ) -> BridgeUpdate {
        let trusted = evaluate(
            from_hash,
            TrustInputs {
                root_tag: self.root_tag.as_deref(),
                server_hash: self.server_hash.as_deref(),
                config: cfg,
            },
        );
        let old_mode = self.mode();
        let url_ok = url.starts_with("wss://") || url.starts_with("ws://");
        if !url_ok {
            tracing::warn!(from, url, "bridge hello with unusable URL ignored");
            return BridgeUpdate::Unchanged;
        }
        match trusted {
            Some(_) => {
                let was_unreachable = self.unreachable;
                self.unreachable = false;
                self.bridge = Some(KnownBridge {
                    session: from,
                    hash: from_hash.to_ascii_lowercase(),
                    url: url.to_string(),
                    trusted,
                    last_seen: now,
                });
                if self.mode() != old_mode || was_unreachable {
                    BridgeUpdate::ModeChanged
                } else {
                    BridgeUpdate::Unchanged
                }
            }
            None => {
                let known = KnownBridge {
                    session: from,
                    hash: from_hash.to_ascii_lowercase(),
                    url: url.to_string(),
                    trusted: None,
                    last_seen: now,
                };
                self.remember_candidate(known.clone());
                // Never let an untrusted sender displace a trusted bridge.
                if self.bridge.as_ref().is_some_and(|b| b.trusted.is_some()) {
                    return BridgeUpdate::Unchanged;
                }
                self.bridge = Some(known);
                let Some(server) = self.server_hash.clone() else {
                    return BridgeUpdate::Unchanged;
                };
                if from_hash.is_empty() {
                    return BridgeUpdate::Unchanged;
                }
                let key = (server.clone(), from_hash.to_ascii_lowercase());
                if self.declined.contains(&key) || !self.asked.insert(key) {
                    return BridgeUpdate::Unchanged;
                }
                BridgeUpdate::AskUser(TofuPrompt {
                    server_hash: server,
                    bridge_hash: from_hash.to_ascii_lowercase(),
                    url: url.to_string(),
                    from_name: from_name.to_string(),
                })
            }
        }
    }

    /// The user declined to trust `bridge_hash` on `server_hash` (this run).
    pub fn decline(&mut self, server_hash: &str, bridge_hash: &str) {
        self.declined
            .insert((server_hash.to_string(), bridge_hash.to_ascii_lowercase()));
    }

    /// Whether a bridge message from `from`/`from_hash` comes from the current
    /// trusted bridge (session *and* certificate must match).
    pub fn is_trusted_sender(&self, from: u32, from_hash: &str) -> bool {
        self.bridge.as_ref().is_some_and(|b| {
            b.trusted.is_some() && b.session == from && hash_eq(&b.hash, from_hash)
        })
    }

    /// The bridge stopped answering token requests; fall back to P2P.
    pub fn mark_unreachable(&mut self) {
        self.unreachable = true;
    }

    pub fn is_unreachable(&self) -> bool {
        self.unreachable
    }

    /// A user left the server; if it was the bridge, forget it.
    pub fn session_gone(&mut self, session: u32) -> bool {
        self.candidates.retain(|_, c| c.session != session);
        if self.bridge.as_ref().is_some_and(|b| b.session == session) {
            self.bridge = None;
            return true;
        }
        false
    }

    /// Effective transport mode.
    pub fn mode(&self) -> Mode {
        match &self.bridge {
            Some(b) if b.trusted.is_some() && !self.unreachable => Mode::Sfu {
                bridge_session: b.session,
                url: b.url.clone(),
            },
            _ => Mode::P2p,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const URL: &str = "wss://lk.example.org";

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn evaluate_sources() {
        let mut c = cfg();
        fn base(c: &Config) -> TrustInputs<'_> {
            TrustInputs {
                root_tag: None,
                server_hash: Some("srv"),
                config: c,
            }
        }
        assert_eq!(evaluate(H1, base(&c)), None);
        assert_eq!(evaluate("", base(&c)), None);
        assert_eq!(
            evaluate(
                H1,
                TrustInputs {
                    root_tag: Some(&H1.to_uppercase()),
                    ..base(&c)
                }
            ),
            Some(TrustSource::RootTag)
        );
        c.pin_bridge("srv", H1);
        assert_eq!(evaluate(H1, base(&c)), Some(TrustSource::Pinned));
        assert_eq!(
            evaluate(
                H1,
                TrustInputs {
                    server_hash: Some("other"),
                    ..base(&c)
                }
            ),
            None
        );
        c.trusted_bridges.push(H2.into());
        assert_eq!(evaluate(H2, base(&c)), Some(TrustSource::Config));
    }

    #[test]
    fn untrusted_bridge_asks_once_and_stays_p2p() {
        let c = cfg();
        let mut t = BridgeTracker::new();
        t.set_server(Some("srv".into()));
        let now = Instant::now();
        let u = t.on_bridge_hello(7, H1, "bot", URL, &c, now);
        assert!(matches!(u, BridgeUpdate::AskUser(ref p) if p.bridge_hash == H1));
        assert_eq!(t.mode(), Mode::P2p);
        assert_eq!(
            t.on_bridge_hello(7, H1, "bot", URL, &c, now),
            BridgeUpdate::Unchanged
        );
        assert!(!t.is_trusted_sender(7, H1));
    }

    #[test]
    fn root_tag_makes_sfu_and_session_reuse_is_rejected() {
        let c = cfg();
        let mut t = BridgeTracker::new();
        t.set_server(Some("srv".into()));
        t.set_root_tag(Some(H1.into()), &c);
        let now = Instant::now();
        assert_eq!(
            t.on_bridge_hello(7, H1, "bot", URL, &c, now),
            BridgeUpdate::ModeChanged
        );
        assert_eq!(
            t.mode(),
            Mode::Sfu {
                bridge_session: 7,
                url: URL.into()
            }
        );
        assert!(t.is_trusted_sender(7, H1));
        // Same session id, different certificate: not the bridge.
        assert!(!t.is_trusted_sender(7, H2));
        // An impostor announcing itself does not replace the trusted bridge.
        assert_eq!(
            t.on_bridge_hello(9, H2, "bot", URL, &c, now),
            BridgeUpdate::Unchanged
        );
        assert!(t.is_trusted_sender(7, H1));
    }

    #[test]
    fn tag_arriving_late_and_pin_reevaluate() {
        let mut c = cfg();
        let mut t = BridgeTracker::new();
        t.set_server(Some("srv".into()));
        let now = Instant::now();
        let _ = t.on_bridge_hello(7, H1, "bot", URL, &c, now);
        assert_eq!(t.mode(), Mode::P2p);
        c.pin_bridge("srv", H1);
        assert!(t.reevaluate(&c));
        assert!(matches!(t.mode(), Mode::Sfu { .. }));
        c.pinned_bridges.clear();
        assert!(t.reevaluate(&c));
        assert_eq!(t.mode(), Mode::P2p);
        assert!(t.set_root_tag(Some(H1.into()), &c));
        assert!(matches!(t.mode(), Mode::Sfu { .. }));
    }

    #[test]
    fn unreachable_and_server_change() {
        let c = cfg();
        let mut t = BridgeTracker::new();
        t.set_server(Some("srv".into()));
        t.set_root_tag(Some(H1.into()), &c);
        let now = Instant::now();
        let _ = t.on_bridge_hello(7, H1, "bot", URL, &c, now);
        t.mark_unreachable();
        assert_eq!(t.mode(), Mode::P2p);
        assert_eq!(
            t.on_bridge_hello(7, H1, "bot", URL, &c, now),
            BridgeUpdate::ModeChanged
        );
        assert!(matches!(t.mode(), Mode::Sfu { .. }));
        assert!(t.session_gone(7));
        assert_eq!(t.mode(), Mode::P2p);
        let _ = t.on_bridge_hello(7, H1, "bot", URL, &c, now);
        t.set_server(Some("other".into()));
        assert_eq!(t.mode(), Mode::P2p);
        assert!(t.bridge().is_none());
    }

    /// Two untrusted announcers: both are asked (the caller queues them),
    /// and pinning the first one promotes it even though the second one
    /// replaced the displayed bridge in the meantime.
    #[test]
    fn competing_candidates_and_pin_promotes_the_right_one() {
        let mut c = cfg();
        let mut t = BridgeTracker::new();
        t.set_server(Some("srv".into()));
        let now = Instant::now();
        let p1 = t.on_bridge_hello(7, H1, "real", URL, &c, now);
        assert!(
            matches!(p1, BridgeUpdate::AskUser(ref p) if p.bridge_hash == H1 && p.from_name == "real")
        );
        let later = now + std::time::Duration::from_secs(1);
        let p2 = t.on_bridge_hello(9, H2, "evil", "wss://evil.example", &c, later);
        assert!(
            matches!(p2, BridgeUpdate::AskUser(ref p) if p.bridge_hash == H2 && p.from_name == "evil")
        );
        assert_eq!(t.bridge().map(|b| b.session), Some(9));
        // User trusts the real one.
        c.pin_bridge("srv", H1);
        assert!(t.reevaluate(&c));
        assert_eq!(
            t.mode(),
            Mode::Sfu {
                bridge_session: 7,
                url: URL.into()
            }
        );
        assert!(t.is_trusted_sender(7, H1));
        assert!(!t.is_trusted_sender(9, H2));
        // A root tag naming a candidate also promotes it.
        let mut t = BridgeTracker::new();
        t.set_server(Some("srv".into()));
        let c = cfg();
        let _ = t.on_bridge_hello(7, H1, "real", URL, &c, now);
        let _ = t.on_bridge_hello(9, H2, "evil", URL, &c, later);
        assert!(t.set_root_tag(Some(H1.into()), &c));
        assert!(t.is_trusted_sender(7, H1));
    }

    #[test]
    fn prompts_are_asked_again_after_reconnect() {
        let c = cfg();
        let mut t = BridgeTracker::new();
        t.set_server(Some("srv".into()));
        let now = Instant::now();
        assert!(matches!(
            t.on_bridge_hello(7, H1, "b", URL, &c, now),
            BridgeUpdate::AskUser(_)
        ));
        // Disconnect drops the (unanswered) prompt; the next connection asks again.
        t.set_server(None);
        t.set_server(Some("srv".into()));
        assert!(matches!(
            t.on_bridge_hello(7, H1, "b", URL, &c, now),
            BridgeUpdate::AskUser(_)
        ));
        // A declined bridge stays declined for the run.
        t.decline("srv", H1);
        t.set_server(None);
        t.set_server(Some("srv".into()));
        assert_eq!(
            t.on_bridge_hello(7, H1, "b", URL, &c, now),
            BridgeUpdate::Unchanged
        );
    }

    #[test]
    fn declined_is_not_asked_again_and_bad_url_ignored() {
        let c = cfg();
        let mut t = BridgeTracker::new();
        t.set_server(Some("srv".into()));
        t.decline("srv", H1);
        let now = Instant::now();
        assert_eq!(
            t.on_bridge_hello(7, H1, "bot", URL, &c, now),
            BridgeUpdate::Unchanged
        );
        assert_eq!(
            t.on_bridge_hello(8, H2, "bot", "http://x", &c, now),
            BridgeUpdate::Unchanged
        );
        assert!(t.bridge().map(|b| b.session) == Some(7));
    }
}
