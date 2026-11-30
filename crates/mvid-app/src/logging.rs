//! Live log level changes from the settings.
//!
//! `main` installs the subscriber with a reloadable filter and registers a
//! reloader here; [`apply_level`] then switches the filter. With `RUST_LOG`
//! set, the environment wins and the setting is not applied.

use std::sync::OnceLock;

type Reloader = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

static RELOADER: OnceLock<Reloader> = OnceLock::new();

/// Register the filter reloader (once, from `main`).
pub fn set_reloader(f: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static) {
    let _ = RELOADER.set(Box::new(f));
}

/// Whether `RUST_LOG` decides the log level (the setting is then ignored).
pub fn env_overrides() -> bool {
    std::env::var_os("RUST_LOG").is_some_and(|v| !v.is_empty())
}

/// Apply the log level setting `level` (see [`crate::config::log_filter`]).
pub fn apply_level(level: &str) -> Result<(), String> {
    if env_overrides() {
        return Err("RUST_LOG is set; it decides the log level".into());
    }
    match RELOADER.get() {
        Some(f) => f(&crate::config::log_filter(level)),
        None => Ok(()),
    }
}
