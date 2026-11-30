//! Two full controllers (as `mvid-app --headless` would run them) connected to
//! a fake plugin that relays signals between them like Mumble plugin data
//! would. App A publishes the test pattern as its screen; app B is launched
//! with `--watch <A>:screen` and must receive decoded frames over P2P.
//! Host candidates only; no network or permission prompts needed.

use std::time::Duration;

use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::{Listener, prelude::*};
use mvid_app::config::Config;
use mvid_app::core::{self, CoreOptions, PluginStatus, UiCommand};
use mvid_app::ipc::{read_line_limited, socket_name};
use mvid_app::media::TileKey;
use mvid_proto::StreamKind;
use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, MAX_LINE, PeerInfo, PluginToApp, TagStatus};
use mvid_proto::ipc::{decode_line, encode_line};
use mvid_proto::launch::LaunchTarget;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const A: u32 = 11;
const B: u32 = 22;

fn peer(session: u32, local: bool) -> PeerInfo {
    PeerInfo {
        session,
        name: if session == A {
            "alice".into()
        } else {
            "bob".into()
        },
        hash: format!("{session:040x}"),
        capable: true,
        app: true,
        screen: session == A,
        camera: false,
        screen_audio: false,
        is_local: local,
    }
}

/// Serve one app connection as Mumble session `me`; forward its `Send`s to
/// `other` and deliver signals from `inbox`.
async fn serve(
    listener: Listener,
    me: u32,
    token: &'static str,
    other: mpsc::UnboundedSender<PluginToApp>,
    mut inbox: mpsc::UnboundedReceiver<PluginToApp>,
    states: mpsc::UnboundedSender<(u32, bool)>,
) {
    let conn = listener.accept().await.expect("accept");
    let mut w = &conn;
    let mut r = BufReader::new(&conn);
    let mut line = Vec::new();
    assert!(
        read_line_limited(&mut r, &mut line, MAX_LINE)
            .await
            .unwrap()
    );
    match decode_line::<AppToPlugin>(&line).unwrap() {
        AppToPlugin::Hello { token: t, .. } => assert_eq!(t, token),
        m => panic!("expected hello, got {m:?}"),
    }
    let snapshot = [
        PluginToApp::Welcome {
            ipc_version: IPC_VERSION,
            plugin_version: "fake".into(),
            mumble_pid: None,
        },
        PluginToApp::Server {
            connected: true,
            server_hash: Some("fakeserver".into()),
            local_session: Some(me),
            local_name: Some("me".into()),
            local_hash: Some(format!("{me:040x}")),
        },
        PluginToApp::Channel {
            channel_id: 1,
            channel_name: "Lobby".into(),
            users: vec![peer(A, me == A), peer(B, me == B)],
        },
        PluginToApp::RootTag {
            bridge_hash: None,
            status: TagStatus::Read,
        },
    ];
    for m in &snapshot {
        w.write_all(&encode_line(m)).await.unwrap();
    }
    loop {
        tokio::select! {
            res = read_line_limited(&mut r, &mut line, MAX_LINE) => {
                match res {
                    Ok(true) => {}
                    _ => return,
                }
                match decode_line::<AppToPlugin>(&line) {
                    Ok(AppToPlugin::Send { signal, to, .. }) => {
                        assert!(to.iter().all(|t| *t == A || *t == B));
                        let _ = other.send(PluginToApp::Signal {
                            from: me,
                            from_hash: format!("{me:040x}"),
                            from_name: "peer".into(),
                            signal,
                        });
                    }
                    Ok(AppToPlugin::SetState { screen, .. }) => {
                        let _ = states.send((me, screen));
                    }
                    Ok(_) => {}
                    Err(e) => panic!("bad line from app: {e}"),
                }
            }
            Some(m) = inbox.recv() => {
                if w.write_all(&encode_line(&m)).await.is_err() {
                    return;
                }
            }
        }
    }
}

fn listen(name: &str) -> Listener {
    ListenerOptions::new()
        .name(socket_name(name).unwrap())
        .try_overwrite(true)
        .create_tokio()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_apps_stream_over_fake_plugin() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mvid_app=info".into()),
        )
        .with_test_writer()
        .try_init();

    let pid = std::process::id();
    let name_a = format!("mvid-e2e-a-{pid}.sock");
    let name_b = format!("mvid-e2e-b-{pid}.sock");
    let (to_a_tx, to_a_rx) = mpsc::unbounded_channel();
    let (to_b_tx, to_b_rx) = mpsc::unbounded_channel();
    let (state_tx, mut state_rx) = mpsc::unbounded_channel();
    tokio::spawn(serve(
        listen(&name_a),
        A,
        "ta",
        to_b_tx,
        to_a_rx,
        state_tx.clone(),
    ));
    tokio::spawn(serve(listen(&name_b), B, "tb", to_a_tx, to_b_rx, state_tx));

    let cfg = Config {
        ice_servers: Vec::new(), // host candidates only
        p2p_consent: true,
        ..Default::default()
    };

    let app_a = core::spawn(CoreOptions {
        launch: Some(LaunchTarget {
            ipc: name_a,
            token: "ta".into(),
            watch: None,
        }),
        forwarded: None,
        config: cfg.clone(),
        config_path: None,
        discovery_dir: None,
        test_pattern: true,
        test_tone: false,
        share_on_start: true,
        log_stats: false,
        headless: false,
        updates: None,
    });
    // A tells its plugin it is sharing (only once its source produced a
    // frame). Real peers only see `screen` in the roster from then on, so B
    // is started afterwards.
    let st = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some((who, screen)) = state_rx.recv().await
                && who == A
                && screen
            {
                return;
            }
        }
    })
    .await;
    assert!(st.is_ok(), "app A never reported SetState{{screen: true}}");

    let app_b = core::spawn(CoreOptions {
        launch: Some(LaunchTarget {
            ipc: name_b,
            token: "tb".into(),
            watch: Some((A, StreamKind::Screen)),
        }),
        forwarded: None,
        config: cfg,
        config_path: None,
        discovery_dir: None,
        test_pattern: false,
        test_tone: false,
        share_on_start: false,
        log_stats: false,
        headless: false,
        updates: None,
    });

    let tile = TileKey::remote(A, StreamKind::Screen);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut received = 0;
    while tokio::time::Instant::now() < deadline {
        if let Some(f) = app_b.shared.frames.get(tile) {
            received = f.received;
            if received >= 10 {
                assert_eq!((f.width, f.height), (1280, 720));
                assert_eq!(f.bytes().len(), 1280 * 720 * 4);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(received >= 10, "app B received only {received} frames");
    {
        let vm = app_b.shared.vm.lock();
        assert!(matches!(vm.plugin, PluginStatus::Connected { .. }));
        assert_eq!(vm.mode, "P2P");
        assert!(vm.watches.contains_key(&(A, StreamKind::Screen)));
    }
    assert_eq!(app_a.shared.vm.lock().viewers, 1);

    // B stops watching; A's viewer count drops.
    app_b
        .cmd
        .send(UiCommand::Unwatch {
            session: A,
            kind: StreamKind::Screen,
        })
        .unwrap();
    let ok = tokio::time::timeout(Duration::from_secs(10), async {
        while app_a.shared.vm.lock().viewers != 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(ok.is_ok(), "sharer still counts a viewer after unwatch");

    app_a.cmd.send(UiCommand::Quit).unwrap();
    app_b.cmd.send(UiCommand::Quit).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), app_a.task).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), app_b.task).await;
}
