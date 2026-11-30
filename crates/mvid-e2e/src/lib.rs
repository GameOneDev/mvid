//! End-to-end test harness for mvid.
//!
//! Runs the real code paths minus the Mumble GUI:
//!
//! * [`mumble_api::ClientApi`] implements the plugin's
//!   [`mvid_plugin::MumbleApi`] over a real Mumble connection
//!   ([`mvid_mumble::Client`]) and [`mumble_api::pump`] turns that
//!   connection's events into the plugin callbacks Mumble would call;
//! * [`node::PluginNode`] loads the plugin as `mumble_init` does: the
//!   production [`mvid_plugin::Worker`] with its IPC socket, transport and
//!   timers, plus [`mvid_plugin::Callbacks`];
//! * [`fake_app::FakeApp`] is a scripted app on the real IPC socket.
//!
//! The tests in `tests/` combine these with `mvid-devserver` (a Murmur
//! stand-in with Murmur's plugin-message rate limit), the real `mvid-bridge`
//! (with a recording LiveKit RoomService) and the real `mvid-app` controller.

pub mod fake_app;
pub mod mumble_api;
pub mod node;

use std::time::Duration;

/// Install a test tracing subscriber (`RUST_LOG`, default warnings only).
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,libwebrtc=error,livekit=error".into()),
        )
        .with_test_writer()
        .try_init();
}

/// Poll `f` every 20 ms until it returns `Some`, or panic after `timeout`.
pub async fn wait_until<T>(timeout: Duration, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(t) = f() {
            return t;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out after {timeout:?} waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
