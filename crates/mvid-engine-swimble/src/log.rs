//! The engine's logs (mvid-app's `tracing` events and libwebrtc's `log`
//! records) go to Swimble's plugin log (`host->log`), filtered like the
//! companion app's (`config::log_filter`, live changes from the settings via
//! `mvid_app::logging`; `RUST_LOG` wins when set).
//!
//! The subscriber is installed once per process (the engine image is never
//! unloaded) and writes to whichever host table the running engine has;
//! between stop and the next start lines are dropped.

use std::io::Write;
use std::sync::Once;

use parking_lot::RwLock;
use tracing::Level;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, reload};

use crate::ffi::{SWIMBLE_LOG_DEBUG, SWIMBLE_LOG_ERROR, SWIMBLE_LOG_INFO, SWIMBLE_LOG_WARN};
use crate::host::HostApi;

static LOG_HOST: RwLock<Option<HostApi>> = RwLock::new(None);

/// Send log lines to `host`, installing the subscriber on first use.
pub fn attach(host: HostApi, level: &str) {
    *LOG_HOST.write() = Some(host);
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let filter = if mvid_app::logging::env_overrides() {
            EnvFilter::from_default_env()
        } else {
            EnvFilter::new(mvid_app::config::log_filter(level))
        };
        let (filter, handle) = reload::Layer::new(filter);
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(HostLog);
        if tracing_subscriber::registry()
            .with(filter)
            .with(layer)
            .try_init()
            .is_ok()
        {
            mvid_app::logging::set_reloader(move |f| {
                handle.reload(EnvFilter::new(f)).map_err(|e| e.to_string())
            });
        }
    });
}

/// Stop writing to the host (engine stopped).
pub fn detach() {
    *LOG_HOST.write() = None;
}

/// Write `msg` to the host log directly (also without a subscriber).
pub fn host_line(level: i32, msg: &str) {
    if let Some(h) = *LOG_HOST.read() {
        h.log(level, msg);
    }
}

struct HostLog;

/// One formatted event; sent to the host when dropped.
pub struct Line {
    level: i32,
    buf: Vec<u8>,
}

impl Write for Line {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.buf);
        let text = text.trim_end();
        if !text.is_empty() {
            host_line(self.level, &format!("mvid: {text}"));
        }
    }
}

impl<'a> MakeWriter<'a> for HostLog {
    type Writer = Line;

    fn make_writer(&'a self) -> Line {
        Line {
            level: SWIMBLE_LOG_INFO,
            buf: Vec::new(),
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Line {
        let level = match *meta.level() {
            Level::ERROR => SWIMBLE_LOG_ERROR,
            Level::WARN => SWIMBLE_LOG_WARN,
            Level::INFO => SWIMBLE_LOG_INFO,
            _ => SWIMBLE_LOG_DEBUG,
        };
        Line {
            level,
            buf: Vec::new(),
        }
    }
}
