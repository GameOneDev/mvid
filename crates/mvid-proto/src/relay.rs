//! P2P relaying: viewers re-stream a stream they receive to further viewers
//! (see `docs/design/p2p-relay.md`).
//!
//! The Mumble plugin decodes every [`Signal`], so new variants or fields would
//! not pass through an unchanged plugin. Relay signalling therefore uses two
//! carriers that an unchanged plugin forwards untouched:
//!
//! 1. **SDP capability attribute** — a session-level line
//!    `a=x-mvid-relay:1;cap=<n>[;depth=<d>]` in the SDP of every `Offer` and
//!    `Answer` a relay-capable app creates ([`add_sdp_relay_attr`]). It is
//!    stripped again before the SDP is applied ([`strip_sdp_relay_attr`]).
//! 2. **Tunnel** — `Signal::Answer { sid: 0, sdp: "mvid-relay:1:" + json }`
//!    carrying a [`RelayMsg`] ([`encode_tunnel`] / [`decode_tunnel`]). Sid 0
//!    is never a real session. An old app answers such a message with one
//!    rate-limited `Bye { sid: 0 }`, so tunnel messages only go to peers
//!    known to speak relay (plus one blind probe, see the design).

use serde::{Deserialize, Serialize};

use crate::{Signal, StreamKind};

/// Session id carrying tunnel messages; never a real session.
pub const RELAY_SID: u64 = 0;
/// Prefix of a tunnel payload (version 1).
pub const TUNNEL_PREFIX: &str = "mvid-relay:1:";
/// Name of the SDP attribute (`a=x-mvid-relay:...`).
pub const SDP_ATTR: &str = "x-mvid-relay";
/// Deepest position in a relay tree (direct viewers have depth 1).
pub const MAX_DEPTH: u8 = 3;
/// Upper bound of the relay capacity a node may advertise.
pub const RELAY_CAPACITY_LIMIT: u8 = 8;
/// Longest `avoid` / `path` list accepted.
pub const MAX_LIST: usize = 8;
/// Largest tunnel payload accepted (JSON, before the prefix).
pub const MAX_TUNNEL_JSON: usize = 1024;

/// Why a relay refused a [`RelayMsg::RelayWatch`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RelayRefusal {
    /// No free child slot.
    Full,
    /// Relaying is off (or direct connections are not allowed).
    NotRelaying,
    /// Not receiving that stream (yet).
    NotReady,
    /// The requester is upstream of us.
    Loop,
    /// The depth limit would be exceeded.
    Depth,
}

/// Relay protocol messages (carried in the tunnel).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "r")]
pub enum RelayMsg {
    /// Viewer → origin: request a stream, relay-aware. Answered like
    /// `Signal::Watch`: `Offer{sid}` (direct), [`RelayMsg::Redirect`] or
    /// `Reject{sid}`.
    #[serde(rename = "w")]
    Watch {
        sid: u64,
        kind: StreamKind,
        /// How many we could relay to (0 = relay off).
        cap: u8,
        /// Downstream peers we serve for this stream now.
        serving: u8,
        /// Depth of our subtree (0 = no children).
        height: u8,
        /// Relays that failed or refused us recently.
        #[serde(default)]
        avoid: Vec<u32>,
    },
    /// Origin (or a full relay) → viewer: watch through `via`.
    #[serde(rename = "rd")]
    Redirect {
        sid: u64,
        kind: StreamKind,
        origin: u32,
        via: u32,
        /// The depth the viewer will have.
        depth: u8,
    },
    /// Viewer → relay: send me `origin`'s `kind`. Answered with a normal
    /// `Signal::Offer{sid}`, a [`RelayMsg::RelayReject`] or a
    /// [`RelayMsg::Redirect`].
    #[serde(rename = "rw")]
    RelayWatch {
        sid: u64,
        origin: u32,
        kind: StreamKind,
        /// Depth we will have (relay depth + 1).
        depth: u8,
        cap: u8,
        serving: u8,
        /// Depth of our subtree.
        #[serde(default)]
        height: u8,
    },
    /// Relay → viewer: refused.
    #[serde(rename = "rr")]
    RelayReject { sid: u64, reason: RelayRefusal },
    /// Viewer/relay → origin and → its parent: where I am in the tree.
    /// Sent unreliably (soft state, refreshed). `parent: None` = stopped.
    #[serde(rename = "st")]
    Status {
        origin: u32,
        kind: StreamKind,
        parent: Option<u32>,
        depth: u8,
        children: u8,
        /// Effective slots for this stream (used + free).
        cap: u8,
        /// Depth of our subtree (0 = no children).
        height: u8,
        /// Upstream established and frames arrived.
        up: bool,
    },
    /// Parent → child: our ancestry for this stream, from the origin down
    /// to the parent's own parent. The child appends the sender.
    #[serde(rename = "pa")]
    Path {
        origin: u32,
        kind: StreamKind,
        path: Vec<u32>,
    },
}

impl RelayMsg {
    /// Session id the message refers to, if any.
    pub fn sid(&self) -> Option<u64> {
        match self {
            RelayMsg::Watch { sid, .. }
            | RelayMsg::Redirect { sid, .. }
            | RelayMsg::RelayWatch { sid, .. }
            | RelayMsg::RelayReject { sid, .. } => Some(*sid),
            RelayMsg::Status { .. } | RelayMsg::Path { .. } => None,
        }
    }

    /// Whether the message is sent reliably (`Path`, `Watch`, `RelayWatch`)
    /// or best effort (`Status`, `Redirect`, `RelayReject`).
    pub fn reliable(&self) -> bool {
        matches!(
            self,
            RelayMsg::Watch { .. } | RelayMsg::RelayWatch { .. } | RelayMsg::Path { .. }
        )
    }

    /// Clamp received values into their limits.
    pub fn sanitized(mut self) -> Self {
        let cap_l = |c: &mut u8| *c = (*c).min(RELAY_CAPACITY_LIMIT);
        let depth_l = |d: &mut u8| *d = (*d).min(MAX_DEPTH + 1);
        match &mut self {
            RelayMsg::Watch {
                cap,
                serving,
                height,
                avoid,
                ..
            } => {
                cap_l(cap);
                cap_l(serving);
                depth_l(height);
                avoid.truncate(MAX_LIST);
            }
            RelayMsg::Redirect { depth, .. } => depth_l(depth),
            RelayMsg::RelayWatch {
                depth,
                cap,
                serving,
                height,
                ..
            } => {
                depth_l(depth);
                cap_l(cap);
                cap_l(serving);
                depth_l(height);
            }
            RelayMsg::RelayReject { .. } => {}
            RelayMsg::Status {
                depth,
                children,
                cap,
                height,
                ..
            } => {
                depth_l(depth);
                cap_l(children);
                cap_l(cap);
                depth_l(height);
            }
            RelayMsg::Path { path, .. } => path.truncate(MAX_LIST),
        }
        self
    }
}

/// Wrap a relay message into the tunnel signal (`Answer { sid: 0 }`).
pub fn encode_tunnel(msg: &RelayMsg) -> Signal {
    let json = serde_json::to_string(msg).unwrap_or_default();
    Signal::Answer {
        sid: RELAY_SID,
        sdp: format!("{TUNNEL_PREFIX}{json}"),
    }
}

/// Whether `signal` is a tunnel carrier (`Answer { sid: 0 }`), decodable or not.
pub fn is_tunnel(signal: &Signal) -> bool {
    matches!(signal, Signal::Answer { sid: RELAY_SID, .. })
}

/// The relay message in a tunnel signal (clamped), or `None` for anything
/// else (other signals, garbage, other versions, oversize payloads).
pub fn decode_tunnel(signal: &Signal) -> Option<RelayMsg> {
    let Signal::Answer {
        sid: RELAY_SID,
        sdp,
    } = signal
    else {
        return None;
    };
    let json = sdp.strip_prefix(TUNNEL_PREFIX)?;
    if json.len() > MAX_TUNNEL_JSON {
        return None;
    }
    serde_json::from_str::<RelayMsg>(json)
        .ok()
        .map(RelayMsg::sanitized)
}

/// Parsed SDP capability attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SdpRelayAttr {
    /// How many viewers the sender can relay to (0 = speaks relay, relaying off).
    pub cap: u8,
    /// In a relay's offer: the depth the receiving viewer will have.
    pub depth: Option<u8>,
}

/// The attribute line (without `a=` and line ending).
pub fn sdp_relay_attr(attr: SdpRelayAttr) -> String {
    let mut s = format!("{SDP_ATTR}:1;cap={}", attr.cap.min(RELAY_CAPACITY_LIMIT));
    if let Some(d) = attr.depth {
        s.push_str(&format!(";depth={}", d.min(MAX_DEPTH + 1)));
    }
    s
}

/// `sdp` with the attribute inserted in the session part (before the first
/// `m=` line). An existing attribute line is replaced.
pub fn add_sdp_relay_attr(sdp: &str, attr: SdpRelayAttr) -> String {
    let stripped = strip_sdp_relay_attr(sdp);
    let eol = if stripped.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let line = format!("a={}{eol}", sdp_relay_attr(attr));
    let pos = if stripped.starts_with("m=") {
        Some(0)
    } else {
        stripped.find("\nm=").map(|i| i + 1)
    };
    match pos {
        Some(p) => {
            let mut out = String::with_capacity(stripped.len() + line.len());
            out.push_str(&stripped[..p]);
            out.push_str(&line);
            out.push_str(&stripped[p..]);
            out
        }
        None => {
            let mut out = stripped;
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(eol);
            }
            out.push_str(&line);
            out
        }
    }
}

/// The capability attribute of `sdp` (session part only), if present.
/// Unknown `;key=value` parts are ignored, so later versions can extend it.
pub fn parse_sdp_relay_attr(sdp: &str) -> Option<SdpRelayAttr> {
    let prefix = format!("a={SDP_ATTR}:");
    for line in sdp.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with("m=") {
            return None;
        }
        let Some(rest) = line.strip_prefix(&prefix) else {
            continue;
        };
        let mut parts = rest.split(';');
        let version = parts.next()?.trim();
        if version.parse::<u32>().ok()? < 1 {
            return None;
        }
        let mut attr = SdpRelayAttr::default();
        for p in parts {
            let Some((k, v)) = p.split_once('=') else {
                continue;
            };
            match k.trim() {
                "cap" => {
                    if let Ok(c) = v.trim().parse::<u32>() {
                        attr.cap = c.min(u32::from(RELAY_CAPACITY_LIMIT)) as u8;
                    }
                }
                "depth" => {
                    if let Ok(d) = v.trim().parse::<u32>() {
                        attr.depth = Some(d.min(u32::from(MAX_DEPTH) + 1) as u8);
                    }
                }
                _ => {}
            }
        }
        return Some(attr);
    }
    None
}

/// `sdp` without any capability attribute line.
pub fn strip_sdp_relay_attr(sdp: &str) -> String {
    let prefix = format!("a={SDP_ATTR}:");
    if !sdp.contains(&prefix) {
        return sdp.to_string();
    }
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split_inclusive('\n') {
        if !line.starts_with(&prefix) {
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame;

    fn samples() -> Vec<RelayMsg> {
        vec![
            RelayMsg::Watch {
                sid: u64::MAX,
                kind: StreamKind::Screen,
                cap: 2,
                serving: 1,
                height: 1,
                avoid: vec![u32::MAX; MAX_LIST],
            },
            RelayMsg::Redirect {
                sid: 7,
                kind: StreamKind::Camera,
                origin: 1,
                via: 2,
                depth: 2,
            },
            RelayMsg::RelayWatch {
                sid: 9,
                origin: 1,
                kind: StreamKind::Screen,
                depth: 2,
                cap: 2,
                serving: 0,
                height: 0,
            },
            RelayMsg::RelayReject {
                sid: 9,
                reason: RelayRefusal::NotReady,
            },
            RelayMsg::Status {
                origin: 1,
                kind: StreamKind::Screen,
                parent: Some(u32::MAX),
                depth: 2,
                children: 2,
                cap: 2,
                height: 1,
                up: true,
            },
            RelayMsg::Path {
                origin: 1,
                kind: StreamKind::Screen,
                path: vec![u32::MAX; MAX_LIST],
            },
        ]
    }

    #[test]
    fn tunnel_round_trip_and_size() {
        for m in samples() {
            let s = encode_tunnel(&m);
            assert!(is_tunnel(&s));
            assert_eq!(decode_tunnel(&s), Some(m.clone()));
            // One plugin message (one chunk) each, with room to spare.
            let Signal::Answer { sdp, .. } = &s else {
                unreachable!()
            };
            assert!(sdp.len() < 400, "{m:?}: {} bytes", sdp.len());
            let bytes = frame::encode_signal(&s).unwrap();
            assert!(bytes.len() < 900, "{m:?}: {} bytes encoded", bytes.len());
        }
    }

    #[test]
    fn tunnel_is_a_plain_answer_for_old_decoders() {
        let s = encode_tunnel(&samples()[0]);
        // Round trip through the wire format an old plugin decodes.
        let bytes = frame::encode_signal(&s).unwrap();
        let back = frame::decode_signal(&bytes).unwrap();
        assert!(matches!(back, Signal::Answer { sid: 0, .. }));
        assert_eq!(back, s);
    }

    #[test]
    fn garbage_is_not_decoded() {
        for sdp in [
            "v=0\r\n",
            "mvid-relay:1:{",
            "mvid-relay:2:{\"r\":\"w\"}",
            "mvid-relay:1:{\"r\":\"zz\"}",
        ] {
            let s = Signal::Answer {
                sid: 0,
                sdp: sdp.into(),
            };
            assert_eq!(decode_tunnel(&s), None, "{sdp}");
        }
        let ok = encode_tunnel(&samples()[1]);
        let Signal::Answer { sdp, .. } = ok else {
            unreachable!()
        };
        // Only sid 0 carries the tunnel.
        assert_eq!(decode_tunnel(&Signal::Answer { sid: 5, sdp }), None);
        let big = format!("{TUNNEL_PREFIX}{}", " ".repeat(MAX_TUNNEL_JSON + 1));
        assert_eq!(decode_tunnel(&Signal::Answer { sid: 0, sdp: big }), None);
    }

    #[test]
    fn received_values_are_clamped() {
        let json = r#"{"r":"w","sid":3,"kind":"screen","cap":200,"serving":99,"height":50,
            "avoid":[1,2,3,4,5,6,7,8,9,10,11]}"#;
        let s = Signal::Answer {
            sid: 0,
            sdp: format!("{TUNNEL_PREFIX}{json}"),
        };
        let Some(RelayMsg::Watch {
            cap,
            serving,
            height,
            avoid,
            ..
        }) = decode_tunnel(&s)
        else {
            panic!("not decoded")
        };
        assert_eq!(cap, RELAY_CAPACITY_LIMIT);
        assert_eq!(serving, RELAY_CAPACITY_LIMIT);
        assert_eq!(height, MAX_DEPTH + 1);
        assert_eq!(avoid.len(), MAX_LIST);
        // Missing optional fields default.
        let json = r#"{"r":"rw","sid":3,"origin":1,"kind":"camera","depth":2,"cap":1,"serving":0}"#;
        let s = Signal::Answer {
            sid: 0,
            sdp: format!("{TUNNEL_PREFIX}{json}"),
        };
        assert!(matches!(
            decode_tunnel(&s),
            Some(RelayMsg::RelayWatch { height: 0, .. })
        ));
    }

    const SDP: &str = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
        a=group:BUNDLE 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\n";

    #[test]
    fn sdp_attr_add_parse_strip() {
        assert_eq!(parse_sdp_relay_attr(SDP), None);
        let a = SdpRelayAttr {
            cap: 2,
            depth: None,
        };
        let with = add_sdp_relay_attr(SDP, a);
        assert!(
            with.contains("a=group:BUNDLE 0\r\na=x-mvid-relay:1;cap=2\r\nm=video"),
            "{with}"
        );
        assert_eq!(parse_sdp_relay_attr(&with), Some(a));
        assert_eq!(strip_sdp_relay_attr(&with), SDP);
        // Replacing keeps one line.
        let b = SdpRelayAttr {
            cap: 0,
            depth: Some(2),
        };
        let with2 = add_sdp_relay_attr(&with, b);
        assert_eq!(with2.matches("x-mvid-relay").count(), 1);
        assert_eq!(parse_sdp_relay_attr(&with2), Some(b));
        assert!(with2.contains("a=x-mvid-relay:1;cap=0;depth=2\r\n"));
        // Unknown parts ignored, values clamped; media-level lines ignored.
        let ext = SDP.replace(
            "t=0 0\r\n",
            "t=0 0\r\na=x-mvid-relay:3;foo=bar;cap=99;x\r\n",
        );
        assert_eq!(
            parse_sdp_relay_attr(&ext),
            Some(SdpRelayAttr {
                cap: RELAY_CAPACITY_LIMIT,
                depth: None
            })
        );
        let media = format!("{SDP}a=x-mvid-relay:1;cap=2\r\n");
        assert_eq!(parse_sdp_relay_attr(&media), None);
        // LF-only input stays LF-only.
        let lf = SDP.replace("\r\n", "\n");
        let with_lf = add_sdp_relay_attr(&lf, a);
        assert!(!with_lf.contains('\r'));
        assert_eq!(parse_sdp_relay_attr(&with_lf), Some(a));
        assert_eq!(strip_sdp_relay_attr(&with_lf), lf);
    }
}
