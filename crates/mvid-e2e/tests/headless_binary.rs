//! Test C, binary variant: the built `mvid-app` executable in `--headless`
//! mode (argument parsing, config loading, runtime setup and the periodic
//! "frame stats" log of `main.rs`), two instances, connected over IPC to two
//! simulated Mumble clients running the plugin worker.
//!
//! Needs `target/<profile>/mvid-app`, which `cargo test --workspace` builds
//! (mvid-app's own integration tests need it). When it is missing, e.g. with
//! `cargo test -p mvid-e2e` on a fresh target dir, the test says so and
//! returns without checking anything; run `cargo build -p mvid-app` first.
//! Set `MVID_E2E_REQUIRE_APP_BINARY=1` (CI does) to make a missing binary a
//! test failure instead.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mvid_devserver::{DevServer, DevServerConfig};
use mvid_e2e::init_tracing;
use mvid_e2e::node::{NodeOptions, PluginNode};
use mvid_proto::launch::LaunchTarget;

const STEP: Duration = Duration::from_secs(20);

fn app_binary() -> Option<PathBuf> {
    // The test exe is in target/<profile>/deps/ or, with Cargo's newer
    // build-dir layout, target/<profile>/build/<pkg>/<hash>/out/; the app
    // binary is in target/<profile>/.
    let exe = std::env::current_exe().ok()?;
    let name = format!("mvid-app{}", std::env::consts::EXE_SUFFIX);
    exe.ancestors()
        .skip(1)
        .map(|d| d.join(&name))
        .find(|b| b.is_file())
}

struct App {
    child: Child,
    lines: mpsc::Receiver<String>,
    log: Vec<String>,
}

impl App {
    fn spawn(bin: &PathBuf, config: &PathBuf, target: &LaunchTarget, extra: &[&str]) -> App {
        let mut child = Command::new(bin)
            .arg("--headless")
            .arg("--no-single-instance")
            .arg("--config")
            .arg(config)
            .args(target.to_args())
            .args(extra)
            .env("RUST_LOG", "info,libwebrtc=error,livekit=warn")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn mvid-app");
        let (tx, rx) = mpsc::channel();
        for pipe in [
            Box::new(child.stdout.take().unwrap()) as Box<dyn std::io::Read + Send>,
            Box::new(child.stderr.take().unwrap()),
        ] {
            let tx = tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        return;
                    }
                }
            });
        }
        App {
            child,
            lines: rx,
            log: Vec::new(),
        }
    }

    fn drain(&mut self) {
        while let Ok(l) = self.lines.try_recv() {
            self.log.push(l);
        }
    }

    /// Highest `frames=` count reported for `tile=session <s>` so far.
    fn remote_frames(&mut self, session: u32) -> u64 {
        self.drain();
        let tile = format!("tile=session {session}");
        self.log
            .iter()
            .filter(|l| l.contains("frame stats") && l.contains(&tile))
            .filter_map(|l| {
                l.split_whitespace()
                    .find_map(|w| w.strip_prefix("frames="))
                    .and_then(|n| n.parse().ok())
            })
            .max()
            .unwrap_or(0)
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_binaries_stream_over_p2p() {
    init_tracing();
    let Some(bin) = app_binary() else {
        if std::env::var_os("MVID_E2E_REQUIRE_APP_BINARY").is_some_and(|v| v != "0") {
            panic!(
                "mvid-app binary not built next to this test and MVID_E2E_REQUIRE_APP_BINARY is set \
                 (run `cargo build -p mvid-app` with the same target dir and profile first)"
            );
        }
        eprintln!("SKIPPED: mvid-app binary not built next to this test (cargo build -p mvid-app)");
        return;
    };
    mvid_mumble::tls::install_default_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    // Host candidates only: no STUN server (the default is a public one).
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "ice_servers = []\np2p_consent = true\n").unwrap();

    let server = DevServer::start(DevServerConfig::for_tests())
        .await
        .expect("devserver");
    let alice = PluginNode::start(&server, "alice", NodeOptions::default()).await;
    let bob = PluginNode::start(&server, "bob", NodeOptions::default()).await;
    let a_sess = alice.synced(STEP).await;
    bob.synced(STEP).await;

    let started = Instant::now();
    let mut app_a = App::spawn(&bin, &config, &alice.launch_target(), &["--test-pattern"]);
    let watch = LaunchTarget {
        watch: Some((a_sess, mvid_proto::StreamKind::Screen)),
        ..bob.launch_target()
    };
    let mut app_b = App::spawn(&bin, &config, &watch, &[]);

    // Stats are logged every 5 s.
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut frames = 0;
    while Instant::now() < deadline {
        frames = app_b.remote_frames(a_sess);
        if frames >= 10 {
            break;
        }
        for a in [&mut app_a, &mut app_b] {
            if let Ok(Some(status)) = a.child.try_wait() {
                a.drain();
                panic!("mvid-app exited early with {status}:\n{}", a.log.join("\n"));
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if frames < 10 {
        app_a.drain();
        app_b.drain();
        panic!(
            "bob's headless app reported {frames} frames\n--- alice ---\n{}\n--- bob ---\n{}",
            app_a.log.join("\n"),
            app_b.log.join("\n")
        );
    }
    eprintln!(
        "headless bob reported {frames} frames after {:?}",
        started.elapsed()
    );

    // Mumble exits on alice's side: the plugin tells her app, which exits 0.
    let mut alice = alice;
    assert!(alice.unload_plugin().await);
    let exit_deadline = Instant::now() + STEP;
    let status = loop {
        if let Some(s) = app_a.child.try_wait().unwrap() {
            break s;
        }
        assert!(
            Instant::now() < exit_deadline,
            "alice's app did not exit after Shutdown"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(status.success(), "alice's app exited with {status}");
    // The config file was used as given (not replaced by defaults).
    let cfg = std::fs::read_to_string(&config).unwrap();
    assert!(
        !cfg.contains("stun:"),
        "config rewritten with a STUN server: {cfg}"
    );

    drop(app_b);
    alice.shutdown().await;
    bob.shutdown().await;
    server.shutdown().await;
}
