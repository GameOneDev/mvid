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

pub mod args;
pub mod autostart;
pub mod config;
pub mod core;
pub mod discovery;
pub mod gpu_video;
pub mod ipc;
pub mod keep_awake;
pub mod logging;
#[cfg(target_os = "macos")]
pub mod macos_url;
pub mod media;
pub mod p2p;
pub mod relay;
pub mod rtc;
pub mod sdp;
pub mod settings;
pub mod sfu;
pub mod single_instance;
pub mod stats;
pub mod trust;
pub mod ui;
pub mod update;

/// App version reported to the plugin.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
