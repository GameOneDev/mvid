//! File logging via `tracing` (never stdout: Mumble's console is not ours).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use tracing_subscriber::filter::LevelFilter;

/// Logs larger than this are truncated when the plugin starts.
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

static INIT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Path of the log file: `MVID_LOG_FILE`, else a per-user location.
///
/// * Linux: `$XDG_STATE_HOME/mvid/mvid-plugin.log` (default
///   `~/.local/state/mvid/`), never the shared `/tmp`.
/// * macOS / Windows: `<temp dir>/mvid-plugin.log` (`$TMPDIR` and `%TEMP%`
///   are per-user there).
pub fn log_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MVID_LOG_FILE") {
        return PathBuf::from(p);
    }
    log_path_with(&|k| std::env::var(k).ok(), std::env::consts::OS)
        .unwrap_or_else(|| std::env::temp_dir().join("mvid-plugin.log"))
}

fn log_path_with(var: &dyn Fn(&str) -> Option<String>, os: &str) -> Option<PathBuf> {
    match os {
        "macos" | "windows" => None,
        _ => {
            let nonempty = |k: &str| var(k).filter(|v| !v.trim().is_empty()).map(PathBuf::from);
            let state = nonempty("XDG_STATE_HOME")
                .or_else(|| nonempty("HOME").map(|h| h.join(".local/state")))?;
            Some(state.join("mvid").join("mvid-plugin.log"))
        }
    }
}

/// Open the log file for appending (or truncate it when too large), readable
/// by the user only on Unix, never following a symlink planted at its path.
fn open_log(path: &Path, truncate: bool) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir);
        }
        #[cfg(not(unix))]
        let _ = std::fs::create_dir_all(dir);
    }
    let mut o = OpenOptions::new();
    o.create(true)
        .append(!truncate)
        .write(true)
        .truncate(truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let f = o.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // An existing file keeps its mode on open; tighten it.
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(f)
}

/// Install the global file subscriber once per process. Later calls (plugin
/// re-enabled) are no-ops. Returns the log path if logging is active.
pub fn init() -> Option<PathBuf> {
    INIT.get_or_init(|| {
        let path = log_path();
        let truncate = std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES);
        let file = open_log(&path, truncate).ok()?;
        let level = std::env::var("MVID_LOG")
            .ok()
            .and_then(|l| l.parse::<LevelFilter>().ok())
            .unwrap_or(LevelFilter::INFO);
        tracing_subscriber::fmt()
            .with_writer(Mutex::new(file))
            .with_ansi(false)
            .with_thread_names(true)
            .with_max_level(level)
            .try_init()
            .ok()?;
        Some(path)
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_log_is_per_user() {
        let env = |k: &str| (k == "HOME").then(|| "/home/bob".to_string());
        assert_eq!(
            log_path_with(&env, "linux"),
            Some(PathBuf::from("/home/bob/.local/state/mvid/mvid-plugin.log"))
        );
        let xdg = |k: &str| (k == "XDG_STATE_HOME").then(|| "/x/state".to_string());
        assert_eq!(
            log_path_with(&xdg, "linux"),
            Some(PathBuf::from("/x/state/mvid/mvid-plugin.log"))
        );
        assert_eq!(log_path_with(&env, "macos"), None);
    }

    #[cfg(unix)]
    #[test]
    fn log_file_is_private_and_symlinks_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mvid-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sub").join("p.log");
        drop(open_log(&path, false).unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let link = dir.join("link.log");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(open_log(&link, false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
