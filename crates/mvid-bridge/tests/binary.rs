//! Runs the built `mvid-bridge` executable (not the library in-process)
//! against an in-process TLS Mumble server and checks that it issues a token.
//!
//! The executable is linked with the profile's LTO settings, so this covers
//! the code that ships. Regression test for a release-only miscompile: with
//! `lto = "thin"` and several codegen units, `request::validate_subject` took
//! the requester's public key slice but only read its length; LLVM's
//! dead-argument elimination then passed `poison` for the unused data pointer
//! in one module while another module, which imported the caller through
//! ThinLTO, still declared the parameter `noundef`. That made the path after
//! a successful rate-limit check "undefined behaviour", so the optimizer
//! deleted it and every token request was refused with `unknown_session`
//! (debug builds were fine).
//!
//! Cargo links the executable it builds for `cargo test --release`
//! differently from `cargo build --release` (the shipped one), and only the
//! latter showed the bug. To check a shipped build, point `MVID_BRIDGE_BIN`
//! at it:
//!
//! ```sh
//! cargo build --release -p mvid-bridge
//! MVID_BRIDGE_BIN=$CARGO_TARGET_DIR/release/mvid-bridge \
//!     cargo test -p mvid-bridge --test binary
//! ```

use std::process::Stdio;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use livekit_api::access_token::TokenVerifier;
use mvid_mumble::tokio_rustls::TlsAcceptor;
use mvid_mumble::{Identity, Message, proto, server, tls};
use mvid_proto::Signal;
use mvid_proto::seal::EphemeralKey;
use mvid_proto::transport::{Event, Transport, TransportConfig};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;

const STEP: Duration = Duration::from_secs(20);
const BRIDGE: u32 = 4;
const BOT: u32 = 1;
const H: &str = "5401bec7127857e8c11f94a9efd5a2ddde7c3eb5";

type Conn = server::AcceptedClient<TcpStream>;

async fn recv(conn: &mut Conn) -> Message {
    loop {
        let m = tokio::time::timeout(STEP, conn.framed.next())
            .await
            .expect("server recv timed out")
            .expect("eof")
            .unwrap();
        match m {
            Message::Ping(p) => conn.framed.send(Message::Ping(p)).await.unwrap(),
            m => return m,
        }
    }
}

fn fast_transport(seed: u32) -> Transport {
    let mut cfg = TransportConfig::default();
    cfg.pacer.rate = 1000.0;
    cfg.pacer.burst = 1000.0;
    Transport::new(cfg, seed, Instant::now())
}

/// Sends `signal` from `from` to the bridge.
async fn send_from(conn: &mut Conn, tx: &mut Transport, from: u32, signal: &Signal) {
    tx.send(vec![BRIDGE], signal, false, Instant::now())
        .unwrap();
    while let Some(p) = tx.poll_transmit(Instant::now()) {
        conn.framed
            .send(
                proto::PluginDataTransmission {
                    sender_session: Some(from),
                    receiver_sessions: vec![BRIDGE],
                    data: Some(p.data),
                    data_id: Some(p.data_id.into()),
                }
                .into(),
            )
            .await
            .unwrap();
    }
}

/// The next signal the bridge sends to `session` other than a hello.
async fn reply_for(conn: &mut Conn, session: u32, rx: &mut Transport) -> Signal {
    loop {
        if let Message::PluginDataTransmission(p) = recv(conn).await
            && p.receiver_sessions.contains(&session)
        {
            rx.on_packet(
                BRIDGE,
                p.data_id.as_deref().unwrap(),
                p.data.as_deref().unwrap(),
                Instant::now(),
            );
            match rx.poll_event() {
                Some(Event::Received {
                    signal: Signal::BridgeHello { .. },
                    ..
                })
                | None => {}
                Some(Event::Received { signal, .. }) => return signal,
                Some(_) => {}
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn built_binary_issues_tokens() {
    mvid_mumble::tls::install_default_crypto_provider();
    let server_id = Identity::generate("murmur", &["localhost".into()]).unwrap();
    let acceptor = TlsAcceptor::from(tls::server_config(&server_id).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("mvid-bridge.toml");
    std::fs::write(
        &config,
        format!(
            r#"[mumble]
host = "127.0.0.1"
port = {port}
username = "mvid-bridge"
cert_path = "cert.pem"
server_cert_sha1 = "{}"

[livekit]
public_url = "wss://sfu.test"
api_url = "http://127.0.0.1:9"
api_key = "APIbin"
api_secret = "bin-secret-bin-secret"
webhook_listen = "127.0.0.1:0"
"#,
            server_id.hash()
        ),
    )
    .unwrap();

    let exe = std::env::var_os("MVID_BRIDGE_BIN")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_mvid-bridge").into());
    let mut child = Command::new(&exe)
        .arg("-c")
        .arg(&config)
        .arg("run")
        .current_dir(dir.path())
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("start mvid-bridge");

    let (sock, _) = tokio::time::timeout(STEP, listener.accept())
        .await
        .expect("bridge connects")
        .unwrap();
    let mut c = server::accept(&acceptor, sock, STEP).await.unwrap();
    let bridge_hash = c.cert_hash.clone().expect("client certificate");
    assert!(matches!(recv(&mut c).await, Message::Version(_)));
    assert!(matches!(recv(&mut c).await, Message::Authenticate(_)));
    c.framed
        .send(
            proto::ChannelState {
                channel_id: Some(0),
                name: Some("Root".into()),
                ..Default::default()
            }
            .into(),
        )
        .await
        .unwrap();
    for (session, name, hash) in [(BOT, "mvid-bot", H), (BRIDGE, "mvid-bridge", &bridge_hash)] {
        c.framed
            .send(
                proto::UserState {
                    session: Some(session),
                    name: Some(name.into()),
                    channel_id: Some(0),
                    hash: Some(hash.to_string()),
                    ..Default::default()
                }
                .into(),
            )
            .await
            .unwrap();
    }
    c.framed
        .send(
            proto::ServerSync {
                session: Some(BRIDGE),
                ..Default::default()
            }
            .into(),
        )
        .await
        .unwrap();

    let key = EphemeralKey::generate();
    let mut tx = fast_transport(300);
    let mut rx = fast_transport(301);
    send_from(
        &mut c,
        &mut tx,
        BOT,
        &Signal::TokenRequest {
            req: 7,
            pk: key.public_bytes(),
        },
    )
    .await;
    let sig = reply_for(&mut c, BOT, &mut rx).await;
    let Signal::Token {
        req,
        identity,
        sealed,
        ..
    } = sig
    else {
        panic!("expected Token, got {sig:?}");
    };
    assert_eq!(req, 7);
    assert_eq!(identity, format!("s{BOT}-{H}"));
    let jwt = String::from_utf8(key.open(&sealed).unwrap()).unwrap();
    let claims = TokenVerifier::with_api_key("APIbin", "bin-secret-bin-secret")
        .verify(&jwt)
        .unwrap();
    assert_eq!(claims.name, "mvid-bot");

    child.kill().await.unwrap();
}
