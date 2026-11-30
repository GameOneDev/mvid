//! The app updater against a local HTTP server (never GitHub): checks,
//! downloads with SHA-256 verification, refusals, and the whole flow through
//! the controller. Installs only ever target temp directories (a fake
//! `mvid-app` shell script in the Linux tarball layout); nothing runs after
//! "exit".
#![cfg(unix)]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mvid_app::config::Config;
use mvid_app::core::{self, CoreHandle, CoreOptions, UiCommand};
use mvid_app::update::http::sha256;
use mvid_app::update::{
    InstallKind, PostExit, UpdateAction, UpdateEvent, UpdateOptions, UpdateStatus, Updater,
};
use mvid_proto::release::Version;
use parking_lot::Mutex;
use std::io::Write;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const NEW: &str = "1.1.0";

#[derive(Clone)]
struct Route {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn ok(body: impl Into<Vec<u8>>) -> Route {
    Route {
        status: 200,
        headers: Vec::new(),
        body: body.into(),
    }
}

struct Server {
    base: String,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    /// (path, user agent) of every request.
    hits: Arc<Mutex<Vec<(String, String)>>>,
}

impl Server {
    fn set(&self, path: &str, r: Route) {
        self.routes.lock().insert(path.into(), r);
    }
    fn hit_paths(&self) -> Vec<String> {
        self.hits.lock().iter().map(|h| h.0.clone()).collect()
    }
}

/// A tiny HTTP/1.1 server on 127.0.0.1: one response per connection.
async fn server() -> Server {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    let routes: Arc<Mutex<HashMap<String, Route>>> = Arc::default();
    let hits: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let (r, h) = (routes.clone(), hits.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            let (r, h) = (r.clone(), h.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut b = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16384 {
                    match s.read(&mut b).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&b[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("").to_string();
                let ua = head
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("user-agent: ")
                            .or(l.strip_prefix("User-Agent: "))
                    })
                    .unwrap_or("")
                    .to_string();
                h.lock().push((path.clone(), ua));
                let route = r.lock().get(&path).cloned().unwrap_or(Route {
                    status: 404,
                    headers: Vec::new(),
                    body: Vec::new(),
                });
                let mut out = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    route.status,
                    route.body.len()
                );
                for (k, v) in &route.headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                let _ = s.write_all(out.as_bytes()).await;
                let _ = s.write_all(&route.body).await;
                let _ = s.shutdown().await;
            });
        }
    });
    Server { base, routes, hits }
}

fn tar_name() -> String {
    format!("mvid-app-{NEW}-linux-x86_64.tar.gz")
}

/// The Linux tarball with a fake `mvid-app` that says `says`.
fn tarball(says: &str) -> Vec<u8> {
    let script = format!("#!/bin/sh\necho \"mvid-app {says}\"\n");
    let tar = mvid_app::update::tar_reader::build(&[
        (
            &format!("mvid-app-{NEW}-linux-x86_64/LICENSE"),
            b'0',
            b"MIT",
        ),
        (
            &format!("mvid-app-{NEW}-linux-x86_64/mvid-app"),
            b'0',
            script.as_bytes(),
        ),
    ]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

fn hex(d: &[u8; 32]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Publish release `NEW` with the tarball (`asset`), optionally a
/// `SHA256SUMS` listing `sums_for`'s digest, and `api_size` as the size.
fn publish(s: &Server, asset: &[u8], sums_for: Option<&[u8]>, api_size: usize) {
    let tag = format!("v{NEW}");
    let dl = format!("{}/dl/{tag}", s.base);
    let mut assets = vec![format!(
        r#"{{"name": "{n}", "size": {api_size}, "browser_download_url": "{dl}/{n}"}}"#,
        n = tar_name()
    )];
    if let Some(d) = sums_for {
        let sums = format!(
            "{}  mvid-{NEW}.mumble_plugin\n{}  {}\n",
            "00".repeat(32),
            hex(&sha256(d)),
            tar_name()
        );
        assets.push(format!(
            r#"{{"name": "SHA256SUMS", "size": {}, "browser_download_url": "{dl}/SHA256SUMS"}}"#,
            sums.len()
        ));
        s.set(&format!("/dl/{tag}/SHA256SUMS"), ok(sums));
    }
    let json = format!(
        r#"{{"tag_name": "{tag}", "draft": false, "prerelease": false,
            "html_url": "https://github.com/GameOneDev/mvid/releases/tag/{tag}",
            "assets": [{}]}}"#,
        assets.join(",")
    );
    s.set("/api/latest", ok(json));
    s.set(&format!("/dl/{tag}/{}", tar_name()), ok(asset.to_vec()));
}

/// A fake installed binary (version 1.0.0) in a temp dir.
fn fake_install() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let exe = d.path().join("mvid-app");
    std::fs::write(&exe, "#!/bin/sh\necho \"mvid-app 1.0.0\"\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    (d, exe)
}

fn options(s: &Server, exe: &Path, tmp: &Path) -> UpdateOptions {
    UpdateOptions {
        api_latest: format!("{}/api/latest", s.base),
        api_list: format!("{}/api/list", s.base),
        download_base: format!("{}/dl", s.base),
        allow_loopback_http: true,
        install: InstallKind::LinuxBinary { exe: exe.into() },
        current: Version::parse("1.0.0").unwrap(),
        temp_root: Some(tmp.into()),
        // No automatic check during the tests.
        startup_delay: Duration::from_secs(3600),
        interval: Duration::from_secs(6 * 3600),
        retry_after_error: Duration::from_secs(3600),
    }
}

/// Feed events into the updater until `done` says so (or 10 s pass).
async fn pump(
    u: &mut Updater,
    rx: &mut mpsc::UnboundedReceiver<UpdateEvent>,
    mut done: impl FnMut(&Updater, Option<&PostExit>) -> bool,
) -> (Option<PostExit>, usize) {
    let mut progress = 0;
    let r = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = rx.recv().await.unwrap();
            if matches!(ev, UpdateEvent::Progress { .. }) {
                progress += 1;
            }
            // Installed: restart at once (what the core does when nothing
            // is shared or watched).
            let p = if u.on_event(ev) {
                u.take_restart()
            } else {
                None
            };
            if done(u, p.as_ref()) {
                return p;
            }
        }
    })
    .await
    .expect("updater timed out");
    (r, progress)
}

fn settled(u: &Updater, p: Option<&PostExit>) -> bool {
    p.is_some() || !u.busy()
}

fn temp_entries(d: &Path) -> usize {
    std::fs::read_dir(d).unwrap().count()
}

#[tokio::test]
async fn check_download_verify_install() {
    let s = server().await;
    let asset = tarball(NEW);
    publish(&s, &asset, Some(&asset), asset.len());
    let (dir, exe) = fake_install();
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut u = Updater::new(Some(options(&s, &exe, tmp.path())), tx);

    u.check_now();
    assert_eq!(u.view("").status, UpdateStatus::Checking);
    pump(&mut u, &mut rx, settled).await;
    let v = u.view("");
    assert_eq!(v.status, UpdateStatus::Available);
    let a = v.available.unwrap();
    assert_eq!(a.version, NEW);
    assert_eq!(a.action, UpdateAction::Install);
    assert!(
        a.notes_url
            .starts_with("https://github.com/GameOneDev/mvid/releases/")
    );

    u.install().unwrap();
    let (p, progress) = pump(&mut u, &mut rx, settled).await;
    assert!(progress >= 1, "progress events");
    assert_eq!(
        p,
        Some(PostExit::Relaunch {
            path: exe.clone(),
            macos_open: false
        })
    );
    assert_eq!(u.view("").status, UpdateStatus::Restarting);
    assert!(std::fs::read_to_string(&exe).unwrap().contains(NEW));
    // The download folder is gone; nothing is left next to the binary.
    assert_eq!(temp_entries(tmp.path()), 0);
    assert_eq!(temp_entries(dir.path()), 1);
    // Requests: API, checksums, asset; all with the generic User-Agent.
    let hits = s.hits.lock().clone();
    assert_eq!(hits.len(), 3, "{hits:?}");
    for (_, ua) in hits {
        assert!(ua.starts_with("mvid-app/"), "{ua}");
    }
}

async fn install_fails(s: &Server, why: &str) -> (String, tempfile::TempDir, PathBuf) {
    let (dir, exe) = fake_install();
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut u = Updater::new(Some(options(s, &exe, tmp.path())), tx);
    u.check_now();
    pump(&mut u, &mut rx, settled).await;
    assert_eq!(u.view("").status, UpdateStatus::Available, "{why}");
    u.install().unwrap();
    let (p, _) = pump(&mut u, &mut rx, settled).await;
    assert_eq!(p, None, "{why}");
    let UpdateStatus::Failed(msg) = u.view("").status else {
        panic!("{why}: not failed: {:?}", u.view("").status);
    };
    // Nothing changed, nothing left behind.
    assert!(
        std::fs::read_to_string(&exe).unwrap().contains("1.0.0"),
        "{why}"
    );
    assert_eq!(temp_entries(tmp.path()), 0, "{why}");
    assert_eq!(temp_entries(dir.path()), 1, "{why}");
    drop(tmp);
    (msg, dir, exe)
}

#[tokio::test]
async fn refuses_bad_downloads() {
    let s = server().await;
    let good = tarball(NEW);

    // Checksum of something else.
    publish(&s, &good, Some(b"other bytes"), good.len());
    let (msg, ..) = install_fails(&s, "sha mismatch").await;
    assert!(msg.contains("checksum"), "{msg}");

    // Size differs from what the API announced.
    publish(&s, &good, Some(&good), good.len() + 10);
    let (msg, ..) = install_fails(&s, "size mismatch").await;
    assert!(msg.contains("size") || msg.contains("incomplete"), "{msg}");

    // SHA256SUMS without our file.
    publish(&s, &good, Some(&good), good.len());
    let tag = format!("v{NEW}");
    s.set(
        &format!("/dl/{tag}/SHA256SUMS"),
        ok(format!("{}  something-else\n", "00".repeat(32))),
    );
    let (msg, ..) = install_fails(&s, "no entry").await;
    assert!(msg.contains("no checksum"), "{msg}");

    // The new binary says another version: not installed.
    let liar = tarball("0.9.0");
    publish(&s, &liar, Some(&liar), liar.len());
    let (msg, ..) = install_fails(&s, "wrong binary").await;
    assert!(msg.contains("does not start correctly"), "{msg}");

    // A redirect to a host that is not allowed.
    publish(&s, &good, Some(&good), good.len());
    s.set(
        &format!("/dl/{tag}/{}", tar_name()),
        Route {
            status: 302,
            headers: vec![("Location".into(), "http://evil.example/x".into())],
            body: Vec::new(),
        },
    );
    let (msg, ..) = install_fails(&s, "redirect").await;
    assert!(msg.contains("Refused"), "{msg}");
    assert!(!s.hit_paths().iter().any(|p| p == "/x"));
}

#[tokio::test]
async fn follows_allowed_redirects() {
    let s = server().await;
    let good = tarball(NEW);
    publish(&s, &good, Some(&good), good.len());
    let tag = format!("v{NEW}");
    s.set(
        &format!("/dl/{tag}/{}", tar_name()),
        Route {
            status: 302,
            headers: vec![("Location".into(), format!("{}/cdn/blob", s.base))],
            body: Vec::new(),
        },
    );
    s.set("/cdn/blob", ok(good.clone()));
    let (_dir, exe) = fake_install();
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut u = Updater::new(Some(options(&s, &exe, tmp.path())), tx);
    u.check_now();
    pump(&mut u, &mut rx, settled).await;
    u.install().unwrap();
    let (p, _) = pump(&mut u, &mut rx, settled).await;
    assert!(p.is_some(), "{:?}", u.view("").status);
    assert!(s.hit_paths().contains(&"/cdn/blob".to_string()));
}

#[tokio::test]
async fn check_results() {
    let s = server().await;
    let good = tarball(NEW);
    let (_d, exe) = fake_install();
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut u = Updater::new(Some(options(&s, &exe, tmp.path())), tx);

    // No release published yet (404): up to date.
    u.check_now();
    pump(&mut u, &mut rx, settled).await;
    assert_eq!(u.view("").status, UpdateStatus::UpToDate);

    // Rate limited.
    s.set(
        "/api/latest",
        Route {
            status: 403,
            headers: Vec::new(),
            body: b"{}".to_vec(),
        },
    );
    u.check_now();
    pump(&mut u, &mut rx, settled).await;
    assert!(matches!(&u.view("").status, UpdateStatus::Failed(m) if m.contains("try again later")));

    // Without SHA256SUMS the update is offered as a link only.
    publish(&s, &good, None, good.len());
    u.check_now();
    pump(&mut u, &mut rx, settled).await;
    let a = u.view("").available.unwrap();
    assert!(matches!(a.action, UpdateAction::Link { .. }));
    assert!(u.install().is_err());

    // An older release: up to date.
    let json = r#"{"tag_name": "v0.9.0", "draft": false, "prerelease": false, "assets": []}"#;
    s.set("/api/latest", ok(json));
    u.check_now();
    pump(&mut u, &mut rx, settled).await;
    assert_eq!(u.view("").status, UpdateStatus::UpToDate);
    assert!(u.view("").available.is_none());

    // A JSON bomb larger than 1 MiB is refused.
    s.set("/api/latest", ok(vec![b' '; (1 << 20) + 1]));
    u.check_now();
    pump(&mut u, &mut rx, settled).await;
    assert!(matches!(u.view("").status, UpdateStatus::Failed(_)));
}

// ------------------------------------------------------------ controller

async fn wait_for(app: &CoreHandle, what: &str, f: impl Fn(&core::ViewModel) -> bool) {
    let ok = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if f(&app.shared.vm.lock()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(ok.is_ok(), "timed out waiting for: {what}");
}

fn spawn(updates: Option<UpdateOptions>, share: bool) -> CoreHandle {
    core::spawn(CoreOptions {
        launch: None,
        forwarded: None,
        config: Config {
            ice_servers: Vec::new(),
            ..Default::default()
        },
        config_path: None,
        discovery_dir: None,
        test_pattern: share,
        test_tone: false,
        share_on_start: share,
        log_stats: false,
        headless: false,
        updates,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controller_installs_only_after_confirmation_and_quits() {
    let s = server().await;
    let asset = tarball(NEW);
    publish(&s, &asset, Some(&asset), asset.len());
    let (_dir, exe) = fake_install();
    let tmp = tempfile::tempdir().unwrap();
    let app = spawn(Some(options(&s, &exe, tmp.path())), true);
    wait_for(&app, "sharing", |vm| vm.sharing_screen).await;

    app.cmd.send(UiCommand::CheckForUpdates).unwrap();
    wait_for(&app, "update available", |vm| {
        vm.update.status == UpdateStatus::Available && vm.update.enabled_in_run
    })
    .await;
    // Dismissing hides the banner for this version.
    app.cmd.send(UiCommand::DismissUpdate(NEW.into())).unwrap();
    wait_for(&app, "dismissed", |vm| vm.update.dismissed).await;

    // Sharing: refused without confirmation.
    app.cmd
        .send(UiCommand::InstallUpdate {
            stop_streams: false,
        })
        .unwrap();
    wait_for(&app, "refusal", |vm| {
        vm.messages
            .iter()
            .any(|m| m.contains("Updating restarts mvid"))
    })
    .await;
    assert!(std::fs::read_to_string(&exe).unwrap().contains("1.0.0"));
    assert!(app.shared.post_exit.lock().is_none());

    app.cmd
        .send(UiCommand::InstallUpdate { stop_streams: true })
        .unwrap();
    let CoreHandle { shared, task, .. } = app;
    tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("controller quits after installing")
        .unwrap();
    assert!(shared.quit.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        *shared.post_exit.lock(),
        Some(PostExit::Relaunch {
            path: exe.clone(),
            macos_open: false
        })
    );
    let vm = shared.vm.lock().clone();
    assert_eq!(vm.update.status, UpdateStatus::Restarting);
    assert!(!vm.sharing_screen, "the share was stopped");
    assert!(std::fs::read_to_string(&exe).unwrap().contains(NEW));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controller_without_updater_contacts_nobody() {
    let app = spawn(None, false);
    app.cmd.send(UiCommand::CheckForUpdates).unwrap();
    wait_for(&app, "not available", |vm| {
        matches!(&vm.update.status, UpdateStatus::Failed(m) if m.contains("not available in this run"))
            && !vm.update.enabled_in_run
    })
    .await;
    app.cmd.send(UiCommand::SetAutoUpdate(false)).unwrap();
    wait_for(&app, "setting saved in the view", |vm| {
        !vm.config.auto_update
    })
    .await;
    let _ = app.cmd.send(UiCommand::Quit);
    let _ = tokio::time::timeout(Duration::from_secs(5), app.task).await;
}
