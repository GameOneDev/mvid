//! Runtime configuration (environment variables, plus the app's autostart
//! opt-in file).
//!
//! * Autostart — launch `mvid-app` after connecting to a server when the
//!   app's "Start mvid automatically when Mumble connects" setting is on
//!   (the marker file [`autostart_flag_path_with`], checked at every
//!   connect). `MVID_AUTOSTART=1` / `MVID_AUTOSTART=0` override it.
//! * `MVID_APP=<path>` — explicit app path (executable or macOS `.app`).
//!   Without it, the location the app recorded in its autostart marker
//!   (`app=…`, [`recorded_app_path`]) is used when it exists, then the
//!   standard install locations.
//! * `MVID_LOG=<level>` — log level for `mvid-plugin.log` (`error`…`trace`,
//!   default `info`).
//! * `MVID_LOG_FILE=<path>` — log file path (default: see
//!   [`crate::logging::log_path`]).
//! * `MVID_INSTALL_URL=<url>` — where the "app not installed" hint points
//!   (default: the `MVID_INSTALL_URL` set at build time, else no link).

use std::path::PathBuf;

/// File name of the app's autostart opt-in (present = on).
pub const AUTOSTART_FILE: &str = "autostart";

/// The app's autostart marker for `os` (`std::env::consts::OS` values),
/// using `var` for environment lookups: `<config dir>/mvid/autostart`.
///
/// Must match the app (`mvid_app::autostart`, which uses
/// `dirs::config_dir()`): macOS `$HOME/Library/Application Support`, Windows
/// `%APPDATA%` (roaming), else `$XDG_CONFIG_HOME` or `$HOME/.config`.
pub fn autostart_flag_path_with(var: &dyn Fn(&str) -> Option<String>, os: &str) -> Option<PathBuf> {
    let nonempty = |k: &str| var(k).filter(|v| !v.trim().is_empty()).map(PathBuf::from);
    let config_dir = match os {
        "macos" => nonempty("HOME").map(|h| h.join("Library").join("Application Support")),
        "windows" => nonempty("APPDATA"),
        _ => nonempty("XDG_CONFIG_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| nonempty("HOME").map(|h| h.join(".config"))),
    }?;
    Some(config_dir.join("mvid").join(AUTOSTART_FILE))
}

/// The app location the app records in its autostart marker
/// (`app=<absolute path>`, see `mvid_app::autostart`), if any. Only an
/// absolute path counts; the caller checks that it still exists.
pub fn marker_app_path(contents: &str) -> Option<PathBuf> {
    contents
        .lines()
        .rev()
        .filter_map(|l| l.trim().strip_prefix("app="))
        .map(|p| PathBuf::from(p.trim()))
        .find(|p| p.is_absolute())
}

/// The app location recorded in the marker at `flag`, if the marker
/// exists and the location does too.
pub fn recorded_app_path(flag: &std::path::Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(flag).ok()?;
    marker_app_path(&text).filter(|p| p.exists())
}

/// The autostart marker of this process's user.
pub fn autostart_flag_path() -> Option<PathBuf> {
    autostart_flag_path_with(&|k| std::env::var(k).ok(), std::env::consts::OS)
}

/// Plugin configuration.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// `MVID_AUTOSTART`: `Some(true)` / `Some(false)` force autostart on or
    /// off; `None` (unset, empty, unrecognized) leaves it to the app's
    /// opt-in file.
    pub autostart: Option<bool>,
    /// Explicit app location.
    pub app_path: Option<PathBuf>,
    /// User part of the IPC socket name (sanitized by `ipc_socket_name`).
    pub socket_user: String,
    /// Install link override.
    pub install_url: Option<String>,
}

impl Config {
    /// Read from the process environment.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Read using `get` (for tests).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let switch = |v: Option<String>| match v?.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        };
        Self {
            autostart: switch(get("MVID_AUTOSTART")),
            app_path: get("MVID_APP")
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
            socket_user: get("USER")
                .or_else(|| get("USERNAME"))
                .or_else(|| get("LOGNAME"))
                .unwrap_or_else(|| "user".into()),
            install_url: get("MVID_INSTALL_URL").filter(|s| !s.trim().is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_location_from_the_marker() {
        let abs = if cfg!(windows) {
            "C:\\Users\\bob\\dist\\mvid.app"
        } else {
            "/Users/bob/dist/mvid.app"
        };
        let text = format!("# mvid: start the mvid app\n# Where:\napp={abs}\n");
        assert_eq!(marker_app_path(&text), Some(PathBuf::from(abs)));
        assert_eq!(marker_app_path("# old marker without a location\n"), None);
        assert_eq!(marker_app_path("app=relative/mvid.app\n"), None);
        assert_eq!(marker_app_path(""), None);

        let dir = std::env::temp_dir().join(format!("mvid-marker-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let flag = dir.join("autostart");
        assert_eq!(recorded_app_path(&flag), None, "no marker");
        let app = dir.join("mvid.app");
        std::fs::write(&flag, format!("app={}\n", app.display())).unwrap();
        assert_eq!(recorded_app_path(&flag), None, "app gone");
        std::fs::create_dir(&app).unwrap();
        assert_eq!(recorded_app_path(&flag), Some(app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Same locations as the app's `dirs::config_dir()`.
    #[cfg(unix)]
    #[test]
    fn autostart_flag_locations() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/bob".to_string()),
            "XDG_CONFIG_HOME" => Some("/home/bob/.cfg".to_string()),
            "APPDATA" => Some("C:\\Users\\bob\\AppData\\Roaming".to_string()),
            _ => None,
        };
        assert_eq!(
            autostart_flag_path_with(&env, "linux"),
            Some(PathBuf::from("/home/bob/.cfg/mvid/autostart"))
        );
        assert_eq!(
            autostart_flag_path_with(&env, "macos"),
            Some(PathBuf::from(
                "/home/bob/Library/Application Support/mvid/autostart"
            ))
        );
        let home_only = |k: &str| (k == "HOME").then(|| "/home/bob".to_string());
        assert_eq!(
            autostart_flag_path_with(&home_only, "linux"),
            Some(PathBuf::from("/home/bob/.config/mvid/autostart"))
        );
        // A relative XDG_CONFIG_HOME is ignored (as by the dirs crate).
        let relative = |k: &str| match k {
            "HOME" => Some("/home/bob".to_string()),
            "XDG_CONFIG_HOME" => Some("cfg".to_string()),
            _ => None,
        };
        assert_eq!(
            autostart_flag_path_with(&relative, "linux"),
            Some(PathBuf::from("/home/bob/.config/mvid/autostart"))
        );
        assert_eq!(autostart_flag_path_with(&|_| None, "linux"), None);
    }

    #[test]
    fn autostart_flag_location_windows() {
        let env =
            |k: &str| (k == "APPDATA").then(|| "C:\\Users\\bob\\AppData\\Roaming".to_string());
        assert!(
            autostart_flag_path_with(&env, "windows").is_some_and(
                |p| p.ends_with("autostart") && p.to_string_lossy().contains("Roaming")
            )
        );
    }

    #[test]
    fn parses_env() {
        let c = Config::from_lookup(|k| match k {
            "MVID_AUTOSTART" => Some("1".into()),
            "MVID_APP" => Some("/x/mvid-app".into()),
            "USER" => Some("bob".into()),
            "MVID_INSTALL_URL" => Some("https://example.org/mvid".into()),
            _ => None,
        });
        assert_eq!(c.install_url.as_deref(), Some("https://example.org/mvid"));
        assert_eq!(c.autostart, Some(true));
        assert_eq!(c.app_path, Some(PathBuf::from("/x/mvid-app")));
        assert_eq!(c.socket_user, "bob");
        let d = Config::from_lookup(|_| None);
        assert_eq!(d.autostart, None);
        for (v, want) in [
            ("0", Some(false)),
            (" Off ", Some(false)),
            ("yes", Some(true)),
            ("", None),
            ("maybe", None),
        ] {
            let c = Config::from_lookup(|k| (k == "MVID_AUTOSTART").then(|| v.to_string()));
            assert_eq!(c.autostart, want, "{v:?}");
        }
        assert!(d.app_path.is_none());
        assert_eq!(d.socket_user, "user");
        assert!(d.install_url.is_none());
    }
}
