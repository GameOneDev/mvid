//! `mvid-devserver`: a minimal Mumble server for local development and
//! automated tests of mvid (no Murmur or Docker needed).
//!
//! What it implements (Murmur-compatible enough for the Mumble 1.5 desktop
//! client and for `mvid_mumble::Client`):
//!
//! * TLS (rustls) with a persistent or in-memory self-signed certificate;
//!   client certificates are requested but any is accepted; a user's hash is
//!   the SHA-1 of its DER certificate.
//! * Handshake in Murmur's order: `Version`, then after `Authenticate`
//!   `CryptSetup` (fresh random key and nonces per user), `CodecVersion`
//!   (Opus), the channel tree, all users, `ServerSync`, `ServerConfig`. There
//!   is no UDP socket: the desktop client needs a valid crypt state before it
//!   sends any audio, but its UDP probes go unanswered, so it falls back to
//!   tunnelling voice over TCP.
//! * User names are checked against Murmur's default `username` regex
//!   (configurable); session ids are reused like Murmur does (or eagerly, see
//!   [`config::SessionAllocation`]).
//! * Channel descriptions follow Murmur's blob rule (inline below 128 UTF-16
//!   units, otherwise only `description_hash` until `RequestBlob`).
//! * Self mute/deaf, channel moves, comments, text messages (channel, user,
//!   tree), `RequestBlob`, `PermissionQuery`, `UserStats`, pings.
//! * Voice relay through `UDPTunnel` in the protobuf (1.5+) and legacy formats
//!   (converted per receiver), to users in the same channel, plus server
//!   loopback. Whisper/shout targets and channel listening are not
//!   implemented (and their permissions are not granted).
//! * `PluginDataTransmission` exactly like Murmur: per-user leaky bucket, size
//!   checks, server-stamped sender, unknown receivers ignored.
//!
//! # Library use
//!
//! ```no_run
//! use mvid_devserver::{DevServer, DevServerConfig};
//! # async fn demo() -> mvid_devserver::Result<()> {
//! let server = DevServer::start(DevServerConfig::for_tests()).await?;
//! let (port, pin) = (server.port(), server.cert_sha1().to_owned());
//! // ... connect mvid_mumble::Client to 127.0.0.1:port with server_pin = pin ...
//! server.set_channel_description(0, "mvid:v1;h=...")?;
//! println!("{:?}", server.users());
//! server.shutdown().await;
//! # Ok(()) }
//! ```

#![warn(missing_docs)]

pub mod audio;
pub mod config;
mod conn;
pub mod error;
pub mod perm;
pub mod ratelimit;
mod server;
mod state;
pub mod varint;

/// Types generated from `proto/MumbleUDP.proto` (package `MumbleUDP`).
#[allow(missing_docs, clippy::all, clippy::pedantic)]
pub mod udp_proto {
    include!(concat!(env!("OUT_DIR"), "/mumble_udp.rs"));
}

pub use audio::VoiceFormat;
pub use config::{DevServerConfig, MURMUR_USERNAME_REGEX, SessionAllocation};
pub use conn::SERVER_RELEASE;
pub use error::{DevServerError, Result};
pub use server::{
    CERT_COMMON_NAME, DevServer, DevServerHandle, generate_identity, load_or_create_identity,
};
pub use state::{ChannelSnapshot, UserSnapshot};
