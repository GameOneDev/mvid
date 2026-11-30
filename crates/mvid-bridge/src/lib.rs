//! mvid-bridge: the optional SFU component of mvid.
//!
//! The bridge is a Mumble bot plus a LiveKit API client:
//!
//! * It announces itself to every Mumble user with `mvid/bridge-hello`
//!   (after sync, to joiners and `Hello` probe senders in batches, and
//!   periodically).
//! * It answers `mvid/tok-req` with a LiveKit join token for the requester's
//!   *current* channel (looked up in its own state mirror, keyed by the
//!   server-stamped sender session), sealed to the requester's ephemeral
//!   X25519 key.
//! * It keeps LiveKit rooms in sync with Mumble channels: participants are
//!   removed when their user moves or leaves, every `participant_joined`
//!   webhook is checked against the Mumble mirror, and the rooms are listed
//!   and checked periodically (bridge restarts, lost webhooks).
//! * It never acknowledges plugin messages: nothing it receives is reliable,
//!   and ACKs would compete with token replies for its outbound budget.
//!
//! # Modules
//!
//! | module | what |
//! |---|---|
//! | [`config`] | TOML config + env overrides for secrets |
//! | [`token`] | LiveKit JWT minting |
//! | [`request`] | token request validation and rate limiting |
//! | [`announce`] | announcement targets, receiver chunking, joiner batching |
//! | [`rooms`] | [`rooms::RoomControl`] (mockable RoomService) and the room tracker |
//! | [`enforce`] | channel-follow decisions, removal execution, room sweep |
//! | [`shared`] | state shared by the Mumble loop and the HTTP server |
//! | [`core`] | sans-IO protocol logic |
//! | [`webhook`] | axum router: `POST /livekit/webhook`, `GET /healthz` |
//! | [`runner`] | connection loop, reconnect backoff, wiring |

#![warn(missing_docs)]

pub mod announce;
pub mod config;
pub mod core;
pub mod enforce;
pub mod request;
pub mod rooms;
pub mod runner;
pub mod shared;
pub mod token;
pub mod webhook;

pub use config::Config;
pub use runner::run;
