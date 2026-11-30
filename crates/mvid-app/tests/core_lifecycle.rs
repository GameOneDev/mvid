//! Controller against a scripted fake plugin: send refusals, plugin shutdown,
//! forwarded launch targets, unsolicited replies, the trust prompt queue,
//! discovery files, IPC version mismatch, token refusals, and consent before
//! direct (P2P) connections.

use std::time::Duration;

use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::{Listener, Stream, prelude::*};
use mvid_app::config::Config;
use mvid_app::core::{
    self, CoreHandle, CoreOptions, P2pAnswer, P2pPrompt, PluginStatus, SfuStatus, UiCommand,
};
use mvid_app::ipc::{read_line_limited, socket_name};
use mvid_app::p2p::WatchState;
use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, MAX_LINE, PeerInfo, PluginToApp, TagStatus};
use mvid_proto::ipc::{decode_line, encode_line};
use mvid_proto::launch::LaunchTarget;
use mvid_proto::{RejectReason, Signal, StreamKind};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const ME: u32 = 5;
const PEER: u32 = 6;
const STRANGER: u32 = 77;
const BRIDGE: u32 = 99;
const BRIDGE_HASH: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";

fn init_log() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mvid_app=info".into()),
        )
        .with_test_writer()
        .try_init();
}

fn unique(tag: &str) -> String {
    format!(
        "mvid-life-{tag}-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    )
}

fn listen(name: &str) -> Listener {
    ListenerOptions::new()
        .name(socket_name(name).unwrap())
        .try_overwrite(true)
        .create_tokio()
        .unwrap()
}

fn cfg() -> Config {
    Config {
        ice_servers: Vec::new(),
        p2p_consent: true,
        ..Default::default()
    }
}

fn spawn_app(
    ipc: &str,
    token: &str,
    forwarded: Option<mpsc::UnboundedReceiver<LaunchTarget>>,
    test_pattern: bool,
) -> CoreHandle {
    core::spawn(CoreOptions {
        launch: Some(LaunchTarget {
            ipc: ipc.into(),
            token: token.into(),
            watch: None,
        }),
        forwarded,
        config: cfg(),
        config_path: None,
        discovery_dir: None,
        test_pattern,
        test_tone: false,
        share_on_start: test_pattern,
        log_stats: false,
        headless: false,
        updates: None,
    })
}

/// The plugin's initial messages to a freshly connected app.
fn snapshot_msgs(users: Vec<PeerInfo>) -> Vec<PluginToApp> {
    vec![
        PluginToApp::Welcome {
            ipc_version: IPC_VERSION,
            plugin_version: "fake".into(),
            mumble_pid: None,
        },
        PluginToApp::Server {
            connected: true,
            server_hash: Some("srv".into()),
            local_session: Some(ME),
            local_name: Some("me".into()),
            local_hash: None,
        },
        PluginToApp::Channel {
            channel_id: 1,
            channel_name: "Lobby".into(),
            users,
        },
        PluginToApp::RootTag {
            bridge_hash: None,
            status: TagStatus::Read,
        },
    ]
}

/// Accept a connection the test can close again (unlike [`Conn`]); returns
/// it with the Hello token.
async fn accept_owned(l: &Listener) -> (Stream, String) {
    let stream = tokio::time::timeout(Duration::from_secs(10), l.accept())
        .await
        .expect("no connection")
        .unwrap();
    let token = {
        let mut r = BufReader::new(&stream);
        let mut buf = Vec::new();
        assert!(read_line_limited(&mut r, &mut buf, MAX_LINE).await.unwrap());
        match decode_line::<AppToPlugin>(&buf).unwrap() {
            AppToPlugin::Hello { token, .. } => token,
            m => panic!("expected hello, got {m:?}"),
        }
    };
    (stream, token)
}

/// One accepted app connection, seen from the plugin side.
struct Conn {
    r: BufReader<&'static Stream>,
    w: &'static Stream,
    buf: Vec<u8>,
}

impl Conn {
    /// Accept and read the Hello; returns the connection and the token.
    async fn accept(l: &Listener) -> (Self, String) {
        let stream = tokio::time::timeout(Duration::from_secs(10), l.accept())
            .await
            .expect("no connection")
            .unwrap();
        // Leaked so reader and writer can both borrow it (test only).
        let stream: &'static Stream = Box::leak(Box::new(stream));
        let mut c = Conn {
            r: BufReader::new(stream),
            w: stream,
            buf: Vec::new(),
        };
        match c.next().await {
            AppToPlugin::Hello { token, .. } => (c, token),
            m => panic!("expected hello, got {m:?}"),
        }
    }

    async fn send(&mut self, m: PluginToApp) {
        self.w.write_all(&encode_line(&m)).await.unwrap();
    }

    async fn snapshot(&mut self, users: Vec<PeerInfo>) {
        for m in snapshot_msgs(users) {
            self.send(m).await;
        }
    }

    /// Next message from the app (10 s timeout).
    async fn next(&mut self) -> AppToPlugin {
        self.try_next(Duration::from_secs(10))
            .await
            .expect("timed out waiting for the app")
    }

    async fn try_next(&mut self, d: Duration) -> Option<AppToPlugin> {
        let res = tokio::time::timeout(d, read_line_limited(&mut self.r, &mut self.buf, MAX_LINE))
            .await
            .ok()?;
        assert!(res.unwrap(), "app closed the connection");
        Some(decode_line::<AppToPlugin>(&self.buf).unwrap())
    }

    /// Next `Send` (skipping SetState etc.).
    async fn next_send(&mut self) -> (u64, Vec<u32>, Signal, bool) {
        loop {
            if let AppToPlugin::Send {
                req,
                to,
                signal,
                reliable,
            } = self.next().await
            {
                return (req, to, signal, reliable);
            }
        }
    }

    /// Any `Send` within `d`?
    async fn send_within(&mut self, d: Duration) -> Option<(Vec<u32>, Signal, bool)> {
        let deadline = tokio::time::Instant::now() + d;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.try_next(left).await? {
                AppToPlugin::Send {
                    to,
                    signal,
                    reliable,
                    ..
                } => return Some((to, signal, reliable)),
                _ => continue,
            }
        }
    }
}

fn users() -> Vec<PeerInfo> {
    vec![
        PeerInfo {
            session: ME,
            name: "me".into(),
            is_local: true,
            capable: true,
            app: true,
            ..Default::default()
        },
        PeerInfo {
            session: PEER,
            name: "alice".into(),
            hash: "a".repeat(40),
            capable: true,
            app: true,
            screen: true,
            ..Default::default()
        },
    ]
}

async fn wait_for(app: &CoreHandle, what: &str, f: impl Fn(&core::ViewModel) -> bool) {
    let ok = tokio::time::timeout(Duration::from_secs(10), async {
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

async fn quit(app: CoreHandle) {
    let _ = app.cmd.send(UiCommand::Quit);
    let _ = tokio::time::timeout(Duration::from_secs(5), app.task).await;
}

/// A refused Watch fails the session at once (not after the 45 s timeout)
/// and the reason is shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_rejected_fails_the_watch() {
    init_log();
    let name = unique("rej");
    let l = listen(&name);
    let app = spawn_app(&name, "t", None, false);
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    wait_for(&app, "roster", |vm| vm.users.len() == 2).await;

    app.cmd
        .send(UiCommand::Watch {
            session: PEER,
            kind: StreamKind::Screen,
        })
        .unwrap();
    let (req, to, signal, reliable) = c.next_send().await;
    assert_eq!(to, vec![PEER]);
    assert!(matches!(signal, Signal::Watch { .. }));
    assert!(reliable);
    wait_for(&app, "requesting", |vm| {
        vm.watches.get(&(PEER, StreamKind::Screen)) == Some(&WatchState::Requesting)
    })
    .await;
    c.send(PluginToApp::SendRejected {
        req,
        reason: "not connected".into(),
    })
    .await;
    wait_for(&app, "watch failed", |vm| {
        vm.watches.is_empty() && vm.messages.iter().any(|m| m.contains("not connected"))
    })
    .await;
    quit(app).await;
}

/// Unsolicited replies are unreliable and rate-limited; P2P signals from
/// outside the channel get no answer at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsolicited_replies_are_limited() {
    init_log();
    let name = unique("refl");
    let l = listen(&name);
    let app = spawn_app(&name, "t", None, false);
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    wait_for(&app, "roster", |vm| vm.users.len() == 2).await;

    let offer = |from: u32, sid: u64| PluginToApp::Signal {
        from,
        from_hash: "x".repeat(40),
        from_name: "x".into(),
        signal: Signal::Offer {
            sid,
            kind: StreamKind::Screen,
            sdp: "v=0".into(),
        },
    };
    // Outside the channel: ignored.
    c.send(offer(STRANGER, 1)).await;
    assert!(
        c.send_within(Duration::from_millis(400)).await.is_none(),
        "replied to a non-member"
    );
    // A Watch from outside the channel: WrongChannel, unreliably.
    c.send(PluginToApp::Signal {
        from: STRANGER,
        from_hash: "x".repeat(40),
        from_name: "x".into(),
        signal: Signal::Watch {
            sid: 2,
            kind: StreamKind::Screen,
        },
    })
    .await;
    let (to, sig, reliable) = c
        .send_within(Duration::from_secs(2))
        .await
        .expect("no reject");
    assert_eq!(to, vec![STRANGER]);
    assert_eq!(
        sig,
        Signal::Reject {
            sid: 2,
            reason: RejectReason::WrongChannel
        }
    );
    assert!(!reliable, "unsolicited reply must be unreliable");

    // Member with unknown sessions: one Bye (unreliable), then rate-limited.
    for sid in 10..20 {
        c.send(offer(PEER, sid)).await;
    }
    let (to, sig, reliable) = c.send_within(Duration::from_secs(2)).await.expect("no bye");
    assert_eq!(
        (to, sig, reliable),
        (vec![PEER], Signal::Bye { sid: 10 }, false)
    );
    assert!(
        c.send_within(Duration::from_millis(500)).await.is_none(),
        "replies to one sender must be rate-limited"
    );
    quit(app).await;
}

/// A forwarded launch with a new token reconnects and still performs its
/// watch request on the new connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwarded_new_token_keeps_watch() {
    init_log();
    let name = unique("fwd");
    let l = listen(&name);
    let (fwd_tx, fwd_rx) = mpsc::unbounded_channel();
    let app = spawn_app(&name, "old", Some(fwd_rx), false);
    let (mut c, tok) = Conn::accept(&l).await;
    assert_eq!(tok, "old");
    c.snapshot(users()).await;
    wait_for(&app, "connected", |vm| {
        matches!(vm.plugin, PluginStatus::Connected { .. }) && vm.users.len() == 2
    })
    .await;

    fwd_tx
        .send(LaunchTarget {
            ipc: name.clone(),
            token: "new".into(),
            watch: Some((PEER, StreamKind::Screen)),
        })
        .unwrap();
    let (mut c2, tok) = Conn::accept(&l).await;
    assert_eq!(tok, "new");
    drop(c);
    c2.snapshot(users()).await;
    let (_, to, signal, _) = c2.next_send().await;
    assert_eq!(to, vec![PEER]);
    assert!(
        matches!(
            signal,
            Signal::Watch {
                kind: StreamKind::Screen,
                ..
            }
        ),
        "got {signal:?}"
    );
    quit(app).await;
}

/// Shutdown from the plugin (Mumble exiting): capture stops, the controller
/// ends and tells the window to close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_shutdown_stops_capture_and_quits() {
    init_log();
    let name = unique("shut");
    let l = listen(&name);
    let app = spawn_app(&name, "t", None, true);
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    // Sharing is announced once the test pattern produced a frame.
    loop {
        if let AppToPlugin::SetState { screen: true, .. } = c.next().await {
            break;
        }
    }
    assert!(app.shared.vm.lock().sharing_screen);
    c.send(PluginToApp::Shutdown).await;
    let done = tokio::time::timeout(Duration::from_secs(5), app.task).await;
    assert!(
        done.is_ok(),
        "controller kept running after plugin shutdown"
    );
    assert!(app.shared.quit.load(std::sync::atomic::Ordering::SeqCst));
    let vm = app.shared.vm.lock().clone();
    assert!(!vm.sharing_screen, "capture still running");
    assert_eq!(vm.plugin, PluginStatus::Shutdown);
}

/// Two untrusted bridges: both prompts are shown (one after the other), with
/// the announcing user's name; a refused TokenRequest fails fast.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_prompts_queue_and_token_refusal() {
    init_log();
    let name = unique("tofu");
    let l = listen(&name);
    let app = spawn_app(&name, "t", None, false);
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    let hello = |from: u32, hash: &str, who: &str| PluginToApp::Signal {
        from,
        from_hash: hash.into(),
        from_name: who.into(),
        signal: Signal::BridgeHello {
            v: 1,
            url: "ws://127.0.0.1:9".into(),
        },
    };
    let real = "b".repeat(40);
    c.send(hello(90, &"e".repeat(40), "impostor")).await;
    c.send(hello(91, &real, "bridge-bot")).await;
    wait_for(&app, "first prompt", |vm| vm.tofu.is_some()).await;
    let p1 = app.shared.vm.lock().tofu.clone().unwrap();
    assert_eq!(p1.from_name, "impostor");
    app.cmd
        .send(UiCommand::AnswerTofu {
            prompt: p1,
            trust: false,
        })
        .unwrap();
    wait_for(&app, "second prompt", |vm| {
        vm.tofu
            .as_ref()
            .is_some_and(|p| p.from_name == "bridge-bot")
    })
    .await;
    let p2 = app.shared.vm.lock().tofu.clone().unwrap();
    assert_eq!(p2.bridge_hash, real);
    app.cmd
        .send(UiCommand::AnswerTofu {
            prompt: p2,
            trust: true,
        })
        .unwrap();
    // Trusting it promotes that bridge (not the impostor that spoke last
    // before it) and starts the token flow.
    let (req, to, signal, _) = c.next_send().await;
    assert_eq!(to, vec![91]);
    assert!(matches!(signal, Signal::TokenRequest { .. }));
    assert_eq!(app.shared.vm.lock().mode, "SFU");
    c.send(PluginToApp::SendRejected {
        req,
        reason: "no such user".into(),
    })
    .await;
    // Fails at once (not after ~12 s of retries).
    let t0 = std::time::Instant::now();
    wait_for(
        &app,
        "token failure",
        |vm| matches!(&vm.sfu, SfuStatus::Failed(e) if e.contains("no such user")),
    )
    .await;
    assert!(t0.elapsed() < Duration::from_secs(2));
    quit(app).await;
}

/// A private discovery directory with plugin-style files.
fn discovery_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    d
}

fn write_discovery(dir: &std::path::Path, ipc: &str, token: &str, age: Duration) {
    let path = dir.join(format!("{ipc}.url"));
    let url = LaunchTarget {
        ipc: ipc.into(),
        token: token.into(),
        watch: None,
    }
    .to_url();
    std::fs::write(&path, format!("{url}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let f = std::fs::File::options().write(true).open(&path).unwrap();
    f.set_modified(std::time::SystemTime::now() - age).unwrap();
}

/// Started without a launch target: the app finds the plugin through the
/// discovery directory. A newer stale file (socket gone) does not block the
/// working one; when the plugin goes away the app waits for Mumble and picks
/// up the next file (new token).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_skips_stale_file_and_waits_for_mumble() {
    init_log();
    let dir = discovery_dir();
    let name = unique("disc");
    let l = listen(&name);
    write_discovery(dir.path(), &unique("stale"), "stale", Duration::ZERO);
    write_discovery(dir.path(), &name, "good", Duration::from_secs(60));
    let app = core::spawn(CoreOptions {
        launch: None,
        forwarded: None,
        config: cfg(),
        config_path: None,
        discovery_dir: Some(dir.path().to_path_buf()),
        test_pattern: false,
        test_tone: false,
        share_on_start: false,
        log_stats: false,
        headless: false,
        updates: None,
    });
    let (stream, tok) = accept_owned(&l).await;
    assert_eq!(tok, "good");
    for m in snapshot_msgs(users()) {
        (&stream).write_all(&encode_line(&m)).await.unwrap();
    }
    wait_for(&app, "connected", |vm| {
        matches!(vm.plugin, PluginStatus::Connected { .. }) && vm.users.len() == 2
    })
    .await;

    // The plugin is disabled (no Shutdown): it removes its file and closes
    // the socket.
    std::fs::remove_file(dir.path().join(format!("{name}.url"))).unwrap();
    drop(stream);
    wait_for(&app, "waiting for Mumble", |vm| {
        vm.plugin == PluginStatus::Waiting
    })
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(500), l.accept())
            .await
            .is_err(),
        "reconnected without a discovery file"
    );
    // Mumble comes back with a new token.
    write_discovery(dir.path(), &name, "good3", Duration::ZERO);
    let (mut c, tok) = Conn::accept(&l).await;
    assert_eq!(tok, "good3");
    c.snapshot(users()).await;
    wait_for(&app, "connected to the new plugin", |vm| {
        matches!(vm.plugin, PluginStatus::Connected { .. })
    })
    .await;
    quit(app).await;
}

/// No discovery file at all: the app says it is waiting for Mumble (not
/// "not configured").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_empty_dir_waits() {
    init_log();
    let dir = discovery_dir();
    let app = core::spawn(CoreOptions {
        launch: None,
        forwarded: None,
        config: cfg(),
        config_path: None,
        discovery_dir: Some(dir.path().join("not-yet")),
        test_pattern: false,
        test_tone: false,
        share_on_start: false,
        log_stats: false,
        headless: false,
        updates: None,
    });
    wait_for(&app, "waiting", |vm| vm.plugin == PluginStatus::Waiting).await;
    quit(app).await;
}

/// A plugin with another IPC version: the app disconnects, shows the
/// mismatch for good and does not reconnect, until a launch target with
/// another token arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipc_version_mismatch_stops_reconnecting() {
    init_log();
    let name = unique("ver");
    let l = listen(&name);
    let (fwd_tx, fwd_rx) = mpsc::unbounded_channel();
    let app = spawn_app(&name, "t", Some(fwd_rx), false);
    let (mut c, _) = Conn::accept(&l).await;
    c.send(PluginToApp::Welcome {
        ipc_version: IPC_VERSION + 1,
        plugin_version: "future".into(),
        mumble_pid: None,
    })
    .await;
    let want = PluginStatus::VersionMismatch {
        plugin: IPC_VERSION + 1,
        app: IPC_VERSION,
    };
    wait_for(&app, "mismatch", |vm| vm.plugin == want).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), l.accept())
            .await
            .is_err(),
        "reconnected to a plugin with another IPC version"
    );
    // The same target again (e.g. a forwarded URL): still ignored.
    fwd_tx
        .send(LaunchTarget {
            ipc: name.clone(),
            token: "t".into(),
            watch: None,
        })
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(800), l.accept())
            .await
            .is_err()
    );
    {
        let vm = app.shared.vm.lock();
        assert_eq!(vm.plugin, want);
        assert!(vm.messages.iter().any(|m| m.contains("update both")));
    }
    // A new token (updated plugin, Mumble restarted): connect again.
    fwd_tx
        .send(LaunchTarget {
            ipc: name.clone(),
            token: "t2".into(),
            watch: None,
        })
        .unwrap();
    let (mut c2, tok) = Conn::accept(&l).await;
    assert_eq!(tok, "t2");
    c2.snapshot(users()).await;
    wait_for(&app, "connected", |vm| {
        matches!(vm.plugin, PluginStatus::Connected { .. })
    })
    .await;
    quit(app).await;
}

/// `rate_limited` keeps SFU mode and asks again after a delay (no resend
/// storm); `cert_required` falls back to P2P with a clear message and is not
/// retried when the bridge announces itself again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_busy_retries_and_cert_required_falls_back() {
    init_log();
    let name = unique("tokerr");
    let l = listen(&name);
    let app = spawn_app(&name, "t", None, false);
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    c.send(PluginToApp::RootTag {
        bridge_hash: Some(BRIDGE_HASH.into()),
        status: TagStatus::Read,
    })
    .await;
    let hello = PluginToApp::Signal {
        from: BRIDGE,
        from_hash: BRIDGE_HASH.into(),
        from_name: "bridge".into(),
        signal: Signal::BridgeHello {
            v: 1,
            url: "ws://127.0.0.1:9".into(),
        },
    };
    let token_error = |req: u32, reason: &str| PluginToApp::Signal {
        from: BRIDGE,
        from_hash: BRIDGE_HASH.into(),
        from_name: "bridge".into(),
        signal: Signal::TokenError {
            req,
            reason: reason.into(),
        },
    };
    c.send(hello.clone()).await;
    let (_, to, signal, _) = c.next_send().await;
    assert_eq!(to, vec![BRIDGE]);
    let Signal::TokenRequest { req, .. } = signal else {
        panic!("expected a token request, got {signal:?}");
    };

    c.send(token_error(req, "rate_limited")).await;
    let t0 = std::time::Instant::now();
    wait_for(&app, "busy notice", |vm| {
        vm.sfu == SfuStatus::Connecting && vm.messages.iter().any(|m| m.contains("busy"))
    })
    .await;
    assert_eq!(app.shared.vm.lock().mode, "SFU");
    // Nothing for a while (the 3 s resend timer is gone), then a new request
    // after the 5 s backoff.
    let (_, to, signal, _) = c.next_send().await;
    assert!(
        t0.elapsed() >= Duration::from_millis(4500),
        "asked again after {:?}",
        t0.elapsed()
    );
    assert_eq!(to, vec![BRIDGE]);
    let Signal::TokenRequest { req: req2, .. } = signal else {
        panic!("expected a token request, got {signal:?}");
    };
    assert_eq!(app.shared.vm.lock().mode, "SFU");

    c.send(token_error(req2, "cert_required")).await;
    wait_for(&app, "certificate notice and P2P", |vm| {
        vm.mode == "P2P" && vm.messages.iter().any(|m| m.contains("Mumble certificate"))
    })
    .await;
    // The bridge announcing itself again must not restart the token flow.
    c.send(hello).await;
    assert!(
        c.send_within(Duration::from_millis(1500)).await.is_none(),
        "token request retried although a certificate is required"
    );
    assert_eq!(app.shared.vm.lock().mode, "P2P");
    quit(app).await;
}

// ------------------------------------------------------------ P2P consent

/// Options for an app without consent for direct connections. The test
/// pattern is available but only shared on `StartScreen`.
fn no_consent_opts(ipc: &str, watch: Option<(u32, StreamKind)>) -> CoreOptions {
    CoreOptions {
        launch: Some(LaunchTarget {
            ipc: ipc.into(),
            token: "t".into(),
            watch,
        }),
        forwarded: None,
        config: Config {
            p2p_consent: false,
            ..cfg()
        },
        config_path: None,
        discovery_dir: None,
        test_pattern: true,
        test_tone: false,
        share_on_start: false,
        log_stats: false,
        headless: false,
        updates: None,
    }
}

fn watch_from(from: u32, sid: u64) -> PluginToApp {
    PluginToApp::Signal {
        from,
        from_hash: "a".repeat(40),
        from_name: "alice".into(),
        signal: Signal::Watch {
            sid,
            kind: StreamKind::Screen,
        },
    }
}

fn prompt(app: &CoreHandle) -> Option<P2pPrompt> {
    app.shared.vm.lock().p2p_prompt.clone()
}

/// Start the test pattern and wait until it is announced (skips nothing
/// but SetState: fails if a Send comes first).
async fn start_sharing(app: &CoreHandle, c: &mut Conn) {
    app.cmd.send(UiCommand::StartScreen).unwrap();
    loop {
        match c.next().await {
            AppToPlugin::SetState { screen: true, .. } => break,
            AppToPlugin::Send { signal, .. } => panic!("unexpected send {signal:?}"),
            _ => {}
        }
    }
}

/// Sharer without consent: starting to share in P2P mode asks first; an
/// incoming Watch is held (no Offer, which would carry our addresses) and
/// named in the prompt; "Connect this time" serves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incoming_watch_held_until_consent() {
    init_log();
    let name = unique("held");
    let l = listen(&name);
    let app = core::spawn(no_consent_opts(&name, None));
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    wait_for(&app, "roster", |vm| vm.users.len() == 2).await;
    start_sharing(&app, &mut c).await;
    wait_for(&app, "sharing prompt", |vm| {
        vm.p2p_prompt.as_ref().is_some_and(|p| p.sharing)
    })
    .await;

    c.send(watch_from(PEER, 41)).await;
    wait_for(&app, "viewer named in the prompt", |vm| {
        vm.p2p_prompt
            .as_ref()
            .is_some_and(|p| p.viewers == vec![(PEER, StreamKind::Screen)])
    })
    .await;
    assert!(
        c.send_within(Duration::from_millis(1500)).await.is_none(),
        "sent something to the viewer before consent"
    );
    assert_eq!(app.shared.vm.lock().viewers, 0);

    app.cmd.send(UiCommand::AnswerP2p(P2pAnswer::Once)).unwrap();
    let (_, to, signal, _) = c.next_send().await;
    assert_eq!(to, vec![PEER]);
    assert!(
        matches!(
            signal,
            Signal::Offer {
                sid: 41,
                kind: StreamKind::Screen,
                ..
            }
        ),
        "got {signal:?}"
    );
    assert_eq!(prompt(&app), None);
    // Allowed for the rest of the run: the next viewer is served at once.
    c.send(watch_from(PEER, 42)).await;
    let (_, _, signal, _) = c.next_send().await;
    assert!(
        matches!(signal, Signal::Offer { sid: 42, .. }),
        "got {signal:?}"
    );
    assert_eq!(prompt(&app), None);
    quit(app).await;
}

/// "Cancel" rejects the held Watch; nothing with an address is sent. The
/// same viewer asking again is turned away without reopening the prompt
/// (for a while); someone else is still asked about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declined_watch_is_rejected() {
    init_log();
    let name = unique("decl");
    let l = listen(&name);
    let app = core::spawn(no_consent_opts(&name, None));
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    wait_for(&app, "roster", |vm| vm.users.len() == 2).await;
    start_sharing(&app, &mut c).await;
    c.send(watch_from(PEER, 51)).await;
    wait_for(&app, "held", |vm| {
        vm.p2p_prompt
            .as_ref()
            .is_some_and(|p| !p.viewers.is_empty())
    })
    .await;
    app.cmd
        .send(UiCommand::AnswerP2p(P2pAnswer::Cancel))
        .unwrap();
    let (to, signal, reliable) = c
        .send_within(Duration::from_secs(3))
        .await
        .expect("no reject");
    assert_eq!(to, vec![PEER]);
    assert_eq!(
        signal,
        Signal::Reject {
            sid: 51,
            reason: RejectReason::Other
        }
    );
    assert!(!reliable);
    wait_for(&app, "prompt closed", |vm| {
        vm.p2p_prompt.is_none() && vm.messages.iter().any(|m| m.contains("Turned away alice"))
    })
    .await;
    // Rate limiter: one reply per sender per 2 s.
    tokio::time::sleep(Duration::from_millis(2100)).await;
    c.send(watch_from(PEER, 52)).await;
    let (to, signal, _) = c
        .send_within(Duration::from_secs(3))
        .await
        .expect("no reject for the repeated request");
    assert_eq!(to, vec![PEER]);
    assert_eq!(
        signal,
        Signal::Reject {
            sid: 52,
            reason: RejectReason::Other
        }
    );
    assert_eq!(prompt(&app), None, "a declined viewer reopened the prompt");

    let mut members = users();
    members.push(PeerInfo {
        session: 8,
        name: "bob".into(),
        hash: "b".repeat(40),
        capable: true,
        app: true,
        ..Default::default()
    });
    c.send(PluginToApp::Channel {
        channel_id: 1,
        channel_name: "Lobby".into(),
        users: members,
    })
    .await;
    wait_for(&app, "bob", |vm| vm.users.len() == 3).await;
    c.send(watch_from(8, 53)).await;
    wait_for(&app, "bob asked about", |vm| {
        vm.p2p_prompt
            .as_ref()
            .is_some_and(|p| p.viewers == vec![(8, StreamKind::Screen)])
    })
    .await;
    assert!(c.send_within(Duration::from_millis(800)).await.is_none());
    quit(app).await;
}

/// Rejects ending held requests are not dropped by the reply rate limiter
/// (burst of 4): every held viewer hears back on Cancel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_held_viewer_gets_a_reject() {
    init_log();
    let name = unique("many");
    let l = listen(&name);
    let app = core::spawn(no_consent_opts(&name, None));
    let (mut c, _) = Conn::accept(&l).await;
    let viewers: Vec<u32> = (10..16).collect();
    let mut members = users();
    for &v in &viewers {
        members.push(PeerInfo {
            session: v,
            name: format!("viewer{v}"),
            hash: format!("{v:0>40}"),
            capable: true,
            app: true,
            ..Default::default()
        });
    }
    c.snapshot(members).await;
    wait_for(&app, "roster", |vm| vm.users.len() == 8).await;
    start_sharing(&app, &mut c).await;
    for &v in &viewers {
        c.send(watch_from(v, u64::from(v) * 100)).await;
    }
    wait_for(&app, "all held", |vm| {
        vm.p2p_prompt
            .as_ref()
            .is_some_and(|p| p.viewers.len() == viewers.len())
    })
    .await;
    app.cmd
        .send(UiCommand::AnswerP2p(P2pAnswer::Cancel))
        .unwrap();
    let mut rejected = Vec::new();
    while rejected.len() < viewers.len() {
        let Some((to, signal, reliable)) = c.send_within(Duration::from_secs(3)).await else {
            break;
        };
        assert!(!reliable);
        assert!(
            matches!(signal, Signal::Reject { sid, .. } if sid == u64::from(to[0]) * 100),
            "got {signal:?}"
        );
        rejected.push(to[0]);
    }
    rejected.sort_unstable();
    assert_eq!(rejected, viewers, "some held viewers got no reject");
    quit(app).await;
}

/// Sharing that starts before the plugin connects (`--share-screen`) is
/// asked about once the server connection is up in P2P mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn share_on_start_asks_once_connected() {
    init_log();
    let name = unique("sos");
    let l = listen(&name);
    let mut opts = no_consent_opts(&name, None);
    opts.share_on_start = true;
    let app = core::spawn(opts);
    let (mut c, _) = Conn::accept(&l).await;
    // Let the test pattern go live before the plugin says anything.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(prompt(&app), None);
    c.snapshot(users()).await;
    wait_for(&app, "sharing prompt", |vm| {
        vm.sharing_screen && vm.p2p_prompt.as_ref().is_some_and(|p| p.sharing)
    })
    .await;
    c.send(watch_from(PEER, 81)).await;
    wait_for(&app, "viewer held", |vm| {
        vm.p2p_prompt
            .as_ref()
            .is_some_and(|p| p.viewers == vec![(PEER, StreamKind::Screen)])
    })
    .await;
    assert!(c.send_within(Duration::from_millis(800)).await.is_none());
    quit(app).await;
}

/// Viewer without consent: clicking Watch asks first and sends nothing;
/// "Always allow" sends the Watch and saves the choice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_watch_waits_for_consent() {
    init_log();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let name = unique("vw");
    let l = listen(&name);
    let mut opts = no_consent_opts(&name, None);
    opts.config_path = Some(path.clone());
    let app = core::spawn(opts);
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    wait_for(&app, "roster", |vm| vm.users.len() == 2).await;
    assert_eq!(prompt(&app), None, "nothing to ask yet");

    let watch = UiCommand::Watch {
        session: PEER,
        kind: StreamKind::Screen,
    };
    app.cmd.send(watch.clone()).unwrap();
    wait_for(&app, "watch prompt", |vm| {
        vm.p2p_prompt
            .as_ref()
            .is_some_and(|p| p.watch == vec![(PEER, StreamKind::Screen)] && !p.sharing)
    })
    .await;
    assert!(c.send_within(Duration::from_millis(800)).await.is_none());
    // Stop withdraws it; Watch again asks again.
    app.cmd
        .send(UiCommand::Unwatch {
            session: PEER,
            kind: StreamKind::Screen,
        })
        .unwrap();
    wait_for(&app, "prompt gone", |vm| vm.p2p_prompt.is_none()).await;
    app.cmd.send(watch).unwrap();
    wait_for(&app, "watch prompt again", |vm| vm.p2p_prompt.is_some()).await;

    app.cmd
        .send(UiCommand::AnswerP2p(P2pAnswer::Always))
        .unwrap();
    let (_, to, signal, _) = c.next_send().await;
    assert_eq!(to, vec![PEER]);
    assert!(matches!(signal, Signal::Watch { .. }), "got {signal:?}");
    assert_eq!(prompt(&app), None);
    let saved = Config::load_or_create(&path).unwrap();
    assert!(saved.p2p_consent, "Always allow not saved");
    quit(app).await;
}

/// A `--watch` launch target and a forwarded URL wait for consent too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_and_forwarded_watch_wait_for_consent() {
    init_log();
    let name = unique("lw");
    let l = listen(&name);
    let (fwd_tx, fwd_rx) = mpsc::unbounded_channel();
    let mut opts = no_consent_opts(&name, Some((PEER, StreamKind::Screen)));
    opts.forwarded = Some(fwd_rx);
    let app = core::spawn(opts);
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    wait_for(&app, "launch watch prompt", |vm| {
        vm.p2p_prompt
            .as_ref()
            .is_some_and(|p| p.watch == vec![(PEER, StreamKind::Screen)])
    })
    .await;
    assert!(c.send_within(Duration::from_millis(800)).await.is_none());
    app.cmd
        .send(UiCommand::AnswerP2p(P2pAnswer::Cancel))
        .unwrap();
    wait_for(&app, "cancelled", |vm| {
        vm.p2p_prompt.is_none() && vm.messages.iter().any(|m| m.contains("Not watching alice"))
    })
    .await;
    assert!(c.send_within(Duration::from_millis(500)).await.is_none());

    fwd_tx
        .send(LaunchTarget {
            ipc: name.clone(),
            token: "t".into(),
            watch: Some((PEER, StreamKind::Screen)),
        })
        .unwrap();
    wait_for(&app, "forwarded watch prompt", |vm| vm.p2p_prompt.is_some()).await;
    assert!(c.send_within(Duration::from_millis(500)).await.is_none());
    app.cmd.send(UiCommand::AnswerP2p(P2pAnswer::Once)).unwrap();
    let (_, to, signal, _) = c.next_send().await;
    assert_eq!(to, vec![PEER]);
    assert!(matches!(signal, Signal::Watch { .. }), "got {signal:?}");
    quit(app).await;
}

/// Headless without consent: no prompt, no hang; direct connections are
/// refused with a message / Reject.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_refuses_direct_connections() {
    init_log();
    let name = unique("hl");
    let l = listen(&name);
    let mut opts = no_consent_opts(&name, Some((PEER, StreamKind::Screen)));
    opts.headless = true;
    let app = core::spawn(opts);
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    wait_for(&app, "launch watch refused", |vm| {
        vm.messages.iter().any(|m| m.contains("not allowed"))
    })
    .await;
    start_sharing(&app, &mut c).await;
    c.send(watch_from(PEER, 61)).await;
    let (to, signal, _) = c
        .send_within(Duration::from_secs(3))
        .await
        .expect("no reject");
    assert_eq!(to, vec![PEER]);
    assert_eq!(
        signal,
        Signal::Reject {
            sid: 61,
            reason: RejectReason::Other
        }
    );
    assert_eq!(prompt(&app), None);
    quit(app).await;
}

/// With a trusted bridge nothing is asked; when the bridge refuses and the
/// app falls back to P2P while sharing, it asks instead of serving viewers
/// directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_fallback_while_sharing_asks() {
    init_log();
    let name = unique("fb");
    let l = listen(&name);
    let app = core::spawn(no_consent_opts(&name, None));
    let (mut c, _) = Conn::accept(&l).await;
    c.snapshot(users()).await;
    c.send(PluginToApp::RootTag {
        bridge_hash: Some(BRIDGE_HASH.into()),
        status: TagStatus::Read,
    })
    .await;
    c.send(PluginToApp::Signal {
        from: BRIDGE,
        from_hash: BRIDGE_HASH.into(),
        from_name: "bridge".into(),
        signal: Signal::BridgeHello {
            v: 1,
            url: "ws://127.0.0.1:9".into(),
        },
    })
    .await;
    let (_, to, signal, _) = c.next_send().await;
    assert_eq!(to, vec![BRIDGE]);
    let Signal::TokenRequest { req, .. } = signal else {
        panic!("expected a token request, got {signal:?}");
    };
    assert_eq!(app.shared.vm.lock().mode, "SFU");
    start_sharing(&app, &mut c).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(prompt(&app), None, "asked although a bridge is used");

    c.send(PluginToApp::Signal {
        from: BRIDGE,
        from_hash: BRIDGE_HASH.into(),
        from_name: "bridge".into(),
        signal: Signal::TokenError {
            req,
            reason: "denied".into(),
        },
    })
    .await;
    wait_for(&app, "fallback prompt", |vm| {
        vm.mode == "P2P" && vm.p2p_prompt.as_ref().is_some_and(|p| p.sharing)
    })
    .await;
    c.send(watch_from(PEER, 71)).await;
    wait_for(&app, "viewer held", |vm| {
        vm.p2p_prompt
            .as_ref()
            .is_some_and(|p| p.viewers == vec![(PEER, StreamKind::Screen)])
    })
    .await;
    assert!(
        c.send_within(Duration::from_millis(1000)).await.is_none(),
        "P2P started silently after the fallback"
    );
    quit(app).await;
}
