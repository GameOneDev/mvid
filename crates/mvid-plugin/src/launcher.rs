//! Starting `mvid-app`.
//!
//! * `MVID_APP` overrides the location (an executable, or a `.app` on macOS).
//! * macOS: through LaunchServices with `/usr/bin/open`, so the app is its own
//!   TCC-responsible process (camera / screen-recording prompts are attributed
//!   to it, not to Mumble): `open -n -a <mvid.app> --args …` when the bundle is
//!   in `/Applications` or `~/Applications`, otherwise `open -n -a mvid --args …`
//!   (LaunchServices looks the app up by name wherever it is registered).
//!
//!   Never an `mvid://` URL: LaunchServices delivers a URL as an Apple Event,
//!   not in argv, so the app would start without its IPC target. And always
//!   `-n`: without it `open` only activates an already running instance and
//!   drops `--args`. The new process hands its target (fresh token) to the
//!   running instance through the app's single-instance socket and exits.
//! * Windows: `%LOCALAPPDATA%\Programs\mvid\mvid-app.exe` or
//!   `%ProgramFiles%\mvid\mvid-app.exe`, detached.
//! * Linux: `mvid-app` on `PATH` or in `~/.local/bin`, in a new session,
//!   double-forked through `/bin/sh` so Mumble never has to reap it.
//!
//! [`plan`] is pure (testable); [`spawn`] executes a plan without blocking.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use mvid_proto::launch::LaunchTarget;

/// Application name `open -a` looks up when the bundle is not at a
/// well-known path.
pub const MACOS_APP_NAME: &str = "mvid";

/// How to start the app.
#[derive(Clone, PartialEq, Eq)]
pub enum LaunchPlan {
    /// `open -n -a <app> --args <args>` (macOS).
    OpenApp {
        /// The `.app` bundle path, or an application name LaunchServices
        /// resolves ([`MACOS_APP_NAME`]).
        app: PathBuf,
        /// App arguments.
        args: Vec<String>,
        /// `app` is a name to look up (failure means "not installed").
        by_name: bool,
    },
    /// Run an executable directly, detached from Mumble.
    Exec {
        /// Executable.
        program: PathBuf,
        /// Arguments.
        args: Vec<String>,
    },
}

impl LaunchPlan {
    /// Whether the spawned process exits quickly and its exit status tells
    /// whether the launch worked (so the caller should poll it).
    pub fn wait_for_exit(&self) -> bool {
        match self {
            LaunchPlan::OpenApp { .. } => true,
            // Linux execs go through a short-lived `/bin/sh` wrapper.
            LaunchPlan::Exec { .. } => cfg!(target_os = "linux"),
        }
    }

    /// Whether a failing launcher exit status means the app is not installed
    /// (as opposed to some other failure).
    pub fn failure_means_not_installed(&self) -> bool {
        matches!(self, LaunchPlan::OpenApp { by_name: true, .. })
    }
}

/// Arguments with the value after `--token` replaced (for logs).
fn redacted(args: &[String]) -> Vec<&str> {
    let mut out = Vec::with_capacity(args.len());
    let mut hide = false;
    for a in args {
        out.push(if hide { "<redacted>" } else { a.as_str() });
        hide = a == "--token";
    }
    out
}

// Hand-written so the IPC token never ends up in a log file.
impl std::fmt::Debug for LaunchPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LaunchPlan::OpenApp { app, args, by_name } => f
                .debug_struct("OpenApp")
                .field("app", app)
                .field("args", &redacted(args))
                .field("by_name", by_name)
                .finish(),
            LaunchPlan::Exec { program, args } => f
                .debug_struct("Exec")
                .field("program", program)
                .field("args", &redacted(args))
                .finish(),
        }
    }
}

/// Inputs to [`plan`], abstracted for tests.
pub struct Env<'a> {
    /// Environment variable lookup.
    pub var: &'a dyn Fn(&str) -> Option<String>,
    /// File-exists check.
    pub exists: &'a dyn Fn(&Path) -> bool,
    /// Target OS (`std::env::consts::OS` values).
    pub os: &'a str,
}

impl Env<'_> {
    /// The real environment of this process.
    pub fn system() -> Env<'static> {
        Env {
            var: &|k| std::env::var(k).ok(),
            exists: &|p| p.exists(),
            os: std::env::consts::OS,
        }
    }
}

/// Decide how to launch the app for `target`, or `None` if it is not installed.
pub fn plan(
    app_override: Option<&Path>,
    target: &LaunchTarget,
    env: &Env<'_>,
) -> Option<LaunchPlan> {
    let args = target.to_args();
    if let Some(p) = app_override {
        if env.os == "macos" && p.extension().is_some_and(|e| e == "app") {
            return Some(LaunchPlan::OpenApp {
                app: p.to_path_buf(),
                args,
                by_name: false,
            });
        }
        return Some(LaunchPlan::Exec {
            program: p.to_path_buf(),
            args,
        });
    }
    let home = (env.var)("HOME").map(PathBuf::from);
    match env.os {
        "macos" => {
            let mut candidates = vec![PathBuf::from("/Applications/mvid.app")];
            if let Some(h) = &home {
                candidates.push(h.join("Applications/mvid.app"));
            }
            Some(match candidates.into_iter().find(|c| (env.exists)(c)) {
                Some(app) => LaunchPlan::OpenApp {
                    app,
                    args,
                    by_name: false,
                },
                None => LaunchPlan::OpenApp {
                    app: PathBuf::from(MACOS_APP_NAME),
                    args,
                    by_name: true,
                },
            })
        }
        "windows" => {
            let mut candidates = Vec::new();
            if let Some(d) = (env.var)("LOCALAPPDATA") {
                candidates.push(PathBuf::from(d).join("Programs\\mvid\\mvid-app.exe"));
            }
            if let Some(d) = (env.var)("ProgramFiles") {
                candidates.push(PathBuf::from(d).join("mvid\\mvid-app.exe"));
            }
            candidates
                .into_iter()
                .find(|c| (env.exists)(c))
                .map(|program| LaunchPlan::Exec { program, args })
        }
        _ => {
            let mut candidates: Vec<PathBuf> = (env.var)("PATH")
                .map(|p| {
                    std::env::split_paths(&p)
                        .map(|d| d.join("mvid-app"))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(h) = &home {
                candidates.push(h.join(".local/bin/mvid-app"));
            }
            candidates
                .into_iter()
                .find(|c| (env.exists)(c))
                .map(|program| LaunchPlan::Exec { program, args })
        }
    }
}

/// Start a plan. Never waits for the process; poll the returned child with
/// `try_wait` when [`LaunchPlan::wait_for_exit`] is true.
pub fn spawn(plan: &LaunchPlan) -> std::io::Result<Child> {
    let mut cmd = command(plan);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
}

/// The command [`spawn`] runs for `plan`.
fn command(plan: &LaunchPlan) -> Command {
    match plan {
        LaunchPlan::OpenApp { app, args, .. } => {
            let mut c = Command::new("/usr/bin/open");
            c.arg("-n").arg("-a").arg(app).arg("--args").args(args);
            c
        }
        LaunchPlan::Exec { program, args } => exec_command(program, args),
    }
}

#[cfg(target_os = "linux")]
fn exec_command(program: &Path, args: &[String]) -> Command {
    use std::os::unix::process::CommandExt;
    // `sh` backgrounds the app and exits at once, so the app is re-parented to
    // init and Mumble never accumulates a zombie. setsid() detaches it from
    // Mumble's session / controlling terminal.
    let mut c = Command::new("/bin/sh");
    c.arg("-c")
        .arg("\"$0\" \"$@\" </dev/null >/dev/null 2>&1 &")
        .arg(program)
        .args(args);
    // SAFETY: setsid is async-signal-safe; no allocation between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    c
}

#[cfg(windows)]
fn exec_command(program: &Path, args: &[String]) -> Command {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut c = Command::new(program);
    c.args(args)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    c
}

#[cfg(not(any(target_os = "linux", windows)))]
fn exec_command(program: &Path, args: &[String]) -> Command {
    let mut c = Command::new(program);
    c.args(args);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> LaunchTarget {
        LaunchTarget {
            ipc: "mvid-plugin-bob.sock".into(),
            token: "tok".into(),
            watch: None,
        }
    }

    #[test]
    fn macos_prefers_installed_bundle_then_app_name() {
        let var = |k: &str| (k == "HOME").then(|| "/Users/bob".to_string());
        let exists = |p: &Path| p == Path::new("/Users/bob/Applications/mvid.app");
        let env = Env {
            var: &var,
            exists: &exists,
            os: "macos",
        };
        assert_eq!(
            plan(None, &target(), &env),
            Some(LaunchPlan::OpenApp {
                app: "/Users/bob/Applications/mvid.app".into(),
                args: target().to_args(),
                by_name: false,
            })
        );
        let none = |_: &Path| false;
        let env = Env {
            var: &var,
            exists: &none,
            os: "macos",
        };
        // Never a URL (Apple Events do not reach argv): look up by name.
        let p = plan(None, &target(), &env).unwrap();
        assert_eq!(
            p,
            LaunchPlan::OpenApp {
                app: MACOS_APP_NAME.into(),
                args: target().to_args(),
                by_name: true,
            }
        );
        assert!(p.failure_means_not_installed());
        assert!(p.wait_for_exit());
    }

    #[test]
    fn debug_output_redacts_token() {
        let t = LaunchTarget {
            token: "s3cr3t-token".into(),
            ..target()
        };
        for p in [
            LaunchPlan::OpenApp {
                app: "/Applications/mvid.app".into(),
                args: t.to_args(),
                by_name: false,
            },
            LaunchPlan::Exec {
                program: "/usr/bin/mvid-app".into(),
                args: t.to_args(),
            },
        ] {
            let s = format!("{p:?}");
            assert!(!s.contains("s3cr3t"), "{s}");
            assert!(s.contains("--token") && s.contains("<redacted>"), "{s}");
            assert!(s.contains("mvid-plugin-bob.sock"), "{s}");
        }
    }

    #[test]
    fn open_command_starts_a_new_instance_with_args() {
        // Build (do not run) the command and check its argv.
        let p = LaunchPlan::OpenApp {
            app: MACOS_APP_NAME.into(),
            args: target().to_args(),
            by_name: true,
        };
        let c = command(&p);
        assert_eq!(c.get_program(), "/usr/bin/open");
        let argv: Vec<_> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let mut want = vec![
            "-n".to_string(),
            "-a".into(),
            "mvid".into(),
            "--args".into(),
        ];
        want.extend(target().to_args());
        assert_eq!(argv, want);
    }

    #[cfg(unix)]
    #[test]
    fn override_and_linux_path() {
        let var = |k: &str| match k {
            "PATH" => Some("/usr/bin:/opt/mvid/bin".to_string()),
            "HOME" => Some("/home/bob".to_string()),
            _ => None,
        };
        let exists = |p: &Path| p == Path::new("/opt/mvid/bin/mvid-app");
        let env = Env {
            var: &var,
            exists: &exists,
            os: "linux",
        };
        assert_eq!(
            plan(None, &target(), &env),
            Some(LaunchPlan::Exec {
                program: "/opt/mvid/bin/mvid-app".into(),
                args: target().to_args()
            })
        );
        let none = |_: &Path| false;
        let env = Env {
            var: &var,
            exists: &none,
            os: "linux",
        };
        assert_eq!(plan(None, &target(), &env), None);
        assert!(matches!(
            plan(
                Some(Path::new("/x/mvid.app")),
                &target(),
                &Env { os: "macos", ..env }
            ),
            Some(LaunchPlan::OpenApp { .. })
        ));
    }

    #[test]
    fn windows_paths() {
        let var = |k: &str| match k {
            "LOCALAPPDATA" => Some("C:\\Users\\bob\\AppData\\Local".to_string()),
            "ProgramFiles" => Some("C:\\Program Files".to_string()),
            _ => None,
        };
        let exists = |p: &Path| p.to_string_lossy().contains("Program Files");
        let env = Env {
            var: &var,
            exists: &exists,
            os: "windows",
        };
        let Some(LaunchPlan::Exec { program, .. }) = plan(None, &target(), &env) else {
            panic!("expected exec plan")
        };
        assert!(program.to_string_lossy().ends_with("mvid-app.exe"));
    }
}
