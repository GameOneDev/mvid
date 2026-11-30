//! macOS: swap the `.app` bundle for the one in the release zip
//! (docs/design/auto-update.md §5.1).
//!
//! The zip is unpacked with `ditto` (the inverse of how
//! `scripts/bundle-macos-app.sh` packs it) into a hidden staging folder next
//! to the bundle (same volume: the swap is a rename, never a copy). The new
//! bundle is checked (version, it starts, code signature, same Team ID) and
//! then exchanged atomically with `renamex_np(RENAME_SWAP)`.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use mvid_proto::release::Version;

use super::install::{PostExit, check_version_output, create_private_dir};

const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Install the verified `zip` of `version` over `bundle`.
pub fn install(bundle: &Path, zip: &Path, version: &Version) -> Result<PostExit, String> {
    let parent = bundle.parent().ok_or("mvid's folder is unknown.")?;
    let staging = create_private_dir(parent, ".mvid-update-")
        .map_err(|e| format!("Cannot write next to mvid ({e})."))?;
    let r = install_in(bundle, zip, version, &staging);
    if let Err(e) = std::fs::remove_dir_all(&staging) {
        tracing::info!(error = %e, path = %staging.display(), "staging folder left behind");
    }
    r?;
    Ok(PostExit::Relaunch {
        path: bundle.to_path_buf(),
        macos_open: true,
    })
}

fn install_in(bundle: &Path, zip: &Path, version: &Version, staging: &Path) -> Result<(), String> {
    let out = staging.join("new");
    let st = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(zip)
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Could not unpack the update ({e})."))?;
    if !st.success() {
        return Err("Could not unpack the update.".into());
    }
    let new = single_app(&out)?;
    check_bundle(&new, version, team_id(bundle).as_deref())?;
    swap(&new, bundle, staging, true)
}

/// The zip holds exactly one entry, `mvid.app`, a real directory.
fn single_app(dir: &Path) -> Result<PathBuf, String> {
    let bad = || "The update does not contain mvid.app; not installing.".to_string();
    let entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|_| bad())?
        .flatten()
        .map(|e| e.path())
        .collect();
    if entries.len() != 1 || entries[0].file_name() != Some("mvid.app".as_ref()) {
        return Err(bad());
    }
    let md = entries[0].symlink_metadata().map_err(|_| bad())?;
    if !md.is_dir() {
        return Err(bad());
    }
    Ok(entries[0].clone())
}

/// `X.Y.Z` (Info.plist versions have no pre-release part).
fn numeric(v: &Version) -> String {
    format!("{}.{}.{}", v.major, v.minor, v.patch)
}

/// Checks on the unpacked bundle before anything is replaced.
pub fn check_bundle(new: &Path, version: &Version, team: Option<&str>) -> Result<(), String> {
    let plist = new.join("Contents/Info.plist");
    if !plist.is_file() {
        return Err("The update has no Info.plist; not installing.".into());
    }
    let out = Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
        .arg(&plist)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("Cannot read the update's version ({e})."))?;
    let short = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || short != numeric(version) {
        return Err(format!(
            "The update says it is version {short:?}, not {}; not installing.",
            numeric(version)
        ));
    }
    let exe = new.join("Contents/MacOS/mvid-app");
    let md = exe
        .symlink_metadata()
        .map_err(|_| "The update has no mvid-app program; not installing.".to_string())?;
    {
        use std::os::unix::fs::PermissionsExt;
        if !md.is_file() || md.permissions().mode() & 0o111 == 0 {
            return Err("The update's mvid-app is not a program; not installing.".into());
        }
    }
    check_version_output(&exe, version, VERSION_TIMEOUT)?;
    let st = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(new)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Cannot check the update's signature ({e})."))?;
    if !st.success() {
        return Err("The update's code signature is not valid; not installing.".into());
    }
    if let Some(t) = team
        && team_id(new).as_deref() != Some(t)
    {
        return Err("The update is signed by someone else; not installing.".into());
    }
    Ok(())
}

/// The signing Team ID of a bundle (`None`: ad-hoc or unsigned).
pub fn team_id(bundle: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=2"])
        .arg(bundle)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .ok()?;
    // codesign -d prints to stderr.
    let text = String::from_utf8_lossy(&out.stderr);
    text.lines()
        .find_map(|l| l.strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != "not set")
        .map(str::to_string)
}

fn cpath(p: &Path) -> Result<CString, String> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| "bad path".to_string())
}

/// Put `new` at `target`. With `try_swap`, one atomic exchange
/// (`renamex_np(RENAME_SWAP)`: the old bundle ends up at `new`'s path);
/// where that is unsupported, two renames through `<staging>/old.app`, with
/// the old bundle put back if the second one fails.
pub fn swap(new: &Path, target: &Path, staging: &Path, try_swap: bool) -> Result<(), String> {
    if try_swap {
        let (a, b) = (cpath(new)?, cpath(target)?);
        // SAFETY: two valid NUL-terminated paths.
        let r = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENOTSUP) | Some(libc::EINVAL) => {
                tracing::info!(error = %e, "RENAME_SWAP unsupported here; renaming twice");
            }
            _ => return Err(format!("Could not replace mvid ({e}).")),
        }
    }
    let old = staging.join("old.app");
    std::fs::rename(target, &old).map_err(|e| format!("Could not replace mvid ({e})."))?;
    if let Err(e) = std::fs::rename(new, target) {
        let _ = std::fs::rename(&old, target);
        return Err(format!("Could not replace mvid ({e})."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fake bundle whose program prints `mvid-app <version>`, ad-hoc
    /// signed (`None` if codesign cannot sign here).
    fn fake_bundle(dir: &Path, short: &str, says: &str) -> Option<PathBuf> {
        let app = dir.join("mvid.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>dev.mvid.test</string>\
                 <key>CFBundleExecutable</key><string>mvid-app</string>\
                 <key>CFBundleShortVersionString</key><string>{short}</string>\
                 <key>CFBundlePackageType</key><string>APPL</string></dict></plist>\n"
            ),
        )
        .unwrap();
        let exe = app.join("Contents/MacOS/mvid-app");
        std::fs::write(&exe, format!("#!/bin/sh\necho \"mvid-app {says}\"\n")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ok = Command::new("/usr/bin/codesign")
            .args(["--force", "-s", "-"])
            .arg(&app)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok.then_some(app)
    }

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn checks_the_new_bundle() {
        let d = tempfile::tempdir().unwrap();
        let Some(good) = fake_bundle(&d.path().join("a"), "0.2.0", "0.2.0") else {
            eprintln!("codesign unavailable; skipped");
            return;
        };
        check_bundle(&good, &v("0.2.0"), None).unwrap();
        // The pre-release part is not in Info.plist.
        let Some(rc) = fake_bundle(&d.path().join("rc"), "0.2.0", "0.2.0-rc.1") else {
            return;
        };
        check_bundle(&rc, &v("0.2.0-rc.1"), None).unwrap();
        assert!(check_bundle(&good, &v("0.3.0"), None).is_err());
        // Says another version when run.
        let Some(liar) = fake_bundle(&d.path().join("b"), "0.2.0", "0.1.0") else {
            return;
        };
        assert!(check_bundle(&liar, &v("0.2.0"), None).is_err());
        // Ad-hoc signed has no Team ID: refused when the old one had one.
        assert_eq!(team_id(&good), None);
        assert!(check_bundle(&good, &v("0.2.0"), Some("ABCDE12345")).is_err());
        // Changed after signing.
        std::fs::write(good.join("Contents/MacOS/extra"), b"x").unwrap();
        assert!(check_bundle(&good, &v("0.2.0"), None).is_err());
    }

    fn marker(app: &Path) -> String {
        std::fs::read_to_string(app.join("Contents/Info.plist")).unwrap()
    }

    fn plain_bundle(dir: &Path, tag: &str) -> PathBuf {
        let app = dir.join("mvid.app");
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(app.join("Contents/Info.plist"), tag).unwrap();
        app
    }

    #[test]
    fn swaps_atomically_or_with_two_renames() {
        for try_swap in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let target = plain_bundle(d.path(), "old");
            let staging = d.path().join(".mvid-update-x");
            let new = plain_bundle(&staging.join("new"), "new");
            swap(&new, &target, &staging, try_swap).unwrap();
            assert_eq!(marker(&target), "new");
            if try_swap {
                assert_eq!(marker(&new), "old");
            } else {
                assert_eq!(marker(&staging.join("old.app")), "old");
            }
        }
    }

    #[test]
    fn failed_swap_keeps_the_old_bundle() {
        let d = tempfile::tempdir().unwrap();
        let target = plain_bundle(d.path(), "old");
        let staging = d.path().join(".mvid-update-x");
        std::fs::create_dir_all(&staging).unwrap();
        let missing = staging.join("new/mvid.app");
        assert!(swap(&missing, &target, &staging, true).is_err());
        assert_eq!(marker(&target), "old");
        assert!(swap(&missing, &target, &staging, false).is_err());
        assert_eq!(marker(&target), "old");
    }

    #[test]
    fn installs_from_a_zip() {
        let d = tempfile::tempdir().unwrap();
        let apps = d.path().join("Applications");
        std::fs::create_dir_all(&apps).unwrap();
        let Some(old) = fake_bundle(&apps, "0.1.0", "0.1.0") else {
            return;
        };
        let src = d.path().join("src");
        let Some(new) = fake_bundle(&src, "0.2.0", "0.2.0") else {
            return;
        };
        let zip = d.path().join("mvid-0.2.0-macos.zip");
        let st = Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&new)
            .arg(&zip)
            .status()
            .unwrap();
        assert!(st.success());
        // Wrong version: nothing changes, no staging left.
        assert!(install(&old, &zip, &v("0.3.0")).is_err());
        assert!(marker(&old).contains("0.1.0"));
        let p = install(&old, &zip, &v("0.2.0")).unwrap();
        assert_eq!(
            p,
            PostExit::Relaunch {
                path: old.clone(),
                macos_open: true
            }
        );
        assert!(marker(&old).contains("0.2.0"));
        let left: Vec<_> = std::fs::read_dir(&apps)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("mvid.app")]);
    }
}
