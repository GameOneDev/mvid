//! Controller + fake plugin: bridge discovery, trust and the sealed token flow.
//!
//! * An untrusted `BridgeHello` raises the trust-on-first-use prompt and keeps
//!   P2P mode.
//! * A bridge matching the root-description tag switches to SFU mode: the app
//!   sends `TokenRequest` (unreliable) and retries it; the token we seal to its
//!   key is opened and a LiveKit connection is attempted. The URL points to a
//!   closed local port, so the attempt fails and the error is surfaced.

use std::time::Duration;

use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::prelude::*;
use mvid_app::config::Config;
use mvid_app::core::{self, CoreOptions, SfuStatus, UiCommand};
use mvid_app::ipc::{read_line_limited, socket_name};
use mvid_proto::Signal;
use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, MAX_LINE, PeerInfo, PluginToApp, TagStatus};
use mvid_proto::ipc::{decode_line, encode_line};
use mvid_proto::launch::LaunchTarget;
use tokio::io::{AsyncWriteExt, BufReader};

const ME: u32 = 5;
const BRIDGE: u32 = 99;
const IMPOSTOR: u32 = 98;
const BRIDGE_HASH: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
const OTHER_HASH: &str = "1234512345123451234512345123451234512345";
// Port 9 (discard) is closed on a normal machine: connect fails fast.
const URL: &str = "ws://127.0.0.1:9";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_trust_and_token_flow() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mvid_app=info".into()),
        )
        .with_test_writer()
        .try_init();

    let name = format!("mvid-bridge-test-{}.sock", std::process::id());
    let listener = ListenerOptions::new()
        .name(socket_name(&name).unwrap())
        .try_overwrite(true)
        .create_tokio()
        .unwrap();

    let cfg = Config {
        p2p_consent: true,
        ..Default::default()
    };
    let app = core::spawn(CoreOptions {
        launch: Some(LaunchTarget {
            ipc: name,
            token: "tok".into(),
            watch: None,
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

    let conn = listener.accept().await.unwrap();
    let mut w = &conn;
    let mut r = BufReader::new(&conn);
    let mut line = Vec::new();
    assert!(
        read_line_limited(&mut r, &mut line, MAX_LINE)
            .await
            .unwrap()
    );
    assert!(matches!(
        decode_line::<AppToPlugin>(&line).unwrap(),
        AppToPlugin::Hello { .. }
    ));
    let send = |m: PluginToApp| encode_line(&m);
    for m in [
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
            channel_id: 7,
            channel_name: "Room".into(),
            users: vec![PeerInfo {
                session: ME,
                name: "me".into(),
                is_local: true,
                ..Default::default()
            }],
        },
        PluginToApp::RootTag {
            bridge_hash: None,
            status: TagStatus::Read,
        },
        // Untrusted bridge: must prompt, not connect.
        PluginToApp::Signal {
            from: IMPOSTOR,
            from_hash: OTHER_HASH.into(),
            from_name: "bot".into(),
            signal: Signal::BridgeHello {
                v: 1,
                url: URL.into(),
            },
        },
    ] {
        w.write_all(&send(m)).await.unwrap();
    }

    // Wait for the trust prompt.
    let prompt = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(p) = app.shared.vm.lock().tofu.clone() {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no trust prompt");
    assert_eq!(prompt.bridge_hash, OTHER_HASH);
    assert_eq!(prompt.server_hash, "srv");
    assert_eq!(app.shared.vm.lock().mode, "P2P");
    app.cmd
        .send(UiCommand::AnswerTofu {
            prompt,
            trust: false,
        })
        .unwrap();

    // The real bridge is announced in the root tag; then it says hello.
    for m in [
        PluginToApp::RootTag {
            bridge_hash: Some(BRIDGE_HASH.into()),
            status: TagStatus::Read,
        },
        PluginToApp::Signal {
            from: BRIDGE,
            from_hash: BRIDGE_HASH.into(),
            from_name: "bridge".into(),
            signal: Signal::BridgeHello {
                v: 1,
                url: URL.into(),
            },
        },
    ] {
        w.write_all(&send(m)).await.unwrap();
    }

    // Collect token requests (skipping SetState etc.).
    let mut next_treq = async || loop {
        assert!(
            read_line_limited(&mut r, &mut line, MAX_LINE)
                .await
                .unwrap()
        );
        if let AppToPlugin::Send {
            to,
            signal: Signal::TokenRequest { req, pk },
            reliable,
            ..
        } = decode_line::<AppToPlugin>(&line).unwrap()
        {
            assert_eq!(to, vec![BRIDGE]);
            assert!(!reliable, "token requests are sent unreliably");
            assert_eq!(pk.len(), 32);
            return (req, pk);
        }
    };
    let (req1, pk1) = tokio::time::timeout(Duration::from_secs(5), next_treq())
        .await
        .expect("no token request");
    // Not answered: the app retries with the same request after ~3 s.
    let (req2, pk2) = tokio::time::timeout(Duration::from_secs(6), next_treq())
        .await
        .expect("no token retry");
    assert_eq!((req1, &pk1), (req2, &pk2));
    assert_eq!(app.shared.vm.lock().mode, "SFU");

    // A token from someone else (session reuse with another cert) is ignored;
    // the real one is opened and used.
    let sealed = mvid_proto::seal::seal(&pk1, b"header.payload.signature").unwrap();
    let token = |from: u32, hash: &str| PluginToApp::Signal {
        from,
        from_hash: hash.into(),
        from_name: "bridge".into(),
        signal: Signal::Token {
            req: req1,
            url: URL.into(),
            room: "mvid-srv-ch7".into(),
            identity: format!("s{ME}-nocert"),
            sealed: sealed.clone(),
            exp: 0,
        },
    };
    w.write_all(&send(token(BRIDGE, OTHER_HASH))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(app.shared.vm.lock().sfu, SfuStatus::RequestingToken);
    w.write_all(&send(token(BRIDGE, BRIDGE_HASH)))
        .await
        .unwrap();

    // The LiveKit connection to a closed port fails; the failure is shown.
    let failed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let s = app.shared.vm.lock().sfu.clone();
            if let SfuStatus::Failed(e) = s {
                return e;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("sfu connect never failed");
    assert!(!failed.is_empty());
    assert!(!app.shared.vm.lock().messages.is_empty());

    app.cmd.send(UiCommand::Quit).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), app.task).await;
}
