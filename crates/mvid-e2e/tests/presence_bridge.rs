//! Test A: presence, signalling and the bridge, end to end (no WebRTC).
//!
//! Real `mvid-devserver` (Murmur limits 4/s burst 15), two simulated Mumble
//! clients running the real plugin worker, fake apps on the real IPC socket,
//! then the real `mvid-bridge` (with a recording RoomService instead of
//! LiveKit) on the same server.

use std::sync::Arc;
use std::time::Duration;

use livekit_api::access_token::TokenVerifier;
use mvid_bridge::Config;
use mvid_bridge::config::Secret;
use mvid_bridge::rooms::{RecordingRooms, RoomControl};
use mvid_devserver::{DevServer, DevServerConfig};
use mvid_e2e::fake_app::FakeApp;
use mvid_e2e::node::{NodeOptions, PluginNode};
use mvid_e2e::{init_tracing, wait_until};
use mvid_plugin::core::{CoreConfig, REJECT_PLUGIN_OWNED};
use mvid_proto::identity::{participant_identity, room_name};
use mvid_proto::ipc::{AppToPlugin, PeerInfo, PluginToApp, TagStatus};
use mvid_proto::seal::EphemeralKey;
use mvid_proto::{Caps, PROTOCOL_VERSION, Signal, StreamKind};
use tokio_util::sync::CancellationToken;

const STEP: Duration = Duration::from_secs(20);

fn node_opts() -> NodeOptions {
    let d = NodeOptions::default();
    NodeOptions {
        core: CoreConfig {
            // Production defaults, except that the root description is
            // re-read every second instead of every 30 s.
            tag_poll_interval: Duration::from_secs(1),
            ..d.core
        },
        ..d
    }
}

fn find_user(m: &PluginToApp, session: u32) -> Option<PeerInfo> {
    match m {
        PluginToApp::Channel { users, .. } => users.iter().find(|u| u.session == session).cloned(),
        _ => None,
    }
}

/// Wait for the initial snapshot; returns the local session from `Server`.
async fn expect_snapshot(app: &mut FakeApp, name: &str, hash: &str, server_hash: &str) -> u32 {
    let first = app.recv(STEP).await.expect("Welcome");
    assert!(
        matches!(first, PluginToApp::Welcome { ipc_version, .. } if ipc_version == mvid_proto::ipc::IPC_VERSION),
        "first message must be Welcome, got {first:?}"
    );
    let session = app
        .wait_for(STEP, "Server{connected}", |m| match m {
            PluginToApp::Server {
                connected: true,
                server_hash: sh,
                local_session: Some(s),
                local_name: Some(n),
                local_hash: Some(h),
            } => {
                assert_eq!(sh.as_deref(), Some(server_hash));
                assert_eq!(n, name);
                assert_eq!(h, hash);
                Some(*s)
            }
            _ => None,
        })
        .await;
    app.seen_or_wait(STEP, "Channel with ourselves", |m| {
        find_user(m, session).filter(|u| u.is_local).map(|_| ())
    })
    .await;
    app.seen_or_wait(STEP, "RootTag", |m| {
        matches!(m, PluginToApp::RootTag { .. }).then_some(())
    })
    .await;
    session
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn presence_signalling_and_bridge() {
    init_tracing();
    mvid_mumble::tls::install_default_crypto_provider();
    let server = DevServer::start(DevServerConfig::for_tests())
        .await
        .expect("devserver");
    let server_hash = server.cert_sha1().to_owned();

    // --- two Mumble clients with the plugin -------------------------------
    let alice = PluginNode::start(&server, "alice", node_opts()).await;
    let bob = PluginNode::start(&server, "bob", node_opts()).await;
    let a_sess = alice.synced(STEP).await;
    let b_sess = bob.synced(STEP).await;
    assert_ne!(a_sess, b_sess);

    // --- fake apps over the real IPC socket -------------------------------
    // A wrong token is refused without a word.
    let mut intruder = FakeApp::connect_with(&alice.launch_target(), "wrong", Caps::default())
        .await
        .expect("connect");
    assert!(intruder.closed_within(STEP).await, "wrong token not closed");
    assert!(
        intruder.history.is_empty(),
        "wrong token got {:?}",
        intruder.history
    );

    let mut app_a = FakeApp::connect(&alice.launch_target())
        .await
        .expect("app A");
    let mut app_b = FakeApp::connect(&bob.launch_target()).await.expect("app B");
    assert_eq!(
        expect_snapshot(&mut app_a, "alice", &alice.hash, &server_hash).await,
        a_sess
    );
    assert_eq!(
        expect_snapshot(&mut app_b, "bob", &bob.hash, &server_hash).await,
        b_sess
    );

    // Mutually capable via Hello probes over real plugin data; each side also
    // learns that the other's app is connected.
    let peer_b = app_a
        .seen_or_wait(STEP, "bob capable with app", |m| {
            find_user(m, b_sess).filter(|u| u.capable && u.app)
        })
        .await;
    assert_eq!(peer_b.name, "bob");
    assert_eq!(peer_b.hash, bob.hash);
    assert!(!peer_b.is_local);
    let peer_a = app_b
        .seen_or_wait(STEP, "alice capable with app", |m| {
            find_user(m, a_sess).filter(|u| u.capable && u.app)
        })
        .await;
    assert_eq!(peer_a.hash, alice.hash);
    assert!(
        alice
            .logs()
            .iter()
            .any(|l| l.contains("video and screen sharing")),
        "chat log: {:?}",
        alice.logs()
    );
    for l in alice.logs() {
        assert!(
            !l.contains(&alice.launch_target().token),
            "token leaked into the chat log"
        );
    }

    // --- app-to-app signal through Mumble ---------------------------------
    app_a
        .send(&AppToPlugin::Send {
            req: 1,
            to: vec![b_sess],
            signal: Signal::Watch {
                sid: 7,
                kind: StreamKind::Screen,
            },
            reliable: true,
        })
        .await;
    app_a
        .wait_for(STEP, "Queued{req:1}", |m| {
            matches!(m, PluginToApp::Queued { req: 1, .. }).then_some(())
        })
        .await;
    let (from, from_hash, from_name) = app_b
        .wait_for(STEP, "Watch signal", |m| match m {
            PluginToApp::Signal {
                from,
                from_hash,
                from_name,
                signal:
                    Signal::Watch {
                        sid: 7,
                        kind: StreamKind::Screen,
                    },
            } => Some((*from, from_hash.clone(), from_name.clone())),
            _ => None,
        })
        .await;
    assert_eq!(
        (from, from_hash.as_str(), from_name.as_str()),
        (a_sess, alice.hash.as_str(), "alice")
    );

    // A plugin-owned signal is refused with SendRejected{req}.
    app_a
        .send(&AppToPlugin::Send {
            req: 2,
            to: vec![b_sess],
            signal: Signal::State {
                seq: 1,
                screen: true,
                camera: false,
                screen_audio: false,
            },
            reliable: true,
        })
        .await;
    let reason = app_a
        .wait_for(STEP, "SendRejected{req:2}", |m| match m {
            PluginToApp::SendRejected { req: 2, reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert_eq!(reason, REJECT_PLUGIN_OWNED);

    // SetState from A reaches B's roster as screen = true.
    app_a
        .send(&AppToPlugin::SetState {
            screen: true,
            camera: false,
            screen_audio: true,
        })
        .await;
    app_b
        .wait_for(STEP, "alice sharing (with audio) in roster", |m| {
            find_user(m, a_sess)
                .filter(|u| u.screen && u.screen_audio)
                .map(|_| ())
        })
        .await;

    // --- the bridge --------------------------------------------------------
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.mumble.host = "127.0.0.1".into();
    cfg.mumble.port = server.port();
    cfg.mumble.cert_path = dir.path().join("cert.pem");
    cfg.mumble.server_cert_sha1 = Some(server_hash.clone());
    cfg.livekit.public_url = "ws://127.0.0.1:7880".into();
    cfg.livekit.api_url = Some("http://127.0.0.1:9".into());
    cfg.livekit.api_key = "APIe2e".into();
    cfg.livekit.api_secret = Secret::new("e2e-secret-e2e-secret-e2e-secret");
    cfg.livekit.webhook_listen = "127.0.0.1:0".parse().unwrap();
    cfg.bridge.join_batch_window_ms = 200;
    let bridge_hash = mvid_bridge::runner::load_or_create_identity(&cfg)
        .unwrap()
        .hash();
    let server_key = cfg.server_key(&bridge_hash);
    let rooms = Arc::new(RecordingRooms::default());
    let shutdown = CancellationToken::new();
    let bridge = tokio::spawn(mvid_bridge::runner::run_with_rooms(
        cfg.clone(),
        Some(rooms.clone() as Arc<dyn RoomControl>),
        shutdown.clone(),
    ));

    // The admin puts the bridge tag into the root description (inline: it is
    // well under 128 UTF-16 units). Plugins pick it up by polling.
    server
        .set_channel_description(
            0,
            &format!("Welcome! {}", mvid_proto::tag::format_tag(&bridge_hash)),
        )
        .unwrap();

    let mut bridge_session = None;
    for (app, who) in [(&mut app_a, "A"), (&mut app_b, "B")] {
        let (from, url) = app
            .seen_or_wait(STEP, &format!("BridgeHello at app {who}"), |m| match m {
                PluginToApp::Signal {
                    from,
                    from_hash,
                    signal: Signal::BridgeHello { v, url },
                    ..
                } => {
                    assert_eq!(from_hash, &bridge_hash, "BridgeHello from_hash");
                    assert_eq!(*v, PROTOCOL_VERSION);
                    Some((*from, url.clone()))
                }
                _ => None,
            })
            .await;
        assert_eq!(url, "ws://127.0.0.1:7880");
        assert!(bridge_session.is_none_or(|s| s == from));
        bridge_session = Some(from);
        app.seen_or_wait(STEP, &format!("RootTag Read at app {who}"), |m| match m {
            PluginToApp::RootTag {
                bridge_hash: Some(h),
                status: TagStatus::Read,
            } if *h == bridge_hash => Some(()),
            _ => None,
        })
        .await;
    }
    let bridge_session = bridge_session.unwrap();

    // --- token request -----------------------------------------------------
    let key = EphemeralKey::generate();
    app_a
        .send(&AppToPlugin::Send {
            req: 3,
            to: vec![bridge_session],
            signal: Signal::TokenRequest {
                req: 77,
                pk: key.public_bytes(),
            },
            // The bridge never ACKs: token requests are best effort.
            reliable: false,
        })
        .await;
    let (url, room, identity, sealed, exp) = app_a
        .wait_for(STEP, "Token", |m| match m {
            PluginToApp::Signal {
                from,
                from_hash,
                signal:
                    Signal::Token {
                        req: 77,
                        url,
                        room,
                        identity,
                        sealed,
                        exp,
                    },
                ..
            } => {
                assert_eq!(*from, bridge_session);
                assert_eq!(from_hash, &bridge_hash);
                Some((
                    url.clone(),
                    room.clone(),
                    identity.clone(),
                    sealed.clone(),
                    *exp,
                ))
            }
            PluginToApp::Signal {
                signal: Signal::TokenError { req: 77, reason },
                ..
            } => panic!("bridge refused the token: {reason}"),
            _ => None,
        })
        .await;
    let expected_room = room_name(&server_key, 0);
    let expected_identity = participant_identity(a_sess, &alice.hash);
    assert_eq!(url, "ws://127.0.0.1:7880");
    assert_eq!(room, expected_room);
    assert_eq!(identity, expected_identity);
    let jwt = String::from_utf8(key.open(&sealed).expect("sealed to our key")).unwrap();
    let claims = TokenVerifier::with_api_key("APIe2e", "e2e-secret-e2e-secret-e2e-secret")
        .verify(&jwt)
        .expect("valid JWT");
    assert_eq!(claims.video.room, expected_room);
    assert_eq!(claims.sub, expected_identity);
    assert_eq!(claims.name, "alice");
    assert_eq!(claims.exp as u64, exp);
    assert!(claims.video.room_join);
    // Another key cannot open it (plugin data reaches every plugin).
    assert!(EphemeralKey::generate().open(&sealed).is_err());

    // --- alice moves: the bridge removes her from the old room -------------
    alice.join_channel(1).await;
    app_a
        .wait_for(STEP, "Channel{1}", |m| {
            matches!(m, PluginToApp::Channel { channel_id: 1, .. }).then_some(())
        })
        .await;
    wait_until(STEP, "remove_participant for the old room", || {
        rooms
            .calls()
            .contains(&(expected_room.clone(), expected_identity.clone()))
            .then_some(())
    })
    .await;
    // Bob no longer sees alice in his channel.
    app_b
        .wait_for(STEP, "alice gone from bob's channel", |m| match m {
            PluginToApp::Channel { users, .. } => {
                (!users.iter().any(|u| u.session == a_sess)).then_some(())
            }
            _ => None,
        })
        .await;

    // --- shutdown ------------------------------------------------------------
    shutdown.cancel();
    tokio::time::timeout(STEP, bridge)
        .await
        .expect("bridge stops")
        .unwrap()
        .unwrap();
    let mut alice = alice;
    assert!(
        alice.unload_plugin().await,
        "worker did not stop within SHUTDOWN_WAIT"
    );
    app_a
        .wait_for(STEP, "Shutdown", |m| {
            matches!(m, PluginToApp::Shutdown).then_some(())
        })
        .await;
    assert!(app_a.closed_within(STEP).await);
    alice.shutdown().await;
    bob.shutdown().await;
    server.shutdown().await;
}

/// The real bridge on `server` with a recording RoomService.
struct Bridge {
    hash: String,
    rooms: Arc<RecordingRooms>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), String>>,
    _dir: tempfile::TempDir,
}

async fn start_bridge(server: &mvid_devserver::DevServerHandle) -> Bridge {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.mumble.host = "127.0.0.1".into();
    cfg.mumble.port = server.port();
    cfg.mumble.cert_path = dir.path().join("cert.pem");
    cfg.mumble.server_cert_sha1 = Some(server.cert_sha1().to_owned());
    cfg.livekit.public_url = "ws://127.0.0.1:7880".into();
    cfg.livekit.api_url = Some("http://127.0.0.1:9".into());
    cfg.livekit.api_key = "APIe2e".into();
    cfg.livekit.api_secret = Secret::new("e2e-secret-e2e-secret-e2e-secret");
    cfg.livekit.webhook_listen = "127.0.0.1:0".parse().unwrap();
    cfg.bridge.join_batch_window_ms = 200;
    let hash = mvid_bridge::runner::load_or_create_identity(&cfg)
        .unwrap()
        .hash();
    let rooms = Arc::new(RecordingRooms::default());
    let shutdown = CancellationToken::new();
    let r = rooms.clone() as Arc<dyn RoomControl>;
    let sd = shutdown.clone();
    let task = tokio::spawn(async move {
        mvid_bridge::runner::run_with_rooms(cfg, Some(r), sd)
            .await
            .map_err(|e| e.to_string())
    });
    Bridge {
        hash,
        rooms,
        shutdown,
        task,
        _dir: dir,
    }
}

impl Bridge {
    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(STEP, self.task)
            .await
            .expect("bridge stops")
            .unwrap()
            .unwrap();
    }
}

/// An app that connects after the bridge announced itself still gets the
/// `BridgeHello` (the plugin caches it with the receipt-time hash and replays
/// it after the snapshot), without waiting for the periodic announcement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_app_gets_cached_bridge_hello() {
    init_tracing();
    mvid_mumble::tls::install_default_crypto_provider();
    let server = DevServer::start(DevServerConfig::for_tests())
        .await
        .expect("devserver");
    let alice = PluginNode::start(&server, "alice", node_opts()).await;
    alice.synced(STEP).await;
    let bridge = start_bridge(&server).await;
    server
        .set_channel_description(0, &mvid_proto::tag::format_tag(&bridge.hash))
        .unwrap();
    // The bridge's announcement reaches the plugin while no app is connected.
    wait_until(STEP, "bridge-hello received by the plugin", || {
        alice
            .api
            .model()
            .users
            .values()
            .any(|u| u.hash == bridge.hash)
            .then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let mut app = FakeApp::connect(&alice.launch_target()).await.unwrap();
    // Replayed as part of the connect sequence (Welcome, Server, Channel,
    // RootTag, cached BridgeHellos), not by a fresh announcement.
    let mut first = Vec::new();
    for _ in 0..5 {
        first.push(app.recv(STEP).await.expect("connect sequence"));
    }
    assert!(
        matches!(first[0], PluginToApp::Welcome { .. }),
        "{first:#?}"
    );
    assert!(
        matches!(
            first[1],
            PluginToApp::Server {
                connected: true,
                ..
            }
        ),
        "{first:#?}"
    );
    assert!(
        matches!(first[2], PluginToApp::Channel { .. }),
        "{first:#?}"
    );
    assert!(
        matches!(first[3], PluginToApp::RootTag { .. }),
        "{first:#?}"
    );
    match &first[4] {
        PluginToApp::Signal {
            from_hash,
            signal: Signal::BridgeHello { url, .. },
            ..
        } => {
            assert_eq!(from_hash, &bridge.hash);
            assert_eq!(url, "ws://127.0.0.1:7880");
        }
        other => panic!("expected the replayed BridgeHello, got {other:?}"),
    }
    app.seen_or_wait(STEP, "RootTag Read", |m| match m {
        PluginToApp::RootTag {
            bridge_hash: Some(h),
            status: TagStatus::Read,
        } if *h == bridge.hash => Some(()),
        _ => None,
    })
    .await;
    assert!(bridge.rooms.calls().is_empty());
    bridge.stop().await;
    alice.shutdown().await;
    server.shutdown().await;
}

/// A root description of 128+ UTF-16 units arrives as a hash only; Mumble's
/// `getChannelDescription` then fails with `MUMBLE_EC_UNSYNCHRONIZED_BLOB`
/// and the plugin reports the tag as unsynchronized instead of absent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn long_root_description_reports_unsynchronized_tag() {
    init_tracing();
    mvid_mumble::tls::install_default_crypto_provider();
    let tag = mvid_proto::tag::format_tag("0123456789abcdef0123456789abcdef01234567");
    let long = format!("<p>{}</p>{tag}", "Welcome to our server! ".repeat(8));
    assert!(long.encode_utf16().count() >= 128);
    let server = DevServer::start(DevServerConfig {
        root_description: long,
        ..DevServerConfig::for_tests()
    })
    .await
    .expect("devserver");
    let alice = PluginNode::start(&server, "alice", node_opts()).await;
    alice.synced(STEP).await;
    let mut app = FakeApp::connect(&alice.launch_target()).await.unwrap();
    app.wait_for(STEP, "RootTag Unsynchronized", |m| match m {
        PluginToApp::RootTag {
            bridge_hash: None,
            status: TagStatus::Unsynchronized,
        } => Some(()),
        PluginToApp::RootTag {
            status: TagStatus::Read,
            ..
        } => panic!("long description read although only its hash was sent"),
        _ => None,
    })
    .await;

    // Shortening it makes the tag readable on the next poll.
    server.set_channel_description(0, &tag).unwrap();
    app.wait_for(STEP, "RootTag Read", |m| match m {
        PluginToApp::RootTag {
            bridge_hash: Some(h),
            status: TagStatus::Read,
        } => {
            assert_eq!(h, "0123456789abcdef0123456789abcdef01234567");
            Some(())
        }
        _ => None,
    })
    .await;
    alice.shutdown().await;
    server.shutdown().await;
}
