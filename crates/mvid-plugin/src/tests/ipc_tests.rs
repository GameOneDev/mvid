//! Worker + IPC over a real local socket, with a mock Mumble API.

#![allow(deprecated)] // interprocess `split`, see ipc.rs

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::tokio::prelude::*;
use interprocess::local_socket::tokio::{RecvHalf, SendHalf, Stream};
use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, PluginToApp, decode_line, encode_line};
use mvid_proto::{Caps, Signal, StreamKind};
use tokio::io::{AsyncWriteExt, BufReader};

use super::{BOB_HASH, fast_core_config};
use crate::callbacks::Callbacks;
use crate::ipc::read_line;
use crate::mock::MockApi;
use crate::worker::{Worker, WorkerConfig};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn unique_user() -> String {
    format!(
        "t{}x{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

fn worker_cfg(user: &str) -> WorkerConfig {
    WorkerConfig {
        core: fast_core_config(42),
        socket_user: user.into(),
        auth_timeout: Duration::from_secs(5),
        ..WorkerConfig::default()
    }
}

struct Client {
    reader: BufReader<RecvHalf>,
    writer: SendHalf,
    buf: Vec<u8>,
}

impl Client {
    async fn connect(name: &str) -> Client {
        let ns = name.to_ns_name::<GenericNamespaced>().unwrap();
        let s = Stream::connect(ns).await.expect("connect");
        let (r, w) = s.split();
        Client {
            reader: BufReader::new(r),
            writer: w,
            buf: Vec::new(),
        }
    }

    async fn send(&mut self, msg: &AppToPlugin) {
        self.writer.write_all(&encode_line(msg)).await.unwrap();
    }

    /// Next message, or `None` on EOF / timeout.
    async fn recv(&mut self) -> Option<PluginToApp> {
        match tokio::time::timeout(
            Duration::from_secs(3),
            read_line(&mut self.reader, &mut self.buf),
        )
        .await
        {
            Ok(Ok(true)) => Some(decode_line(&self.buf).expect("valid line")),
            _ => None,
        }
    }

    /// Drain until EOF. Returns false if the connection stays open for 3 s.
    async fn closed(&mut self) -> bool {
        loop {
            match tokio::time::timeout(
                Duration::from_secs(3),
                read_line(&mut self.reader, &mut self.buf),
            )
            .await
            {
                Ok(Ok(true)) => continue,
                Ok(Ok(false)) | Ok(Err(_)) => return true,
                Err(_) => return false,
            }
        }
    }

    async fn recv_until(&mut self, f: impl Fn(&PluginToApp) -> bool) -> PluginToApp {
        loop {
            let m = self.recv().await.expect("message before EOF/timeout");
            if f(&m) {
                return m;
            }
        }
    }
}

fn hello(token: &str) -> AppToPlugin {
    AppToPlugin::Hello {
        ipc_version: IPC_VERSION,
        token: token.into(),
        app_version: "test".into(),
        caps: Caps {
            p2p: true,
            sfu: true,
            codecs: vec!["vp8".into()],
        },
    }
}

async fn wait_for_sent(api: &MockApi, data_id: &str) -> Vec<crate::mock::SentData> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let sent = api.state().sent.clone();
        let hits: Vec<_> = sent.into_iter().filter(|s| s.data_id == data_id).collect();
        if !hits.is_empty() || Instant::now() > deadline {
            return hits;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn ipc_auth_snapshot_send_and_shutdown() {
    let user = unique_user();
    let api = MockApi::new(1, "alice");
    api.add_user(2, "bob", BOB_HASH, 0);
    let mut worker = Worker::spawn(api.clone(), worker_cfg(&user)).unwrap();
    let target = worker.launch_target().expect("socket bound").clone();
    assert_eq!(target.ipc, mvid_proto::launch::ipc_socket_name(&user, 0));
    assert_eq!(target.token.len(), 32);

    // Wrong token: dropped without a reply.
    let mut bad = Client::connect(&target.ipc).await;
    bad.send(&hello("0123456789abcdef0123456789abcdef")).await;
    assert!(bad.closed().await, "connection closed on bad token");

    // Garbage first line: dropped as well.
    let mut junk = Client::connect(&target.ipc).await;
    junk.writer
        .write_all(b"{\"type\":\"refresh\"}\n")
        .await
        .unwrap();
    assert!(junk.closed().await);

    // Right token: Welcome + snapshot (not connected yet).
    let mut app = Client::connect(&target.ipc).await;
    app.send(&hello(&target.token)).await;
    assert!(matches!(
        app.recv().await,
        Some(PluginToApp::Welcome {
            ipc_version: IPC_VERSION,
            ..
        })
    ));
    assert!(matches!(
        app.recv().await,
        Some(PluginToApp::Server {
            connected: false,
            ..
        })
    ));
    assert!(matches!(
        app.recv().await,
        Some(PluginToApp::Channel { .. })
    ));
    assert!(matches!(
        app.recv().await,
        Some(PluginToApp::RootTag { .. })
    ));

    // Mumble syncs: the callback (main thread) gathers state for the worker.
    let cb = Callbacks::new(api.clone(), worker.input_sender());
    cb.on_server_synchronized(api.conn());
    let m = app
        .recv_until(|m| matches!(m, PluginToApp::Channel { users, .. } if users.len() == 2))
        .await;
    let PluginToApp::Channel { users, .. } = m else {
        unreachable!()
    };
    assert!(users[0].is_local && users[0].app);
    assert_eq!(users[1].hash, BOB_HASH);
    let hellos = wait_for_sent(&api, "mvid/hello").await;
    assert_eq!(hellos.len(), 1);
    assert_eq!(hellos[0].receivers, vec![2]);
    assert!(
        api.logs().iter().any(|l| l.contains("sharing is ready")),
        "ready line posted: {:?}",
        api.logs()
    );

    // App sends a signal: queued, and the mock API receives sendData.
    app.send(&AppToPlugin::Send {
        req: 77,
        to: vec![2],
        signal: Signal::Watch {
            sid: 1,
            kind: StreamKind::Screen,
        },
        reliable: true,
    })
    .await;
    let q = app
        .recv_until(|m| matches!(m, PluginToApp::Queued { .. }))
        .await;
    assert!(matches!(q, PluginToApp::Queued { req: 77, .. }));
    let sig = wait_for_sent(&api, "mvid/sig").await;
    assert_eq!(sig.len(), 1);
    assert_eq!(sig[0].receivers, vec![2]);

    // A second authenticated app replaces the first.
    let mut app2 = Client::connect(&target.ipc).await;
    app2.send(&hello(&target.token)).await;
    assert!(matches!(
        app2.recv().await,
        Some(PluginToApp::Welcome { .. })
    ));
    assert!(app.closed().await, "old connection closed");

    // Shutdown is prompt, tells the app, and removes the socket.
    let t = Instant::now();
    assert!(worker.shutdown(Duration::from_secs(1)));
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    let last = app2
        .recv_until(|m| matches!(m, PluginToApp::Shutdown))
        .await;
    assert_eq!(last, PluginToApp::Shutdown);
    assert!(app2.closed().await);
    #[cfg(target_os = "macos")]
    assert!(!std::path::Path::new("/tmp").join(&target.ipc).exists());
    assert!(
        Stream::connect(
            target
                .ipc
                .as_str()
                .to_ns_name::<GenericNamespaced>()
                .unwrap()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn replaced_connection_is_closed() {
    let user = unique_user();
    let api = MockApi::new(1, "alice");
    let mut worker = Worker::spawn(api, worker_cfg(&user)).unwrap();
    let target = worker.launch_target().unwrap().clone();
    let mut a = Client::connect(&target.ipc).await;
    a.send(&hello(&target.token)).await;
    for _ in 0..4 {
        assert!(a.recv().await.is_some());
    }
    let mut b = Client::connect(&target.ipc).await;
    b.send(&hello(&target.token)).await;
    assert!(matches!(b.recv().await, Some(PluginToApp::Welcome { .. })));
    assert!(a.closed().await, "first app connection closed");
    assert!(worker.shutdown(Duration::from_secs(1)));
}

#[tokio::test]
async fn auth_timeout_drops_silent_client() {
    let user = unique_user();
    let mut cfg = worker_cfg(&user);
    cfg.auth_timeout = Duration::from_millis(200);
    let mut worker = Worker::spawn(MockApi::new(1, "alice"), cfg).unwrap();
    let target = worker.launch_target().unwrap().clone();
    let mut c = Client::connect(&target.ipc).await;
    let t = Instant::now();
    assert!(c.closed().await);
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(worker.shutdown(Duration::from_secs(1)));
}

#[test]
fn shutdown_is_fast_and_name_is_reusable() {
    let user = unique_user();
    for _ in 0..2 {
        let mut w = Worker::spawn(MockApi::new(1, "alice"), worker_cfg(&user)).unwrap();
        assert_eq!(
            w.launch_target().unwrap().ipc,
            mvid_proto::launch::ipc_socket_name(&user, 0)
        );
        let t = Instant::now();
        assert!(w.shutdown(Duration::from_secs(1)));
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
    }
}

#[test]
fn second_instance_uses_next_name() {
    let user = unique_user();
    let mut w0 = Worker::spawn(MockApi::new(1, "alice"), worker_cfg(&user)).unwrap();
    let mut w1 = Worker::spawn(MockApi::new(1, "alice"), worker_cfg(&user)).unwrap();
    assert_eq!(
        w0.launch_target().unwrap().ipc,
        mvid_proto::launch::ipc_socket_name(&user, 0)
    );
    assert_eq!(
        w1.launch_target().unwrap().ipc,
        mvid_proto::launch::ipc_socket_name(&user, 1)
    );
    assert_ne!(
        w0.launch_target().unwrap().token,
        w1.launch_target().unwrap().token
    );
    assert!(w1.shutdown(Duration::from_secs(1)));
    assert!(w0.shutdown(Duration::from_secs(1)));
}

#[cfg(target_os = "macos")]
#[test]
fn stale_socket_file_is_reclaimed() {
    let user = unique_user();
    let name = mvid_proto::launch::ipc_socket_name(&user, 0);
    let path = std::path::Path::new("/tmp").join(&name);
    std::fs::write(&path, b"stale").unwrap();
    let mut w = Worker::spawn(MockApi::new(1, "alice"), worker_cfg(&user)).unwrap();
    assert_eq!(w.launch_target().unwrap().ipc, name);
    assert!(w.shutdown(Duration::from_secs(1)));
    assert!(!path.exists());
}

#[tokio::test]
async fn version_mismatch_gets_welcome_then_close() {
    let user = unique_user();
    let mut worker = Worker::spawn(MockApi::new(1, "alice"), worker_cfg(&user)).unwrap();
    let target = worker.launch_target().unwrap().clone();
    let mut c = Client::connect(&target.ipc).await;
    c.send(&AppToPlugin::Hello {
        ipc_version: IPC_VERSION + 1,
        token: target.token.clone(),
        app_version: "future".into(),
        caps: Caps::default(),
    })
    .await;
    assert!(matches!(
        c.recv().await,
        Some(PluginToApp::Welcome {
            ipc_version: IPC_VERSION,
            ..
        })
    ));
    assert!(c.closed().await);
    // A wrong token with a wrong version learns nothing.
    let mut bad = Client::connect(&target.ipc).await;
    bad.send(&AppToPlugin::Hello {
        ipc_version: IPC_VERSION + 1,
        token: "nope".into(),
        app_version: "x".into(),
        caps: Caps::default(),
    })
    .await;
    assert!(bad.recv().await.is_none());
    assert!(worker.shutdown(Duration::from_secs(1)));
}

#[tokio::test]
async fn replaced_app_is_told_before_close() {
    let user = unique_user();
    let mut worker = Worker::spawn(MockApi::new(1, "alice"), worker_cfg(&user)).unwrap();
    let target = worker.launch_target().unwrap().clone();
    let mut a = Client::connect(&target.ipc).await;
    a.send(&hello(&target.token)).await;
    for _ in 0..4 {
        assert!(a.recv().await.is_some());
    }
    let mut b = Client::connect(&target.ipc).await;
    b.send(&hello(&target.token)).await;
    assert!(matches!(b.recv().await, Some(PluginToApp::Welcome { .. })));
    assert_eq!(
        a.recv_until(|m| matches!(m, PluginToApp::Shutdown)).await,
        PluginToApp::Shutdown
    );
    assert!(a.closed().await);
    assert!(worker.shutdown(Duration::from_secs(1)));
}

#[test]
fn discovery_file_lives_while_the_worker_runs() {
    let user = unique_user();
    let dir = std::env::temp_dir().join(format!("mvid-disc-{user}"));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = worker_cfg(&user);
    cfg.discovery_dir = Some(dir.clone());
    let mut w = Worker::spawn(MockApi::new(1, "alice"), cfg).unwrap();
    let target = w.launch_target().unwrap().clone();
    let path = crate::discovery::file_path(&dir, &target.ipc);
    let text = std::fs::read_to_string(&path).expect("discovery file written");
    let parsed = mvid_proto::launch::LaunchTarget::parse_url(text.trim()).unwrap();
    assert_eq!(parsed, target);
    assert!(w.shutdown(Duration::from_secs(1)));
    assert!(!path.exists(), "removed at shutdown");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shutdown_respects_a_short_deadline() {
    // Even with a connected app (writer flush), shutdown finishes within the
    // budget it was given.
    let user = unique_user();
    let mut w = Worker::spawn(MockApi::new(1, "alice"), worker_cfg(&user)).unwrap();
    let target = w.launch_target().unwrap().clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut app = rt.block_on(async {
        let mut c = Client::connect(&target.ipc).await;
        c.send(&hello(&target.token)).await;
        for _ in 0..4 {
            assert!(c.recv().await.is_some());
        }
        c
    });
    let t = Instant::now();
    assert!(w.shutdown(Duration::from_millis(200)));
    assert!(
        t.elapsed() < Duration::from_millis(200),
        "{:?}",
        t.elapsed()
    );
    rt.block_on(async { assert!(app.closed().await) });
}

/// A Mumble API whose `log` blocks like a cross-thread call that Mumble's
/// busy main thread cannot serve (until its request timeout).
#[derive(Clone)]
struct SlowLog(MockApi, Duration);

impl crate::api::MumbleApi for SlowLog {
    fn active_server_connection(&self) -> Result<i32, crate::ApiError> {
        self.0.active_server_connection()
    }
    fn is_connection_synchronized(&self, c: i32) -> Result<bool, crate::ApiError> {
        self.0.is_connection_synchronized(c)
    }
    fn local_user_id(&self, c: i32) -> Result<u32, crate::ApiError> {
        self.0.local_user_id(c)
    }
    fn user_name(&self, c: i32, u: u32) -> Result<String, crate::ApiError> {
        self.0.user_name(c, u)
    }
    fn user_hash(&self, c: i32, u: u32) -> Result<String, crate::ApiError> {
        self.0.user_hash(c, u)
    }
    fn server_hash(&self, c: i32) -> Result<String, crate::ApiError> {
        self.0.server_hash(c)
    }
    fn channel_of_user(&self, c: i32, u: u32) -> Result<i32, crate::ApiError> {
        self.0.channel_of_user(c, u)
    }
    fn users_in_channel(&self, c: i32, ch: i32) -> Result<Vec<u32>, crate::ApiError> {
        self.0.users_in_channel(c, ch)
    }
    fn channel_name(&self, c: i32, ch: i32) -> Result<String, crate::ApiError> {
        self.0.channel_name(c, ch)
    }
    fn channel_description(&self, c: i32, ch: i32) -> Result<String, crate::ApiError> {
        self.0.channel_description(c, ch)
    }
    fn send_data(&self, c: i32, r: &[u32], d: &[u8], id: &str) -> Result<(), crate::ApiError> {
        self.0.send_data(c, r, d, id)
    }
    fn log(&self, m: &str) -> Result<(), crate::ApiError> {
        std::thread::sleep(self.1);
        self.0.log(m)
    }
}

#[test]
fn shutdown_fits_budget_after_a_blocked_api_call() {
    let user = unique_user();
    let api = SlowLog(MockApi::new(1, "alice"), Duration::from_millis(700));
    let mut w = Worker::spawn(api.clone(), worker_cfg(&user)).unwrap();
    let target = w.launch_target().unwrap().clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut app = rt.block_on(async {
        let mut c = Client::connect(&target.ipc).await;
        c.send(&hello(&target.token)).await;
        for _ in 0..4 {
            assert!(c.recv().await.is_some());
        }
        c
    });
    // Sync makes the worker post a chat line: it is now stuck in `log`.
    Callbacks::new(api.clone(), w.input_sender()).on_server_synchronized(api.0.conn());
    std::thread::sleep(Duration::from_millis(50));
    let t = Instant::now();
    assert!(w.shutdown(Duration::from_millis(900)), "stopped in time");
    assert!(
        t.elapsed() < Duration::from_millis(900),
        "{:?}",
        t.elapsed()
    );
    rt.block_on(async {
        assert_eq!(
            app.recv_until(|m| matches!(m, PluginToApp::Shutdown)).await,
            PluginToApp::Shutdown
        );
    });
}
