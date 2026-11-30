//! Shared protocol for mvid: Mumble video chat / screen share.
//!
//! * [`signal`] — messages exchanged between peers (and the bridge) over Mumble
//!   plugin data (`sendData` / `PluginDataTransmission`).
//! * [`frame`] — CBOR + deflate encoding, chunking into ≤1000-byte Mumble plugin
//!   messages, and reassembly.
//! * [`pacer`] — client-side token bucket that keeps us under Murmur's silent
//!   per-user plugin-message rate limit.
//! * [`transport`] — sans-IO reliable transport (ACK + retransmit + dedupe)
//!   built on the above. Used by `mvid-plugin` and `mvid-bridge`.
//! * [`relay`] — P2P relaying (viewers re-stream to viewers): tunnel and SDP
//!   capability attribute, carried through an unchanged plugin.
//! * [`ipc`] — JSON-lines messages between `mvid-plugin` and `mvid-app`.
//! * [`launch`] — how the plugin starts the app (CLI args / `mvid://` URLs).
//! * [`tag`] — the bridge trust tag in the root channel description.
//! * [`identity`] — LiveKit room / participant identity naming.
//! * [`seal`] (feature `crypto`) — sealed-box encryption of LiveKit tokens.
//! * [`release`] — the GitHub release contract the plugin's and the app's
//!   updaters rely on (release JSON, version rules, asset names, `SHA256SUMS`).

pub mod frame;
pub mod identity;
pub mod ipc;
pub mod launch;
pub mod pacer;
pub mod relay;
pub mod release;
#[cfg(feature = "crypto")]
pub mod seal;
pub mod signal;
pub mod tag;
pub mod transport;

pub use signal::{Caps, RejectReason, Signal, StreamKind};

/// Protocol version carried in `Hello` / `BridgeHello`.
pub const PROTOCOL_VERSION: u16 = 1;

/// Prefix of every Mumble plugin-data `dataID` we send or accept.
pub const DATA_ID_PREFIX: &str = "mvid/";

/// Mumble's hard limit on plugin-data payload size (client and server).
/// See `src/MumbleConstants.h`: `MAX_DATA_LENGTH = 1000`.
pub const MUMBLE_MAX_DATA_LENGTH: usize = 1000;

/// Mumble's hard limit on the `dataID` length. `MAX_DATA_ID_LENGTH = 100`.
pub const MUMBLE_MAX_DATA_ID_LENGTH: usize = 100;

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("encode error: {0}")]
    Encode(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("message too large: {0} bytes after compression (max {1})")]
    TooLarge(usize, usize),
    #[error("no receivers")]
    NoReceivers,
    #[error("crypto error: {0}")]
    Crypto(String),
}
