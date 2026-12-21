//! mvid Mumble plugin.
//!
//! A `cdylib` loaded by the Mumble client (plugin API 1.2.0). It does no media
//! work: it discovers which channel members run mvid (`Hello`), tracks what
//! they publish (`State`), relays WebRTC / bridge signalling between Mumble
//! plugin data and the companion app `mvid-app` over a local socket, and
//! starts that app.
//!
//! Layout:
//!
//! * [`ffi`] — bindgen output for `MumblePlugin.h` + layout assertions.
//! * [`exports`] — the `mumble_*` C ABI; thin, panic-safe forwarding.
//! * [`api`] — the [`MumbleApi`] trait (safe subset of the API);
//!   [`ffi_api::FfiApi`] implements it over the real table,
//!   [`mock::MockApi`] in memory.
//! * [`callbacks`] — callback handlers: gather data inline on Mumble's main
//!   thread and push owned [`callbacks::Input`]s to the worker.
//! * [`core`] — sans-IO logic (roster, presence, state, signal routing,
//!   transport pumping).
//! * [`worker`] / [`ipc`] — tokio shell: IPC server, timers, app launches.
//! * [`launcher`] — locating and starting `mvid-app`.
//! * [`discovery`] — the private per-user file an app started by hand reads
//!   to find the plugin's IPC endpoint and token.
//! * [`update`] + [`https`] — answers to Mumble's plugin updater
//!   (`mumble_hasUpdate`): one bounded GET of the latest GitHub release.
//! * [`swimble`] + [`ffi_swimble`] — the optional Swimble Extension ABI
//!   exports (`swimble_plugin_*`). Stock Mumble never calls them; inside
//!   Swimble, [`engine_loader`] loads the in-process video engine
//!   (`swimble/libmvid_engine.dylib`, C ABI in `mvid-engine-abi`) and
//!   [`exports`] points it at the worker's IPC endpoint instead of the
//!   companion app.

pub mod api;
pub mod callbacks;
pub mod config;
pub mod core;
pub mod discovery;
pub mod engine_loader;
pub mod exports;
pub mod ffi;
pub mod ffi_api;
pub mod ffi_swimble;
pub mod https;
pub mod ipc;
pub mod launcher;
pub mod logging;
pub mod mock;
pub mod swimble;
pub mod update;
pub mod util;
pub mod worker;

#[cfg(test)]
mod tests;

pub use api::{ApiError, MumbleApi};
pub use callbacks::{Callbacks, Input};
pub use core::{Core, CoreConfig};
pub use worker::{Worker, WorkerConfig};

/// This crate's version as a Mumble version struct.
pub fn plugin_version() -> ffi::mumble_version_t {
    let mut parts = env!("CARGO_PKG_VERSION")
        .split(['.', '-', '+'])
        .map(|p| p.parse::<i32>().unwrap_or(0));
    ffi::MumbleVersion {
        major: parts.next().unwrap_or(0),
        minor: parts.next().unwrap_or(0),
        patch: parts.next().unwrap_or(0),
    }
}
