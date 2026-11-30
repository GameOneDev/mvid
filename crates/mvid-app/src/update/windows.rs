//! Windows: the Inno Setup installer (`mvid-app-<v>-setup.exe`) does the
//! update after mvid exited (docs/design/auto-update.md §5.2). Only the
//! argument list lives here (pure); `install::run_post_exit` starts it.

use std::path::Path;

/// Tells the installer's `[Run]` entry to start mvid again.
pub const RELAUNCH_ARG: &str = "/MVIDRELAUNCH=1";

/// Arguments for a silent in-place upgrade of the installation in `dir`:
/// no wizard, no message boxes, no reboot, close a still running mvid, the
/// same privilege mode (so Inno finds the existing install under HKCU or
/// HKLM), the same folder, and relaunch mvid afterwards (`[Run]` entry of
/// `packaging/windows/mvid-app.iss` checked by `/MVIDRELAUNCH=1`).
///
/// `std::process::Command` quotes an argument with spaces as a whole, which
/// gives Inno's `"/DIR=C:\Program Files\mvid"` form.
pub fn installer_args(dir: &Path, all_users: bool) -> Vec<String> {
    vec![
        "/SILENT".into(),
        "/SUPPRESSMSGBOXES".into(),
        "/NORESTART".into(),
        "/CLOSEAPPLICATIONS".into(),
        if all_users {
            "/ALLUSERS"
        } else {
            "/CURRENTUSER"
        }
        .into(),
        format!("/DIR={}", dir.display()),
        RELAUNCH_ARG.into(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        let a = installer_args(Path::new("C:\\Program Files\\mvid"), true);
        assert_eq!(
            a,
            [
                "/SILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/CLOSEAPPLICATIONS",
                "/ALLUSERS",
                "/DIR=C:\\Program Files\\mvid",
                "/MVIDRELAUNCH=1"
            ]
        );
        let a = installer_args(
            Path::new("C:\\Users\\u\\AppData\\Local\\Programs\\mvid"),
            false,
        );
        assert!(a.contains(&"/CURRENTUSER".to_string()));
        assert!(!a.contains(&"/ALLUSERS".to_string()));
    }
}
