//! Async (tokio) implementation of the Mumble TCP control protocol.
//!
//! Used by `mvid-bridge` (a bot client) and `mvid-devserver` (a minimal test
//! server). Voice (UDP / `UDPTunnel`) is intentionally not implemented.
//!
//! # Modules
//!
//! | module | what |
//! |---|---|
//! | [`proto`] | prost types generated from the vendored `Mumble.proto` (package `MumbleProto`, proto2: optional fields are `Option<T>`) |
//! | [`msg`] | [`MessageType`] ids and the typed [`Message`] enum; `(type, payload)` encode/decode; version helpers |
//! | [`codec`] | `tokio_util` codecs: [`FrameCodec`] (raw frames) and [`MumbleCodec`] (typed); u16 BE type, u32 BE length, 8 MiB cap |
//! | [`cert`] | persistent self-signed [`Identity`] (PEM on disk), [`cert_hash`] = Mumble user hash |
//! | [`tls`] | rustls (ring) client/server configs, pinning, peer hash |
//! | [`state`] | the [`State`] mirror (users, channels) with partial-update semantics |
//! | [`client`] | [`Client::connect`] → ([`ClientHandle`], event receiver) |
//! | [`description`] | Murmur's inline-vs-hash rule for descriptions/comments |
//! | [`server`] | server-side TLS accept helper |
//!
//! # Client example
//!
//! ```no_run
//! use mvid_mumble::{Client, ClientConfig, ClientEvent, Identity};
//! # async fn demo() -> mvid_mumble::Result<()> {
//! let identity = Identity::load_or_generate_in_dir("/var/lib/mvid-bridge".as_ref(), "mvid-bridge")?;
//! let mut cfg = ClientConfig::new("mumble.example.org", 64738, "mvid-bridge", identity);
//! cfg.server_pin = Some("0123456789abcdef0123456789abcdef01234567".into());
//! let (handle, mut events) = Client::connect(cfg).await?;
//! while let Some(ev) = events.recv().await {
//!     match ev {
//!         ClientEvent::Synced { session, .. } => {
//!             handle.set_self_mute_deaf(true, true).await?;
//!             let others: Vec<u32> = handle.with_state(|s| {
//!                 s.users.keys().copied().filter(|&u| u != session).collect()
//!             });
//!             if !others.is_empty() {
//!                 handle.send_plugin_data(others, "mvid/bridge-hello", b"...".to_vec()).await?;
//!             }
//!         }
//!         ClientEvent::PluginData { sender, data_id, data, .. } => { /* ... */ }
//!         ClientEvent::Disconnected { reason } => { eprintln!("{reason}"); break; }
//!         _ => {}
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! # Server building blocks
//!
//! ```no_run
//! use std::time::Duration;
//! use futures_util::{SinkExt, StreamExt};
//! use mvid_mumble::{Identity, Message, proto, server, tls};
//! # async fn demo() -> mvid_mumble::Result<()> {
//! let id = Identity::generate("mvid-devserver", &["localhost".into()])?;
//! let acceptor = tokio_rustls::TlsAcceptor::from(tls::server_config(&id)?);
//! let listener = tokio::net::TcpListener::bind("127.0.0.1:64738").await?;
//! let (sock, _) = listener.accept().await?;
//! let mut client = server::accept(&acceptor, sock, Duration::from_secs(10)).await?;
//! while let Some(msg) = client.framed.next().await {
//!     match msg? {
//!         Message::Authenticate(a) => { /* reply with ChannelState/UserState/ServerSync */ }
//!         Message::Ping(p) => client.framed.send(Message::Ping(p)).await?,
//!         _ => {}
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! # Concurrency and errors
//!
//! * The client runs one spawned task (plus a writer task) per connection.
//!   Nothing in the library panics on bad network input; malformed messages
//!   are logged and skipped by the client.
//! * Logging uses `tracing`.
//! * TLS uses rustls 0.23 with the `ring` provider, always passed explicitly;
//!   [`tls::install_default_crypto_provider`] also installs it process-wide.

#![warn(missing_docs)]

pub mod cert;
pub mod client;
pub mod codec;
pub mod description;
pub mod error;
pub mod msg;
pub mod server;
pub mod state;
pub mod tls;

/// Types generated from `vendor/mumble/Mumble.proto` (package `MumbleProto`).
#[allow(missing_docs, clippy::all, clippy::pedantic)]
pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/mumble_proto.rs"));
}

pub use cert::{Identity, cert_hash};
pub use client::{
    Client, ClientConfig, ClientEvent, ClientHandle, DEFAULT_PORT, DisconnectReason, SharedState,
    TextTarget, Timeouts,
};
pub use codec::{CodecError, FrameCodec, MAX_PAYLOAD_LEN, MumbleCodec, RawFrame};
pub use error::{Error, Result};
pub use msg::{Message, MessageType};
pub use state::{Channel, ChannelChange, State, User, UserChange};
pub use tls::ServerVerification;

/// Re-exports so dependants need not pin matching versions themselves.
pub use rustls;
pub use tokio_rustls;
