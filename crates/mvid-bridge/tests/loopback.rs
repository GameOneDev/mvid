//! End-to-end test of the bridge binary's logic (`mvid_bridge::run`) against
//! an in-process TLS Mumble server built from mvid-mumble's server pieces.
//! No LiveKit server is involved: the RoomService URL points at a closed
//! port, so removals fail (and are logged) without affecting the test.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use livekit_api::access_token::TokenVerifier;
use mvid_bridge::Config;
use mvid_bridge::config::Secret;
use mvid_mumble::tokio_rustls::TlsAcceptor;
use mvid_mumble::{Identity, Message, proto, server, tls};
use mvid_proto::seal::EphemeralKey;
use mvid_proto::transport::{Event, Transport, TransportConfig};
use mvid_proto::{PROTOCOL_VERSION, Signal};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const STEP: Duration = Duration::from_secs(10);
const H: &str = "0123456789abcdef0123456789abcdef01234567";
const BRIDGE: u32 = 1;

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

/// Next plugin message from the bridge, decoded as seen by `session`.
async fn next_signal_for(conn: &mut Conn, session: u32, rx: &mut Transport) -> (Vec<u32>, Signal) {
    loop {
        if let Message::PluginDataTransmission(p) = recv(conn).await {
            let receivers = p.receiver_sessions.clone();
            assert!(p.data.as_ref().unwrap().len() <= 1000);
            if receivers.contains(&session) {
                rx.on_packet(
                    BRIDGE,
                    p.data_id.as_deref().unwrap(),
                    p.data.as_deref().unwrap(),
                    Instant::now(),
                );
                if let Some(Event::Received { signal, .. }) = rx.poll_event() {
                    return (receivers, signal);
                }
            }
        }
    }
}

fn user(session: u32, name: &str, channel: u32, hash: Option<&str>) -> Message {
    proto::UserState {
        session: Some(session),
        name: Some(name.into()),
        channel_id: Some(channel),
        hash: hash.map(str::to_string),
        ..Default::default()
    }
    .into()
}

fn fast_transport(seed: u32) -> Transport {
    let mut cfg = TransportConfig::default();
    cfg.pacer.rate = 1000.0;
    cfg.pacer.burst = 1000.0;
    Transport::new(cfg, seed, Instant::now())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_announces_and_issues_sealed_tokens() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    mvid_mumble::tls::install_default_crypto_provider();

    let server_id = Identity::generate("murmur", &["localhost".into()]).unwrap();
    let acceptor = TlsAcceptor::from(tls::server_config(&server_id).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();

    let mut cfg = Config::default();
    cfg.mumble.host = "127.0.0.1".into();
    cfg.mumble.port = port;
    cfg.mumble.cert_path = dir.path().join("cert.pem");
    cfg.mumble.server_cert_sha1 = Some(server_id.hash());
    cfg.livekit.public_url = "wss://sfu.test".into();
    cfg.livekit.api_url = Some("http://127.0.0.1:9".into());
    cfg.livekit.api_key = "APIloop".into();
    cfg.livekit.api_secret = Secret::new("loop-secret-loop-secret");
    cfg.livekit.webhook_listen = "127.0.0.1:0".parse().unwrap();
    cfg.bridge.join_batch_window_ms = 200;

    let shutdown = CancellationToken::new();
    let bridge = tokio::spawn(mvid_bridge::run(cfg, shutdown.clone()));

    let (sock, _) = tokio::time::timeout(STEP, listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut c = server::accept(&acceptor, sock, STEP).await.unwrap();
    let bridge_hash = c
        .cert_hash
        .clone()
        .expect("bridge presents a client certificate");
    // The certificate was persisted.
    let saved = Identity::load(&dir.path().join("cert.pem"), &dir.path().join("key.pem")).unwrap();
    assert_eq!(saved.hash(), bridge_hash);

    assert!(matches!(recv(&mut c).await, Message::Version(_)));
    match recv(&mut c).await {
        Message::Authenticate(a) => {
            assert_eq!(a.username.as_deref(), Some("mvid-bridge"));
            assert_eq!(a.client_type, Some(1));
        }
        m => panic!("expected Authenticate, got {m:?}"),
    }
    for (id, name) in [(0u32, "Root"), (7, "Gaming")] {
        c.framed
            .send(
                proto::ChannelState {
                    channel_id: Some(id),
                    parent: (id != 0).then_some(0),
                    name: Some(name.into()),
                    ..Default::default()
                }
                .into(),
            )
            .await
            .unwrap();
    }
    c.framed
        .send(user(BRIDGE, "mvid-bridge", 0, Some(&bridge_hash)))
        .await
        .unwrap();
    c.framed.send(user(5, "Alice", 7, Some(H))).await.unwrap();
    c.framed.send(user(6, "Bob", 0, None)).await.unwrap();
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

    // Self mute + deaf, then one bridge-hello to everyone else.
    let mut alice = fast_transport(100);
    let mut saw_mute = false;
    let mut hello = None;
    while !(saw_mute && hello.is_some()) {
        match recv(&mut c).await {
            Message::UserState(us) => {
                assert_eq!(us.self_deaf, Some(true));
                assert_eq!(us.self_mute, Some(true));
                saw_mute = true;
            }
            Message::PluginDataTransmission(p) => {
                assert_eq!(p.data_id.as_deref(), Some("mvid/bridge-hello"));
                assert_eq!(p.receiver_sessions, vec![5, 6]);
                alice.on_packet(
                    BRIDGE,
                    "mvid/bridge-hello",
                    p.data.as_deref().unwrap(),
                    Instant::now(),
                );
                hello = alice.poll_event();
            }
            m => panic!("unexpected {m:?}"),
        }
    }
    assert!(matches!(
        hello,
        Some(Event::Received { signal: Signal::BridgeHello { v: PROTOCOL_VERSION, ref url }, .. }) if url == "wss://sfu.test"
    ));

    // Two joiners within the batching window get one announcement.
    c.framed.send(user(8, "Carol", 0, None)).await.unwrap();
    c.framed.send(user(9, "Dave", 0, None)).await.unwrap();
    let mut carol = fast_transport(200);
    let (receivers, sig) = next_signal_for(&mut c, 8, &mut carol).await;
    assert_eq!(receivers, vec![8, 9]);
    assert!(matches!(sig, Signal::BridgeHello { .. }));

    // Alice asks for a token.
    let key = EphemeralKey::generate();
    let mut alice_tx = fast_transport(300);
    alice_tx
        .send(
            vec![BRIDGE],
            &Signal::TokenRequest {
                req: 11,
                pk: key.public_bytes(),
            },
            false,
            Instant::now(),
        )
        .unwrap();
    while let Some(p) = alice_tx.poll_transmit(Instant::now()) {
        c.framed
            .send(
                proto::PluginDataTransmission {
                    sender_session: Some(5),
                    receiver_sessions: vec![BRIDGE],
                    data: Some(p.data),
                    data_id: Some(p.data_id.into()),
                }
                .into(),
            )
            .await
            .unwrap();
    }
    let (receivers, sig) = next_signal_for(&mut c, 5, &mut alice).await;
    assert_eq!(receivers, vec![5]);
    let Signal::Token {
        req,
        url,
        room,
        identity,
        sealed,
        exp,
    } = sig
    else {
        panic!("expected Token, got {sig:?}");
    };
    assert_eq!(req, 11);
    assert_eq!(url, "wss://sfu.test");
    let server_key: String = server_id.hash().chars().take(16).collect();
    assert_eq!(room, format!("mvid-{server_key}-ch7"));
    assert_eq!(identity, format!("s5-{H}"));
    let jwt = String::from_utf8(key.open(&sealed).unwrap()).unwrap();
    let claims = TokenVerifier::with_api_key("APIloop", "loop-secret-loop-secret")
        .verify(&jwt)
        .unwrap();
    assert_eq!(claims.sub, identity);
    assert_eq!(claims.name, "Alice");
    assert_eq!(claims.video.room, room);
    assert_eq!(claims.exp as u64, exp);

    // Alice moves; the removal attempt against the (absent) LiveKit server
    // must not disturb the Mumble side. Then shut down gracefully.
    c.framed
        .send(
            proto::UserState {
                session: Some(5),
                channel_id: Some(0),
                ..Default::default()
            }
            .into(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    shutdown.cancel();
    let res = tokio::time::timeout(Duration::from_secs(15), bridge)
        .await
        .expect("bridge stops")
        .unwrap();
    assert!(res.is_ok(), "{res:?}");
}
