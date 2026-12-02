//! What kind of installation this is, the install step, and what runs after
//! the app exited (docs/design/auto-update.md §4.9, §5).
//!
//! [`detect`] is the only place that looks at the running executable; it is
//! called from `main.rs` only. Everything that writes takes explicit paths
//! from an [`InstallKind`], so tests (which build one from temp dirs) can
//! never touch a real installed app.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mvid_proto::release::{AppPlatform, Version};

/// Where this copy of mvid is and how it can be updated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// A writable `….app` bundle (macOS).
    MacBundle { bundle: PathBuf },
    /// Installed with the Inno Setup installer (Windows x64).
    WindowsInstaller {
        exe: PathBuf,
        dir: PathBuf,
        all_users: bool,
    },
    /// A binary from the Linux tarball in a writable directory (x86_64).
    LinuxBinary { exe: PathBuf },
    /// Updates are offered as a link to the release page only.
    LinkOnly { why: String },
}

impl InstallKind {
    /// The release asset this installation updates from.
    pub fn platform(&self) -> Option<AppPlatform> {
        match self {
            InstallKind::MacBundle { .. } => Some(AppPlatform::MacosUniversal),
            InstallKind::WindowsInstaller { .. } => Some(AppPlatform::WindowsX64Setup),
            InstallKind::LinuxBinary { .. } => Some(AppPlatform::LinuxX86_64),
            InstallKind::LinkOnly { .. } => None,
        }
    }
}

/// What runs once the app has exited, to finish an update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostExit {
    /// Start the (replaced) app again: `open -n <bundle>` on macOS, the
    /// binary itself on Linux. Waits for this process to be gone first.
    Relaunch { path: PathBuf, macos_open: bool },
    /// Run the downloaded installer with these arguments (Windows).
    RunInstaller { exe: PathBuf, args: Vec<String> },
}

impl PostExit {
    /// The part that still has to run when the user quits normally instead
    /// of restarting: nothing on macOS/Linux (the app was replaced in
    /// place, the next start runs the new version), the installer without
    /// relaunching mvid on Windows.
    pub fn without_relaunch(self) -> Option<PostExit> {
        match self {
            PostExit::Relaunch { .. } => None,
            PostExit::RunInstaller { exe, args } => Some(PostExit::RunInstaller {
                exe,
                args: args
                    .into_iter()
                    .filter(|a| a != super::windows::RELAUNCH_ARG)
                    .collect(),
            }),
        }
    }
}

const NOT_WRITABLE: &str = "mvid cannot replace itself in this folder (no permission). Download \
     the new version from the release page.";

/// macOS: `exe` (canonical) inside a bundle whose folder is `writable`
/// (bundle and its parent), on a volume that is not `read_only_volume`.
pub fn classify_macos(exe: &Path, writable: bool, read_only_volume: bool) -> InstallKind {
    let link = |why: &str| InstallKind::LinkOnly { why: why.into() };
    if exe.to_string_lossy().contains("/AppTranslocation/") {
        return link("Move mvid to the Applications folder, open it from there, then update.");
    }
    let Some(bundle) = crate::autostart::bundle_of(exe) else {
        return link("This copy of mvid is not an installed app (.app).");
    };
    if read_only_volume {
        return link(
            "mvid runs from a read-only disk (a disk image?). Move it to the Applications \
             folder first.",
        );
    }
    if !writable {
        return link(NOT_WRITABLE);
    }
    InstallKind::MacBundle { bundle }
}

/// Windows: drop the `\\?\` "verbatim" prefix that `canonicalize` adds
/// (`\\?\C:\x` -> `C:\x`, `\\?\UNC\srv\share` -> `\\srv\share`), so
/// paths compare with `%ProgramFiles%` and Inno's `/DIR=` gets a normal path
/// (it rejects `?`). Other strings are returned unchanged.
pub fn strip_verbatim(s: &str) -> String {
    let Some(rest) = s.strip_prefix(r"\\?\") else {
        return s.to_string();
    };
    if rest
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\"))
    {
        return format!(r"\\{}", &rest[4..]);
    }
    let b = rest.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return rest.to_string();
    }
    // A device or volume-GUID path has no non-verbatim form: keep it.
    s.to_string()
}

/// Windows: `exe` with an Inno uninstaller next to it (`has_uninstaller`);
/// all-users when under one of `program_files`. Verbatim (`\\?\`) paths
/// are simplified first ([`strip_verbatim`]).
pub fn classify_windows(
    exe: &Path,
    has_uninstaller: bool,
    program_files: &[PathBuf],
    x86_64: bool,
) -> InstallKind {
    let link = |why: &str| InstallKind::LinkOnly { why: why.into() };
    if !x86_64 {
        return link("There is no mvid installer for this kind of Windows PC.");
    }
    if !has_uninstaller {
        return link("This copy was not installed with the mvid installer.");
    }
    // Split by hand so the rules are the same (and testable) on every OS.
    let s = strip_verbatim(&exe.to_string_lossy());
    if s.starts_with(r"\\?\") {
        return link("mvid runs from a folder the installer cannot update.");
    }
    let exe = Path::new(&s);
    let Some(i) = s.rfind(['\\', '/']) else {
        return link("This copy was not installed with the mvid installer.");
    };
    let dir = PathBuf::from(&s[..i]);
    let norm = |p: &Path| {
        let mut s = p.to_string_lossy().replace('/', "\\").to_lowercase();
        if !s.ends_with('\\') {
            s.push('\\');
        }
        s
    };
    let d = norm(&dir);
    let all_users = program_files
        .iter()
        .filter(|p| !p.as_os_str().is_empty())
        .any(|p| d.starts_with(&norm(p)));
    InstallKind::WindowsInstaller {
        exe: exe.to_path_buf(),
        dir,
        all_users,
    }
}

/// Inno Setup leaves `unins000.exe` + `unins000.dat` (or a higher number)
/// next to the program; the portable zip has none.
pub fn has_inno_uninstaller(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    let names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_lowercase())
        .collect();
    names.iter().any(|n| {
        n.starts_with("unins") && n.ends_with(".exe") && names.contains(&n.replace(".exe", ".dat"))
    })
}

/// What `classify_linux` needs to know about the environment.
#[derive(Clone, Debug, Default)]
pub struct LinuxEnv {
    /// `APPIMAGE` is set.
    pub appimage: bool,
    /// `/.flatpak-info` exists.
    pub flatpak: bool,
    /// `SNAP` is set.
    pub snap: bool,
    pub x86_64: bool,
}

/// Linux: replace in place only for the tarball's binary in a writable,
/// not package-managed directory.
pub fn classify_linux(exe: &Path, env: &LinuxEnv, dir_writable: bool) -> InstallKind {
    let link = |why: &str| InstallKind::LinkOnly { why: why.into() };
    let s = exe.to_string_lossy();
    if env.appimage || s.starts_with("/tmp/.mount_") {
        return link("This is an AppImage: download the new AppImage from the release page.");
    }
    if env.flatpak || env.snap {
        return link("Update mvid through your software center.");
    }
    if s.starts_with("/usr/") && !s.starts_with("/usr/local/") {
        return link("mvid was installed by your package manager; update it there.");
    }
    if !env.x86_64 {
        return link("There is no mvid download for this kind of Linux computer.");
    }
    if !dir_writable {
        return link(NOT_WRITABLE);
    }
    InstallKind::LinuxBinary {
        exe: exe.to_path_buf(),
    }
}

/// Whether we may create and rename entries in `dir`.
#[cfg(unix)]
pub fn dir_writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: valid NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// The running app's installation (reads `current_exe` and the environment).
pub fn detect() -> InstallKind {
    let exe = match std::env::current_exe() {
        // On Windows `canonicalize` gives a `\\?\` path; `current_exe` is
        // already absolute there (classify_windows strips it anyway).
        Ok(e) if cfg!(windows) => e,
        Ok(e) => e.canonicalize().unwrap_or(e),
        Err(e) => {
            return InstallKind::LinkOnly {
                why: format!("Cannot tell where mvid is installed ({e})."),
            };
        }
    };
    detect_for(&exe)
}

#[cfg(target_os = "macos")]
fn detect_for(exe: &Path) -> InstallKind {
    let Some(bundle) = crate::autostart::bundle_of(exe) else {
        return classify_macos(exe, false, false);
    };
    let parent = bundle.parent().unwrap_or(Path::new("/"));
    let writable = dir_writable(parent) && dir_writable(&bundle);
    classify_macos(exe, writable, read_only_volume(&bundle))
}

#[cfg(target_os = "macos")]
fn read_only_volume(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: valid path; statfs fills the zeroed struct.
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(c.as_ptr(), &mut st) != 0 {
            return true;
        }
        st.f_flags & (libc::MNT_RDONLY as u32) != 0
    }
}

#[cfg(target_os = "windows")]
fn detect_for(exe: &Path) -> InstallKind {
    let pf: Vec<PathBuf> = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    let dir = exe.parent().unwrap_or(Path::new("."));
    classify_windows(
        exe,
        has_inno_uninstaller(dir),
        &pf,
        cfg!(target_arch = "x86_64"),
    )
}

#[cfg(target_os = "linux")]
fn detect_for(exe: &Path) -> InstallKind {
    let env = LinuxEnv {
        appimage: std::env::var_os("APPIMAGE").is_some(),
        flatpak: Path::new("/.flatpak-info").exists(),
        snap: std::env::var_os("SNAP").is_some(),
        x86_64: cfg!(target_arch = "x86_64"),
    };
    let dir = exe.parent().unwrap_or(Path::new("/"));
    classify_linux(exe, &env, dir_writable(dir))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn detect_for(_exe: &Path) -> InstallKind {
    InstallKind::LinkOnly {
        why: "Automatic updates are not available on this system.".into(),
    }
}

/// Install the verified `asset` of `version` (blocking). Nothing is changed
/// when this fails.
#[cfg_attr(windows, allow(unused_variables))]
pub fn stage(kind: &InstallKind, asset: &Path, version: &Version) -> Result<PostExit, String> {
    match kind {
        #[cfg(target_os = "macos")]
        InstallKind::MacBundle { bundle } => super::macos::install(bundle, asset, version),
        #[cfg(not(target_os = "macos"))]
        InstallKind::MacBundle { .. } => Err("Not on macOS.".into()),
        InstallKind::WindowsInstaller { dir, all_users, .. } => Ok(PostExit::RunInstaller {
            exe: asset.to_path_buf(),
            args: super::windows::installer_args(dir, *all_users),
        }),
        #[cfg(unix)]
        InstallKind::LinuxBinary { exe } => super::linux::install(exe, asset, version),
        #[cfg(not(unix))]
        InstallKind::LinuxBinary { .. } => Err("Not on Linux.".into()),
        InstallKind::LinkOnly { why } => Err(why.clone()),
    }
}

/// Create a new directory `<root>/<prefix><random>` only we can use.
pub fn create_private_dir(root: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    let mut last = None;
    for i in 0..16u32 {
        let p = root.join(format!("{prefix}{}", random_suffix(i)));
        match b.create(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no free name")))
}

/// Not secret (directories are created exclusively, mode 0700): only has
/// to differ between attempts and processes.
fn random_suffix(salt: u32) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(salt);
    h.write_u32(std::process::id());
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    format!("{}-{:016x}", std::process::id(), h.finish())
}

/// Leftovers of earlier updates (best effort): download folders older than a
/// day in `temp_root`, hidden staging folders next to the bundle, partial
/// binaries next to the Linux executable.
pub fn cleanup_stale(kind: &InstallKind, temp_root: &Path) {
    let day = Duration::from_secs(24 * 3600);
    remove_matching(temp_root, "mvid-update-", Some(day));
    match kind {
        InstallKind::MacBundle { bundle } => {
            if let Some(p) = bundle.parent() {
                remove_matching(p, ".mvid-update-", None);
            }
        }
        InstallKind::LinuxBinary { exe } => {
            if let Some(p) = exe.parent() {
                remove_matching(p, ".mvid-app.new-", None);
            }
        }
        _ => {}
    }
}

fn remove_matching(dir: &Path, prefix: &str, min_age: Option<Duration>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let Ok(md) = e.path().symlink_metadata() else {
            continue;
        };
        if let Some(age) = min_age
            && md
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_none_or(|a| a < age)
        {
            continue;
        }
        let p = e.path();
        let r = if md.is_dir() {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
        if r.is_ok() {
            tracing::info!(path = %p.display(), "removed an old update leftover");
        }
    }
}

/// Run `<exe> --version` (at most `timeout`) and require `mvid-app <version>`.
pub fn check_version_output(
    exe: &Path,
    version: &Version,
    timeout: Duration,
) -> Result<(), String> {
    let out = run_version(exe, timeout)?;
    let want = format!("mvid-app {version}");
    if out.trim() == want {
        Ok(())
    } else {
        Err(format!(
            "The new version does not start correctly here (it said {:?}); not installing.",
            out.trim().chars().take(80).collect::<String>()
        ))
    }
}

fn run_version(exe: &Path, timeout: Duration) -> Result<String, String> {
    use std::io::Read;
    let start = Instant::now();
    let mut child = loop {
        let spawned = Command::new(exe)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            // ETXTBSY: a process forked elsewhere in this one (another
            // thread) still holds the just-written file open for writing
            // until it execs; that clears within milliseconds.
            Err(e) if e.raw_os_error() == Some(26) && cfg!(unix) && start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            r => {
                break r.map_err(|e| {
                    format!("The new version does not start here ({e}); not installing.")
                })?;
            }
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("The new version did not answer; not installing.".into());
            }
        }
    }
    let mut s = String::new();
    if let Some(o) = child.stdout.take() {
        let _ = o.take(4096).read_to_string(&mut s);
    }
    Ok(s)
}

/// Finish an update after the app's window and runtime stopped: start the
/// relaunch helper or the installer, detached, and return at once.
pub fn run_post_exit(p: PostExit) {
    tracing::info!(post_exit = ?p, "finishing the update");
    if let Err(e) = spawn_post_exit(&p) {
        tracing::error!(error = %e, "could not finish the update");
        eprintln!("mvid-app: could not finish the update: {e}");
    }
}

/// The helper script: wait (up to 30 s) for process `$1` to end, then start
/// `$2`. Paths are positional parameters, never part of the script.
pub fn relaunch_script(macos_open: bool) -> &'static str {
    if macos_open {
        "i=0; while kill -0 \"$1\" 2>/dev/null && [ $i -lt 150 ]; do sleep 0.2; i=$((i+1)); done; \
         exec /usr/bin/open -n \"$2\""
    } else {
        "i=0; while kill -0 \"$1\" 2>/dev/null && [ $i -lt 150 ]; do sleep 0.2; i=$((i+1)); done; \
         exec \"$2\""
    }
}

#[cfg(unix)]
fn spawn_post_exit(p: &PostExit) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    match p {
        PostExit::Relaunch { path, macos_open } => {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(relaunch_script(*macos_open))
                .arg("mvid-relaunch")
                .arg(std::process::id().to_string())
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()?;
            Ok(())
        }
        PostExit::RunInstaller { .. } => Err(std::io::Error::other("installer on unix")),
    }
}

#[cfg(windows)]
fn spawn_post_exit(p: &PostExit) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    match p {
        PostExit::RunInstaller { exe, args } => {
            Command::new(exe)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                .spawn()?;
            Ok(())
        }
        PostExit::Relaunch { path, .. } => {
            Command::new(path)
                .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                .spawn()?;
            Ok(())
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn spawn_post_exit(_p: &PostExit) -> std::io::Result<()> {
    Err(std::io::Error::other("unsupported"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_link(k: &InstallKind) -> bool {
        matches!(k, InstallKind::LinkOnly { .. })
    }

    #[test]
    fn macos_classes() {
        let exe = Path::new("/Applications/mvid.app/Contents/MacOS/mvid-app");
        assert_eq!(
            classify_macos(exe, true, false),
            InstallKind::MacBundle {
                bundle: "/Applications/mvid.app".into()
            }
        );
        assert!(is_link(&classify_macos(exe, false, false)));
        assert!(is_link(&classify_macos(exe, true, true)));
        assert!(is_link(&classify_macos(
            Path::new(
                "/private/var/folders/x/AppTranslocation/ABC/d/mvid.app/Contents/MacOS/mvid-app"
            ),
            true,
            false
        )));
        assert!(is_link(&classify_macos(
            Path::new("/Users/u/src/target/release/mvid-app"),
            true,
            false
        )));
        // A renamed bundle keeps its name.
        assert_eq!(
            classify_macos(
                Path::new("/Users/u/Apps/My mvid.app/Contents/MacOS/mvid-app"),
                true,
                false
            ),
            InstallKind::MacBundle {
                bundle: "/Users/u/Apps/My mvid.app".into()
            }
        );
    }

    #[test]
    fn windows_classes() {
        let pf = vec![
            PathBuf::from("C:\\Program Files"),
            PathBuf::from("C:\\Program Files (x86)"),
            PathBuf::new(),
        ];
        let user = Path::new("C:\\Users\\u\\AppData\\Local\\Programs\\mvid\\mvid-app.exe");
        match classify_windows(user, true, &pf, true) {
            InstallKind::WindowsInstaller { all_users, .. } => assert!(!all_users),
            k => panic!("{k:?}"),
        }
        let all = Path::new("c:\\program files\\mvid\\mvid-app.exe");
        match classify_windows(all, true, &pf, true) {
            InstallKind::WindowsInstaller { all_users, .. } => assert!(all_users),
            k => panic!("{k:?}"),
        }
        // "C:\Program Files Extra" is not under "C:\Program Files".
        let other = Path::new("C:\\Program Files Extra\\mvid\\mvid-app.exe");
        match classify_windows(other, true, &pf, true) {
            InstallKind::WindowsInstaller { all_users, .. } => assert!(!all_users),
            k => panic!("{k:?}"),
        }
        assert!(is_link(&classify_windows(user, false, &pf, true)));
        assert!(is_link(&classify_windows(user, true, &pf, false)));
        // A canonicalized (verbatim) path: all-users, and a plain /DIR=.
        let verbatim = Path::new(r"\\?\C:\Program Files\mvid\mvid-app.exe");
        match classify_windows(verbatim, true, &pf, true) {
            InstallKind::WindowsInstaller {
                exe,
                dir,
                all_users,
            } => {
                assert!(all_users);
                assert_eq!(exe, Path::new(r"C:\Program Files\mvid\mvid-app.exe"));
                assert_eq!(dir, Path::new(r"C:\Program Files\mvid"));
                let args = super::super::windows::installer_args(&dir, all_users);
                assert!(args.contains(&"/ALLUSERS".to_string()));
                assert!(args.contains(&r"/DIR=C:\Program Files\mvid".to_string()));
                assert!(args.iter().all(|a| !a.contains('?')));
            }
            k => panic!("{k:?}"),
        }
    }

    #[test]
    fn verbatim_paths() {
        assert_eq!(strip_verbatim(r"\\?\C:\a\b.exe"), r"C:\a\b.exe");
        assert_eq!(
            strip_verbatim(r"\\?\UNC\srv\share\mvid"),
            r"\\srv\share\mvid"
        );
        assert_eq!(strip_verbatim(r"C:\a"), r"C:\a");
        assert_eq!(strip_verbatim(r"\\srv\share"), r"\\srv\share");
        // No plain form: unchanged.
        let g = r"\\?\Volume{0000}\mvid";
        assert_eq!(strip_verbatim(g), g);
        let pf = [PathBuf::from(r"C:\Program Files")];
        assert!(is_link(&classify_windows(
            Path::new(r"\\?\Volume{0000}\mvid\mvid-app.exe"),
            true,
            &pf,
            true
        )));
    }

    #[test]
    fn inno_uninstaller_detection() {
        let d = tempfile::tempdir().unwrap();
        assert!(!has_inno_uninstaller(d.path()));
        std::fs::write(d.path().join("mvid-app.exe"), b"").unwrap();
        std::fs::write(d.path().join("unins000.exe"), b"").unwrap();
        assert!(!has_inno_uninstaller(d.path()), "needs the .dat too");
        std::fs::write(d.path().join("unins000.dat"), b"").unwrap();
        assert!(has_inno_uninstaller(d.path()));
        assert!(!has_inno_uninstaller(&d.path().join("missing")));
    }

    #[test]
    fn linux_classes() {
        let env = LinuxEnv {
            x86_64: true,
            ..Default::default()
        };
        let home = Path::new("/home/u/bin/mvid-app");
        assert_eq!(
            classify_linux(home, &env, true),
            InstallKind::LinuxBinary { exe: home.into() }
        );
        assert!(is_link(&classify_linux(home, &env, false)));
        assert!(is_link(&classify_linux(
            Path::new("/usr/bin/mvid-app"),
            &env,
            true
        )));
        assert!(!is_link(&classify_linux(
            Path::new("/usr/local/bin/mvid-app"),
            &env,
            true
        )));
        assert!(is_link(&classify_linux(
            Path::new("/tmp/.mount_mvidXYZ/usr/bin/mvid-app"),
            &env,
            true
        )));
        for e in [
            LinuxEnv {
                appimage: true,
                ..env.clone()
            },
            LinuxEnv {
                flatpak: true,
                ..env.clone()
            },
            LinuxEnv {
                snap: true,
                ..env.clone()
            },
            LinuxEnv {
                x86_64: false,
                ..env.clone()
            },
        ] {
            assert!(is_link(&classify_linux(home, &e, true)), "{e:?}");
        }
    }

    #[test]
    fn private_dirs_and_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let a = create_private_dir(root.path(), "mvid-update-").unwrap();
        let b = create_private_dir(root.path(), "mvid-update-").unwrap();
        assert_ne!(a, b);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        // Fresh download folders stay (another instance may be using them);
        // staging leftovers next to the binary go.
        let bin = tempfile::tempdir().unwrap();
        std::fs::write(bin.path().join(".mvid-app.new-123"), b"x").unwrap();
        std::fs::write(bin.path().join("keep"), b"x").unwrap();
        let kind = InstallKind::LinuxBinary {
            exe: bin.path().join("mvid-app"),
        };
        cleanup_stale(&kind, root.path());
        assert!(a.exists() && b.exists());
        assert!(!bin.path().join(".mvid-app.new-123").exists());
        assert!(bin.path().join("keep").exists());
    }

    #[test]
    fn helper_script_takes_paths_as_arguments() {
        for mac in [true, false] {
            let s = relaunch_script(mac);
            assert!(s.contains("\"$1\"") && s.contains("\"$2\""));
        }
        assert!(relaunch_script(true).contains("/usr/bin/open -n"));
    }

    #[cfg(unix)]
    #[test]
    fn version_check_runs_the_new_binary() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("mvid-app");
        std::fs::write(&exe, "#!/bin/sh\necho \"mvid-app 1.2.3\"\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let v = |s| Version::parse(s).unwrap();
        let t = Duration::from_secs(10);
        assert!(check_version_output(&exe, &v("1.2.3"), t).is_ok());
        assert!(check_version_output(&exe, &v("1.2.4"), t).is_err());
        assert!(check_version_output(&d.path().join("missing"), &v("1.2.3"), t).is_err());
        let slow = d.path().join("slow");
        std::fs::write(&slow, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = Instant::now();
        assert!(check_version_output(&slow, &v("1.2.3"), Duration::from_millis(200)).is_err());
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
