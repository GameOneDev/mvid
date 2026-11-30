//! "Start mvid automatically when Mumble connects".
//!
//! The opt-in is a marker file the app writes and the Mumble plugin reads
//! each time it connects to a server: present means on. It lives in the
//! per-user config directory (not the discovery directory, which is a
//! cache/runtime directory cleared at logout):
//!
//! * macOS: `$HOME/Library/Application Support/mvid/autostart`
//! * Linux: `$XDG_CONFIG_HOME/mvid/autostart`, else `$HOME/.config/mvid/autostart`
//! * Windows: `%APPDATA%\mvid\autostart`
//!
//! The plugin computes the same path from the environment
//! (`mvid_plugin::config::autostart_flag_path_with`; keep them in sync).
//! `MVID_AUTOSTART` in Mumble's environment overrides the file both ways.
//!
//! The file also records where this app is (`app=<absolute path>`: the
//! `.app` bundle on macOS, else the executable), so the plugin can start
//! a copy that is not installed in a standard place (e.g. run from a
//! download folder). The app refreshes it at each start while the opt-in
//! is on; `MVID_APP` in Mumble's environment still takes precedence.

use std::io;
use std::path::{Path, PathBuf};

/// File name of the marker.
pub const FILE_NAME: &str = "autostart";

/// The marker of this user (`None` without a config directory).
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("mvid").join(FILE_NAME))
}

/// Whether the opt-in is set.
pub fn is_enabled(path: &Path) -> bool {
    path.is_file()
}

/// Where this app is, for the plugin to start it: the enclosing macOS
/// `.app` bundle (`…/mvid.app/Contents/MacOS/mvid-app`), else the
/// executable itself.
pub fn app_location() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    Some(bundle_of(&exe).unwrap_or(exe))
}

/// The `.app` bundle `exe` is the main executable of, if any.
pub(crate) fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app")
        .then(|| bundle.to_path_buf())
}

/// The marker's text: comments, then `app=<path>` when known.
pub fn contents(app: Option<&Path>) -> String {
    let mut s = String::from(
        "# mvid: start the mvid app when Mumble connects to a server.\n\
         # Delete this file (or untick the box in mvid's settings) to stop.\n",
    );
    if let Some(a) = app.filter(|a| a.is_absolute()) {
        s.push_str("# Where the app is (written by the app at each start):\n");
        s.push_str(&format!("app={}\n", a.display()));
    }
    s
}

/// Set or clear the opt-in; `app` is recorded for the plugin.
pub fn set(path: &Path, on: bool, app: Option<&Path>) -> io::Result<()> {
    if on {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let new = contents(app);
        if std::fs::read_to_string(path).is_ok_and(|old| old == new) {
            return Ok(());
        }
        std::fs::write(path, new)
    } else {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mvid").join(FILE_NAME);
        assert!(!is_enabled(&path));
        set(&path, true, None).unwrap();
        assert!(is_enabled(&path));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("app="));
        let app = dir.path().join("Apps").join("mvid.app");
        set(&path, true, Some(&app)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(&format!("\napp={}\n", app.display())),
            "{text}"
        );
        set(&path, false, None).unwrap();
        assert!(!is_enabled(&path));
        set(&path, false, None).unwrap();
        // A relative location is never recorded.
        assert!(!contents(Some(Path::new("mvid.app"))).contains("app="));
        assert!(default_path().is_none_or(|p| p.ends_with("mvid/autostart")));
    }

    #[test]
    fn bundle_or_executable() {
        assert_eq!(
            bundle_of(Path::new("/x/dist/mvid.app/Contents/MacOS/mvid-app")),
            Some(PathBuf::from("/x/dist/mvid.app"))
        );
        assert_eq!(bundle_of(Path::new("/usr/local/bin/mvid-app")), None);
        assert_eq!(bundle_of(Path::new("/x/Contents/MacOS/mvid-app")), None);
        assert!(app_location().is_some_and(|p| p.is_absolute()));
    }
}
