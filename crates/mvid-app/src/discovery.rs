//! Finding the running plugin when the app was started without a launch
//! target (no `--ipc`/`--token`, no `mvid://` URL), e.g. by hand.
//!
//! Mumble HTML-escapes plugin chat-log lines, so the plugin cannot post a
//! clickable `mvid://` link. Instead, while its IPC socket is bound, it keeps
//! one discovery file per Mumble instance in a private per-user directory
//! (written by `mvid-plugin`'s `discovery` module; this is the reading side,
//! duplicated here so the app does not depend on the plugin crate):
//!
//! * Linux: `$XDG_RUNTIME_DIR/mvid/`, else `$HOME/.cache/mvid/run/`
//! * macOS: `$HOME/Library/Caches/mvid/run/`
//! * Windows: `%LOCALAPPDATA%\mvid\run\`
//!
//! Each file is named `<ipc socket name>.url` and holds one line,
//! `mvid://open?ipc=<name>&token=<token>`. On Unix the directory and the
//! files must be owned by the current user and must not be accessible to
//! group or others; anything else is refused. A file left behind by a crashed
//! plugin simply fails to connect; the controller then tries the next one.
//!
//! [`ENV_OVERRIDE`] (`MVID_DISCOVERY_DIR`) replaces the directory; it exists
//! for tests and debugging.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use mvid_proto::launch::LaunchTarget;

/// Extension of discovery files.
pub const EXTENSION: &str = "url";

/// Environment variable that overrides the discovery directory (tests and
/// debugging only).
pub const ENV_OVERRIDE: &str = "MVID_DISCOVERY_DIR";

/// Discovery files are one short line; anything bigger is refused.
const MAX_FILE_LEN: u64 = 4096;

/// The discovery directory for `os` (`std::env::consts::OS` values), using
/// `var` for environment lookups. `None` if no suitable location exists.
///
/// Must match `mvid_plugin::discovery::dir_with` exactly.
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

/// The discovery directory of this process's user ([`ENV_OVERRIDE`] first).
pub fn default_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os(ENV_OVERRIDE).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(d));
    }
    dir_with(&|k| std::env::var(k).ok(), std::env::consts::OS)
}

/// A usable discovery file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    /// The launch target it names (`watch` is always `None`).
    pub target: LaunchTarget,
    pub modified: SystemTime,
}

/// Result of [`scan`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Usable files, newest first.
    pub candidates: Vec<Candidate>,
    /// Files that were refused, with the reason.
    pub rejected: Vec<(PathBuf, String)>,
}

/// List the usable discovery files in `dir`, newest first. A missing
/// directory is an empty result; a directory that is not private to this
/// user is an error (and none of its files are read).
pub fn scan(dir: &Path) -> Result<Scan, String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Scan::default()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    check_private(&meta, true).map_err(|e| format!("{}: {e}", dir.display()))?;
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut out = Scan::default();
    for entry in entries.flatten() {
        let path = entry.path();
        let hidden = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_none_or(|n| n.starts_with('.'));
        if hidden || path.extension().and_then(|e| e.to_str()) != Some(EXTENSION) {
            continue;
        }
        match read_candidate(&path) {
            Ok(c) => out.candidates.push(c),
            Err(e) => out.rejected.push((path, e.to_string())),
        }
    }
    out.candidates.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    out.rejected.sort();
    Ok(out)
}

fn read_candidate(path: &Path) -> io::Result<Candidate> {
    // Refuse symlinks and special files before opening; then check the
    // opened handle itself (no race between check and read).
    check_private(&fs::symlink_metadata(path)?, false)?;
    let file = open_nofollow(path)?;
    let meta = file.metadata()?;
    check_private(&meta, false)?;
    if meta.len() > MAX_FILE_LEN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    let mut text = String::new();
    file.take(MAX_FILE_LEN + 1).read_to_string(&mut text)?;
    let line = text.lines().next().unwrap_or("").trim();
    let mut target = LaunchTarget::parse_url(line)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not an mvid:// URL"))?;
    target.watch = None;
    Ok(Candidate {
        path: path.to_path_buf(),
        target,
        modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
    })
}

#[cfg(unix)]
fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    fs::File::open(path)
}

/// The directory (`dir`) or file must be a real directory / regular file,
/// owned by this user and without group/other permission bits (Unix).
fn check_private(meta: &fs::Metadata, dir: bool) -> io::Result<()> {
    let refuse = |m: &str| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            m.to_string(),
        ))
    };
    if dir && !meta.is_dir() {
        return refuse("not a directory");
    }
    if !dir && !meta.is_file() {
        return refuse("not a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        if meta.uid() != me {
            return refuse("owned by another user");
        }
        if meta.mode() & 0o077 != 0 {
            return refuse("accessible by group or others");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Same locations as `mvid_plugin::discovery::dir_with` (see its
    /// `locations` test): the two must never drift apart.
    #[test]
    fn locations_match_plugin() {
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
            dir_with(&env, "freebsd"),
            Some(PathBuf::from("/run/user/1000/mvid"))
        );
        assert_eq!(
            dir_with(&env, "macos"),
            Some(PathBuf::from("/home/bob/Library/Caches/mvid/run"))
        );
        assert_eq!(
            dir_with(&env, "windows"),
            Some(
                PathBuf::from("C:\\Users\\bob\\AppData\\Local")
                    .join("mvid")
                    .join("run")
            )
        );
        let home_only = |k: &str| (k == "HOME").then(|| "/home/bob".to_string());
        assert_eq!(
            dir_with(&home_only, "linux"),
            Some(PathBuf::from("/home/bob/.cache/mvid/run"))
        );
        assert_eq!(dir_with(&home_only, "windows"), None);
        let blank = |k: &str| (k == "XDG_RUNTIME_DIR").then(|| "  ".to_string());
        assert_eq!(dir_with(&blank, "linux"), None);
        assert_eq!(dir_with(&|_| None, "linux"), None);
        assert_eq!(dir_with(&|_| None, "macos"), None);
    }

    fn private_dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        d
    }

    /// Write a discovery file the way the plugin does (0600) with the given
    /// age.
    fn write(dir: &Path, ipc: &str, token: &str, age: Duration) -> PathBuf {
        let path = dir.join(format!("{ipc}.{EXTENSION}"));
        let url = LaunchTarget {
            ipc: ipc.into(),
            token: token.into(),
            watch: None,
        }
        .to_url();
        fs::write(&path, format!("{url}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let f = fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
        path
    }

    #[test]
    fn missing_dir_is_empty() {
        let d = private_dir();
        assert_eq!(scan(&d.path().join("nope")), Ok(Scan::default()));
    }

    #[test]
    fn valid_file_is_found() {
        let d = private_dir();
        let path = write(d.path(), "mvid-plugin-bob.sock", "0123abcd", Duration::ZERO);
        // Other files are ignored: the plugin's temp file, hidden files.
        fs::write(d.path().join("mvid-plugin-bob.sock.url.tmp"), "x").unwrap();
        fs::write(d.path().join("._mvid-plugin-bob.sock.url"), "x").unwrap();
        let s = scan(d.path()).unwrap();
        assert!(s.rejected.is_empty(), "{:?}", s.rejected);
        assert_eq!(s.candidates.len(), 1);
        let c = &s.candidates[0];
        assert_eq!(c.path, path);
        assert_eq!(c.target.ipc, "mvid-plugin-bob.sock");
        assert_eq!(c.target.token, "0123abcd");
        assert_eq!(c.target.watch, None);
    }

    #[test]
    fn garbage_is_rejected() {
        let d = private_dir();
        let p = d.path().join("x.url");
        fs::write(&p, "https://example.com/\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let s = scan(d.path()).unwrap();
        assert!(s.candidates.is_empty());
        assert_eq!(s.rejected.len(), 1);
    }

    #[test]
    fn newest_first() {
        let d = private_dir();
        write(
            d.path(),
            "mvid-plugin-bob.sock",
            "old",
            Duration::from_secs(600),
        );
        write(
            d.path(),
            "mvid-plugin-bob-2.sock",
            "new",
            Duration::from_secs(1),
        );
        write(
            d.path(),
            "mvid-plugin-bob-1.sock",
            "mid",
            Duration::from_secs(60),
        );
        let s = scan(d.path()).unwrap();
        let tokens: Vec<&str> = s
            .candidates
            .iter()
            .map(|c| c.target.token.as_str())
            .collect();
        assert_eq!(tokens, ["new", "mid", "old"]);
    }

    #[cfg(unix)]
    #[test]
    fn wrong_permissions_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let d = private_dir();
        let good = write(d.path(), "mvid-plugin-bob.sock", "good", Duration::ZERO);
        let open = write(d.path(), "mvid-plugin-bob-1.sock", "open", Duration::ZERO);
        fs::set_permissions(&open, fs::Permissions::from_mode(0o644)).unwrap();
        let s = scan(d.path()).unwrap();
        assert_eq!(s.candidates.len(), 1);
        assert_eq!(s.candidates[0].path, good);
        assert_eq!(s.rejected.len(), 1);
        assert_eq!(s.rejected[0].0, open);
        assert!(s.rejected[0].1.contains("group or others"));

        // A symlink to a valid file is refused too.
        let link = d.path().join("mvid-plugin-bob-3.sock.url");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        let s = scan(d.path()).unwrap();
        assert!(s.rejected.iter().any(|(p, _)| p == &link));
        assert_eq!(s.candidates.len(), 1);

        // A directory readable by others is refused as a whole.
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let e = scan(d.path()).unwrap_err();
        assert!(e.contains("group or others"), "{e}");
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_dir_is_refused() {
        let d = private_dir();
        let real = d.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(scan(&link).unwrap_err().contains("not a directory"));
    }
}
