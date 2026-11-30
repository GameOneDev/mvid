//! Linux: replace the running binary with the one from the release tarball
//! (docs/design/auto-update.md §5.3).
//!
//! The new binary is extracted next to the old one (same directory, so the
//! final `rename` is atomic), must answer `--version` with the new version,
//! and then replaces the old file. The running process keeps its open inode.
//! Written for POSIX, so the tests also run on macOS.

#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use mvid_proto::release::{self, Version};

#[cfg(unix)]
use super::install::{PostExit, check_version_output};

/// Largest binary taken from the tarball.
#[cfg(unix)]
const MAX_BINARY: u64 = 512 << 20;
#[cfg(unix)]
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Install `mvid-app` from the verified tarball `tgz` over `exe`.
#[cfg(unix)]
pub fn install(exe: &Path, tgz: &Path, version: &Version) -> Result<PostExit, String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let dir = exe.parent().ok_or("mvid's folder is unknown.")?;
    let new = dir.join(format!(".mvid-app.new-{}", std::process::id()));
    let _ = std::fs::remove_file(&new);
    let result = (|| {
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&new)
            .map_err(|e| format!("Cannot write next to mvid ({e})."))?;
        let file = std::fs::File::open(tgz).map_err(|e| e.to_string())?;
        let gz = flate2::read::GzDecoder::new(std::io::BufReader::new(file));
        let member = release::linux_tar_member(version);
        super::tar_reader::extract_one(gz, &member, MAX_BINARY, &mut out)
            .map_err(|e| format!("The download is not a usable mvid archive ({e})."))?;
        out.sync_all().map_err(|e| e.to_string())?;
        // Closed before running it (ETXTBSY otherwise).
        drop(out);
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        check_version_output(&new, version, VERSION_TIMEOUT)?;
        // Keep the old file's permission bits when they differ.
        if let Ok(md) = std::fs::metadata(exe) {
            let mode = md.permissions().mode() & 0o7777;
            if mode != 0o755 && mode & 0o100 != 0 {
                let _ = std::fs::set_permissions(&new, std::fs::Permissions::from_mode(mode));
            }
        }
        std::fs::rename(&new, exe).map_err(|e| format!("Could not replace mvid ({e})."))
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    Ok(PostExit::Relaunch {
        path: exe.to_path_buf(),
        macos_open: false,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn tarball(version: &str, script: &str) -> Vec<u8> {
        let v = Version::parse(version).unwrap();
        let tar = crate::update::tar_reader::build(&[
            (
                &format!("mvid-app-{version}-linux-x86_64/LICENSE"),
                b'0',
                b"MIT",
            ),
            (&release::linux_tar_member(&v), b'0', script.as_bytes()),
        ]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    fn setup(script_version: &str) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("mvid-app");
        std::fs::write(&exe, "#!/bin/sh\necho \"mvid-app 0.1.0\"\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tgz = d.path().join("dl.tar.gz");
        std::fs::write(
            &tgz,
            tarball(
                "0.2.0",
                &format!("#!/bin/sh\necho \"mvid-app {script_version}\"\n"),
            ),
        )
        .unwrap();
        (d, exe, tgz)
    }

    fn leftovers(d: &Path) -> usize {
        std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".mvid-app.new-")
            })
            .count()
    }

    #[test]
    fn replaces_the_binary() {
        let (d, exe, tgz) = setup("0.2.0");
        let v = Version::parse("0.2.0").unwrap();
        let p = install(&exe, &tgz, &v).unwrap();
        assert_eq!(
            p,
            PostExit::Relaunch {
                path: exe.clone(),
                macos_open: false
            }
        );
        assert!(
            std::fs::read_to_string(&exe)
                .unwrap()
                .contains("mvid-app 0.2.0")
        );
        assert_eq!(leftovers(d.path()), 0);
    }

    #[test]
    fn refuses_a_binary_with_the_wrong_version() {
        let (d, exe, tgz) = setup("0.1.9");
        let v = Version::parse("0.2.0").unwrap();
        assert!(install(&exe, &tgz, &v).is_err());
        assert!(
            std::fs::read_to_string(&exe)
                .unwrap()
                .contains("mvid-app 0.1.0")
        );
        assert_eq!(leftovers(d.path()), 0);
    }

    #[test]
    fn refuses_an_archive_without_the_binary() {
        let (d, exe, tgz) = setup("0.2.0");
        // The tarball has 0.2.0's layout; asking for 0.3.0 finds nothing.
        let v = Version::parse("0.3.0").unwrap();
        assert!(install(&exe, &tgz, &v).is_err());
        std::fs::write(&tgz, b"not gzip").unwrap();
        assert!(install(&exe, &tgz, &Version::parse("0.2.0").unwrap()).is_err());
        assert!(
            std::fs::read_to_string(&exe)
                .unwrap()
                .contains("mvid-app 0.1.0")
        );
        assert_eq!(leftovers(d.path()), 0);
    }
}
