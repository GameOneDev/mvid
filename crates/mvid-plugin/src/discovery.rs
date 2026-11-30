//! Discovery file: how an `mvid-app` the user started by hand finds the
//! running plugin's IPC endpoint and token.
//!
//! Mumble HTML-escapes every line a plugin writes to the chat log, so the
//! plugin cannot post a clickable `mvid://` link carrying the token. Instead,
//! while the IPC socket is bound, the plugin keeps one file per Mumble
//! instance in a private per-user directory:
//!
//! * Linux: `$XDG_RUNTIME_DIR/mvid/`, else `$HOME/.cache/mvid/run/`
//! * macOS: `$HOME/Library/Caches/mvid/run/`
//! * Windows: `%LOCALAPPDATA%\mvid\run\`
//!
//! The file is named `<ipc socket name>.url` and holds one line,
//! `mvid://open?ipc=<name>&token=<token>` (parse it with
//! `mvid_proto::launch::LaunchTarget::parse_url`). On Unix the directory is
//! `0700` and the file `0600`, both owned by the user; anything else is
//! refused. The file is removed when the plugin stops; a file left behind by a
//! crash just fails to connect.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use mvid_proto::launch::LaunchTarget;

/// Extension of discovery files.
pub const EXTENSION: &str = "url";

/// The discovery directory for `os` (`std::env::consts::OS` values), using
/// `var` for environment lookups. `None` if no suitable location exists.
pub fn dir_with(var: &dyn Fn(&str) -> Option<String>, os: &str) -> Option<PathBuf> {
    let nonempty = |k: &str| var(k).filter(|v| !v.trim().is_empty()).map(PathBuf::from);
    match os {
        "macos" => nonempty("HOME").map(|h| h.join("Library/Caches/mvid/run")),
        "windows" => nonempty("LOCALAPPDATA").map(|d| d.join("mvid").join("run")),
        _ => nonempty("XDG_RUNTIME_DIR")
            .map(|d| d.join("mvid"))
            .or_else(|| nonempty("HOME").map(|h| h.join(".cache/mvid/run"))),
    }
}

/// The discovery directory of this process's user.
pub fn default_dir() -> Option<PathBuf> {
    dir_with(&|k| std::env::var(k).ok(), std::env::consts::OS)
}

/// Path of the discovery file for socket `ipc` in `dir`.
pub fn file_path(dir: &Path, ipc: &str) -> PathBuf {
    dir.join(format!("{ipc}.{EXTENSION}"))
}

/// Write (atomically replace) the discovery file for `target` in `dir`.
/// Returns its path.
pub fn write(dir: &Path, target: &LaunchTarget) -> io::Result<PathBuf> {
    prepare_dir(dir)?;
    let path = file_path(dir, &target.ipc);
    let tmp = dir.join(format!("{}.{EXTENSION}.tmp", target.ipc));
    let _ = fs::remove_file(&tmp);
    let url = LaunchTarget {
        watch: None,
        ..target.clone()
    }
    .to_url();
    {
        let mut f = private_create(&tmp)?;
        f.write_all(url.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(path)
}

/// Remove a discovery file written by [`write`] (best effort).
pub fn remove(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => tracing::debug!(path = %path.display(), "discovery file removed"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "could not remove discovery file")
        }
    }
}

#[cfg(unix)]
fn prepare_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "discovery directory is not a directory owned by this user",
        ));
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn prepare_dir(dir: &Path) -> io::Result<()> {
    // %LOCALAPPDATA% is private to the user by its default ACL.
    fs::create_dir_all(dir)
}

#[cfg(unix)]
fn private_create(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn private_create(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations() {
        let env = |k: &str| match k {
            "HOME" => Some("/home/bob".to_string()),
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".to_string()),
            "LOCALAPPDATA" => Some("C:\\Users\\bob\\AppData\\Local".to_string()),
            _ => None,
        };
        assert_eq!(
            dir_with(&env, "linux"),
            Some(PathBuf::from("/run/user/1000/mvid"))
        );
        assert_eq!(
            dir_with(&env, "macos"),
            Some(PathBuf::from("/home/bob/Library/Caches/mvid/run"))
        );
        assert!(dir_with(&env, "windows").is_some());
        let home_only = |k: &str| (k == "HOME").then(|| "/home/bob".to_string());
        assert_eq!(
            dir_with(&home_only, "linux"),
            Some(PathBuf::from("/home/bob/.cache/mvid/run"))
        );
        assert_eq!(dir_with(&|_| None, "linux"), None);
    }

    #[test]
    fn write_and_remove() {
        let dir = std::env::temp_dir().join(format!("mvid-disc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = LaunchTarget {
            ipc: "mvid-plugin-bob.sock".into(),
            token: "0123abcd".into(),
            watch: Some((3, mvid_proto::StreamKind::Screen)),
        };
        let path = write(&dir, &target).unwrap();
        assert_eq!(path, file_path(&dir, "mvid-plugin-bob.sock"));
        let text = fs::read_to_string(&path).unwrap();
        let parsed = LaunchTarget::parse_url(text.trim()).unwrap();
        assert_eq!(parsed.ipc, target.ipc);
        assert_eq!(parsed.token, target.token);
        assert_eq!(parsed.watch, None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let dmode = fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(dmode & 0o777, 0o700);
        }
        // Rewriting replaces the file.
        let t2 = LaunchTarget {
            token: "ffff".into(),
            ..target
        };
        write(&dir, &t2).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("token=ffff"));
        remove(&path);
        assert!(!path.exists());
        remove(&path);
        let _ = fs::remove_dir_all(&dir);
    }
}
