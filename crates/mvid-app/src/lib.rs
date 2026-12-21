//! mvid companion app: camera video and screen sharing for Mumble.
//!
//! The Mumble plugin (`mvid-plugin`) does signalling over Mumble plugin data
//! and talks to this app over a local socket ([`ipc`]). This app does all media:
//!
//! * [`p2p`] + [`rtc`]: direct WebRTC between apps, negotiated through Mumble.
//! * [`sfu`]: LiveKit rooms via a trusted `mvid-bridge` ([`trust`]).
//! * [`media`]: capture sources (screen, camera, test pattern) and rendering sinks.
//! * [`core`]: the controller tying everything together; [`ui`]: the egui window
//!   ([`gpu_video`]: YUV -> RGB of video tiles on the GPU).
//! * [`settings`]: video quality presets and limits; [`stats`]: the video
//!   statistics overlay; [`autostart`]: "start with Mumble"; [`keep_awake`]:
//!   no display sleep or idle lock while watching; [`update`]: checking
//!   GitHub for new versions and installing them.
//! * [`store`]: where settings and secrets are kept ([`store::ConfigStore`],
//!   [`store::TokenStore`]; files by default).
//!
//! Features: `gui` (default) is the companion app's window and everything
//! that only the stand-alone app needs (single instance, mvid:// Apple
//! Events, "start with Mumble"); `updater` (default) is self-update. Built
//! without them, the crate is a library for a host that embeds the
//! controller: [`core::spawn_with`] with a [`media::FrameSink`] of its own,
//! a [`core::ViewObserver`] and the [`core::UiCommand`] sender.

pub mod args;
// The updater uses its `.app` bundle lookup.
#[cfg(any(feature = "gui", feature = "updater"))]
pub mod autostart;
pub mod config;
pub mod core;
pub mod discovery;
#[cfg(feature = "gui")]
pub mod gpu_video;
pub mod ipc;
pub mod keep_awake;
pub mod logging;
#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod macos_url;
pub mod media;
pub mod p2p;
pub mod relay;
pub mod rtc;
pub mod sdp;
pub mod settings;
pub mod sfu;
#[cfg(feature = "gui")]
pub mod single_instance;
pub mod stats;
pub mod store;
pub mod trust;
#[cfg(feature = "gui")]
pub mod ui;
#[cfg(feature = "updater")]
pub mod update;
/// Without the `updater` feature: the same names, nothing that checks or
/// installs ([`update::Updater`] is always off).
#[cfg(not(feature = "updater"))]
#[path = "update/off.rs"]
pub mod update;

/// App version reported to the plugin.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
