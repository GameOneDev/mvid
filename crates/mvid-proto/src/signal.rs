//! Messages carried over Mumble plugin data.
//!
//! Presence (`Hello`, `State`) and transport (`Ack`) messages are consumed by
//! `mvid-plugin` itself. Media negotiation and bridge messages are forwarded to
//! `mvid-app` (see [`Signal::is_for_app`]).

use serde::{Deserialize, Serialize};

/// What kind of video a stream carries.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    Screen,
    Camera,
}

impl StreamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StreamKind::Screen => "screen",
            StreamKind::Camera => "camera",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "screen" => Some(StreamKind::Screen),
            "camera" => Some(StreamKind::Camera),
            _ => None,
        }
    }
}

/// Capabilities advertised in `Hello`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct Caps {
    /// Can do direct peer-to-peer WebRTC.
    #[serde(default)]
    pub p2p: bool,
    /// Can join a LiveKit SFU room via mvid-bridge.
    #[serde(default)]
    pub sfu: bool,
    /// Video codecs the app can decode, lowercase (e.g. "vp8", "vp9", "av1", "h264").
    #[serde(default)]
    pub codecs: Vec<String>,
}

/// Why a `Watch` request was refused.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// Sharer is not currently publishing that stream kind.
    NotSharing,
    /// Sharer reached its P2P viewer cap; use the bridge.
    TooManyViewers,
    /// Sharer's companion app is not running.
    NoApp,
    /// Peers are in different channels.
    WrongChannel,
    /// Anything else.
    Other,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "t")]
pub enum Signal {
    /// Presence probe / reply. Sent by the plugin to channel members on sync and
    /// on channel change (`reply: false`); receivers answer directly with
    /// `reply: true`. `app` tells whether the companion app is connected.
    #[serde(rename = "hello")]
    Hello {
        v: u16,
        caps: Caps,
        reply: bool,
        app: bool,
    },

    /// What the sender is publishing right now. `seq` increases monotonically
    /// per sender so stale states can be dropped.
    #[serde(rename = "state")]
    State {
        seq: u32,
        screen: bool,
        camera: bool,
        /// The screen share carries computer audio right now. Absent in
        /// messages from older versions (= false).
        #[serde(default)]
        screen_audio: bool,
    },

    /// Transport acknowledgement of reliable message ids.
    #[serde(rename = "ack")]
    Ack { ids: Vec<u32> },

    /// P2P: viewer asks the sharer to start sending `kind`. The sharer answers
    /// with `Offer` (same `sid`) or `Reject`.
    #[serde(rename = "watch")]
    Watch { sid: u64, kind: StreamKind },

    /// P2P: viewer stops watching.
    #[serde(rename = "unwatch")]
    Unwatch { sid: u64 },

    /// P2P: complete (non-trickle) SDP offer from the sharer.
    #[serde(rename = "offer")]
    Offer {
        sid: u64,
        kind: StreamKind,
        sdp: String,
    },

    /// P2P: complete SDP answer from the viewer.
    #[serde(rename = "answer")]
    Answer { sid: u64, sdp: String },

    /// P2P: sharer refuses a `Watch`.
    #[serde(rename = "reject")]
    Reject { sid: u64, reason: RejectReason },

    /// P2P: either side tears down session `sid`.
    #[serde(rename = "bye")]
    Bye { sid: u64 },

    /// Bridge announces itself. `url` is the LiveKit WebSocket URL (wss://…).
    /// Trust is decided by the receiver by comparing the sender's certificate
    /// hash, never by this message's content.
    #[serde(rename = "bhello")]
    BridgeHello { v: u16, url: String },

    /// Client asks the bridge for a LiveKit token for its current channel.
    /// `pk` is a 32-byte X25519 public key the token is sealed to.
    #[serde(rename = "treq")]
    TokenRequest {
        req: u32,
        #[serde(with = "serde_bytes")]
        pk: Vec<u8>,
    },

    /// Bridge reply: LiveKit JWT sealed to the requester's `pk`.
    #[serde(rename = "tok")]
    Token {
        req: u32,
        url: String,
        room: String,
        identity: String,
        #[serde(with = "serde_bytes")]
        sealed: Vec<u8>,
        /// Unix seconds when the JWT expires.
        exp: u64,
    },

    /// Bridge refuses a token request.
    #[serde(rename = "terr")]
    TokenError { req: u32, reason: String },
}

impl Signal {
    /// The Mumble `dataID` this signal is sent under.
    pub fn data_id(&self) -> &'static str {
        match self {
            Signal::Hello { .. } => "mvid/hello",
            Signal::State { .. } => "mvid/state",
            Signal::Ack { .. } => "mvid/ack",
            Signal::Watch { .. }
            | Signal::Unwatch { .. }
            | Signal::Offer { .. }
            | Signal::Answer { .. }
            | Signal::Reject { .. }
            | Signal::Bye { .. } => "mvid/sig",
            Signal::BridgeHello { .. } => "mvid/bridge-hello",
            Signal::TokenRequest { .. } => "mvid/tok-req",
            Signal::Token { .. } | Signal::TokenError { .. } => "mvid/tok",
        }
    }

    /// Whether `mvid-plugin` forwards this signal to `mvid-app` (as opposed to
    /// consuming it itself).
    pub fn is_for_app(&self) -> bool {
        !matches!(
            self,
            Signal::Hello { .. } | Signal::State { .. } | Signal::Ack { .. }
        )
    }

    /// Whether this signal should normally be sent reliably (ACK + retransmit).
    pub fn default_reliable(&self) -> bool {
        matches!(
            self,
            Signal::Watch { .. }
                | Signal::Unwatch { .. }
                | Signal::Offer { .. }
                | Signal::Answer { .. }
                | Signal::Reject { .. }
                | Signal::Bye { .. }
                | Signal::State { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_ids_are_namespaced_and_short() {
        let samples = [
            Signal::Hello {
                v: 1,
                caps: Caps::default(),
                reply: false,
                app: false,
            },
            Signal::Ack { ids: vec![] },
            Signal::Bye { sid: 1 },
            Signal::BridgeHello {
                v: 1,
                url: String::new(),
            },
            Signal::TokenError {
                req: 0,
                reason: String::new(),
            },
        ];
        for s in samples {
            assert!(s.data_id().starts_with(crate::DATA_ID_PREFIX));
            assert!(s.data_id().len() <= crate::MUMBLE_MAX_DATA_ID_LENGTH);
        }
    }

    #[test]
    fn json_roundtrip() {
        let s = Signal::Offer {
            sid: 42,
            kind: StreamKind::Screen,
            sdp: "v=0".into(),
        };
        let j = serde_json::to_string(&s).unwrap();
        assert!(j.contains("\"t\":\"offer\""));
        let back: Signal = serde_json::from_str(&j).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn state_from_older_versions_decodes() {
        // No `screen_audio` (older sender): false.
        let j = r#"{"t":"state","seq":3,"screen":true,"camera":false}"#;
        let s: Signal = serde_json::from_str(j).unwrap();
        assert_eq!(
            s,
            Signal::State {
                seq: 3,
                screen: true,
                camera: false,
                screen_audio: false
            }
        );
        // Newer field round-trips; older receivers ignore it.
        let s = Signal::State {
            seq: 4,
            screen: true,
            camera: false,
            screen_audio: true,
        };
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Signal>(&j).unwrap(), s);
    }
}
