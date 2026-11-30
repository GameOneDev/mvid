//! End-to-end tests: a real `DevServer` on an ephemeral port, driven by
//! `mvid_mumble::Client` (the bridge's client) and by a raw framed client for
//! voice and protocol corner cases.

use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use mvid_devserver::audio::{self, InboundVoice, VoiceFormat};
use mvid_devserver::{DevServer, DevServerConfig, DevServerHandle, SessionAllocation};
use mvid_mumble::tokio_rustls::TlsConnector;
use mvid_mumble::tokio_rustls::client::TlsStream;
use mvid_mumble::{
    Client, ClientConfig, ClientEvent, ClientHandle, DisconnectReason, Identity, Message,
    MumbleCodec, ServerVerification, TextTarget, proto, tls,
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_util::codec::Framed;

const STEP: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(300);

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
}

async fn start(cfg: DevServerConfig) -> DevServerHandle {
    init_tracing();
    DevServer::start(cfg).await.expect("server start")
}

// ---------------------------------------------------------------------------
// mvid_mumble::Client helpers

struct TestClient {
    handle: ClientHandle,
    events: mpsc::Receiver<ClientEvent>,
    hash: String,
    session: u32,
}

fn client_config(server: &DevServerHandle, name: &str, identity: Identity) -> ClientConfig {
    let mut cfg = ClientConfig::new("127.0.0.1", server.port(), name, identity);
    cfg.server_pin = Some(server.cert_sha1().to_owned());
    cfg
}

async fn connect_cfg(cfg: ClientConfig) -> (ClientHandle, mpsc::Receiver<ClientEvent>) {
    Client::connect(cfg).await.expect("connect")
}

async fn connect(server: &DevServerHandle, name: &str) -> TestClient {
    let identity = Identity::generate(name, &[]).unwrap();
    let hash = identity.hash();
    let (handle, mut events) = connect_cfg(client_config(server, name, identity)).await;
    let ev = next_matching(&mut events, |e| matches!(e, ClientEvent::Synced { .. })).await;
    let ClientEvent::Synced { session, .. } = ev else {
        unreachable!()
    };
    TestClient {
        handle,
        events,
        hash,
        session,
    }
}

/// Waits for the next event matching `f`, skipping others. Panics on timeout
/// or if the connection ends first (unless `f` matches `Disconnected`).
async fn next_matching(
    rx: &mut mpsc::Receiver<ClientEvent>,
    mut f: impl FnMut(&ClientEvent) -> bool,
) -> ClientEvent {
    let fut = async {
        loop {
            let ev = rx.recv().await.expect("event channel closed");
            if f(&ev) {
                return ev;
            }
            if let ClientEvent::Disconnected { reason } = &ev {
                panic!("disconnected while waiting: {reason}");
            }
        }
    };
    tokio::time::timeout(STEP, fut)
        .await
        .expect("timed out waiting for event")
}

/// Asserts no event matching `f` arrives within `dur`.
async fn assert_no_event(
    rx: &mut mpsc::Receiver<ClientEvent>,
    dur: Duration,
    mut f: impl FnMut(&ClientEvent) -> bool,
) {
    let deadline = tokio::time::Instant::now() + dur;
    while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        assert!(!f(&ev), "unexpected event: {ev:?}");
    }
}

fn plugin_msg(receivers: Vec<u32>, data_id: &str, data: Vec<u8>) -> proto::PluginDataTransmission {
    proto::PluginDataTransmission {
        sender_session: None,
        receiver_sessions: receivers,
        data: Some(data),
        data_id: Some(data_id.to_owned()),
    }
}

fn is_plugin(ev: &ClientEvent) -> bool {
    matches!(ev, ClientEvent::PluginData { .. })
}

// ---------------------------------------------------------------------------
// Raw framed client (voice tests, pings, malformed input)

struct RawClient {
    framed: Framed<TlsStream<TcpStream>, MumbleCodec>,
    session: u32,
    /// Every message received up to and including `ServerSync`.
    initial: Vec<Message>,
}

fn legacy_version() -> proto::Version {
    proto::Version {
        version_v1: Some(mvid_mumble::msg::version::v1(1, 4, 0)),
        version_v2: None,
        release: Some("legacy-test".into()),
        os: None,
        os_version: None,
    }
}

impl RawClient {
    async fn connect(server: &DevServerHandle, name: &str, version: proto::Version) -> Self {
        let identity = Identity::generate(name, &[]).unwrap();
        let config = tls::client_config(
            &identity,
            ServerVerification::Pinned(server.cert_sha1().to_owned()),
        )
        .unwrap();
        let tcp = TcpStream::connect(server.local_addr()).await.unwrap();
        let stream = TlsConnector::from(config)
            .connect(tls::server_name("127.0.0.1").unwrap(), tcp)
            .await
            .unwrap();
        let mut framed = Framed::new(stream, MumbleCodec::new());
        framed.send(Message::Version(version)).await.unwrap();
        framed
            .send(Message::Authenticate(proto::Authenticate {
                username: Some(name.into()),
                opus: Some(true),
                ..Default::default()
            }))
            .await
            .unwrap();
        let mut me = Self {
            framed,
            session: 0,
            initial: Vec::new(),
        };
        loop {
            let m = me.next().await.expect("raw client: connection closed");
            let sync = match &m {
                Message::ServerSync(ss) => ss.session,
                _ => None,
            };
            me.initial.push(m);
            if let Some(s) = sync {
                me.session = s;
                return me;
            }
        }
    }

    async fn next(&mut self) -> Option<Message> {
        match tokio::time::timeout(STEP, self.framed.next()).await {
            Ok(Some(Ok(m))) => Some(m),
            Ok(_) => None,
            Err(_) => panic!("raw client: timed out"),
        }
    }

    async fn next_where(&mut self, mut f: impl FnMut(&Message) -> bool) -> Message {
        loop {
            let m = self.next().await.expect("raw client: connection closed");
            if f(&m) {
                return m;
            }
        }
    }

    async fn next_voice(&mut self) -> Bytes {
        let Message::UdpTunnel(b) = self
            .next_where(|m| matches!(m, Message::UdpTunnel(_)))
            .await
        else {
            unreachable!()
        };
        b
    }

    /// Asserts no voice packet arrives within [`QUIET`].
    async fn assert_no_voice(&mut self) {
        let deadline = tokio::time::Instant::now() + QUIET;
        while let Ok(r) = tokio::time::timeout_at(deadline, self.framed.next()).await {
            match r {
                Some(Ok(Message::UdpTunnel(b))) => panic!("unexpected voice packet {b:?}"),
                Some(Ok(_)) => {}
                _ => return,
            }
        }
    }

    async fn send(&mut self, m: impl Into<Message>) {
        self.framed.send(m.into()).await.unwrap();
    }
}

// ---------------------------------------------------------------------------
// tests

#[tokio::test]
async fn two_clients_see_each_other_with_hashes() {
    let server = start(DevServerConfig::for_tests()).await;
    let mut a = connect(&server, "alice").await;
    let b = connect(&server, "bob").await;
    assert_eq!((a.session, b.session), (1, 2));

    // Bob's initial state: channels and both users with the right hashes.
    let st = b.handle.state();
    let names: Vec<_> = st.channels.values().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Root", "Lobby", "Room A", "Room B"]);
    assert_eq!(st.channels[&1].parent, Some(0));
    assert_eq!(
        st.user(a.session).unwrap().hash.as_deref(),
        Some(a.hash.as_str())
    );
    assert_eq!(
        st.user(b.session).unwrap().hash.as_deref(),
        Some(b.hash.as_str())
    );
    assert_eq!(st.user(a.session).unwrap().name, "alice");
    assert_eq!(st.server_release.as_deref(), Some("mvid-devserver"));
    assert_eq!(st.server_version, Some((1, 5, 0)));
    assert_eq!(st.server.max_bandwidth, Some(558_000));
    assert_eq!(st.server.allow_html, Some(true));
    assert_eq!(st.server.message_length, Some(5000));

    // Alice is told about Bob.
    let ev = next_matching(&mut a.events, |e| {
        matches!(e, ClientEvent::UserUpdated { is_new: true, .. })
    })
    .await;
    let ClientEvent::UserUpdated { user, .. } = ev else {
        unreachable!()
    };
    assert_eq!(user.session, b.session);
    assert_eq!(user.hash.as_deref(), Some(b.hash.as_str()));

    let users = server.users();
    assert_eq!(users.len(), 2);
    assert_eq!(users[1].hash.as_deref(), Some(b.hash.as_str()));
    assert!(users[0].is_bot);
    server.shutdown().await;
}

#[tokio::test]
async fn channel_move_is_broadcast() {
    let server = start(DevServerConfig::for_tests()).await;
    let mut a = connect(&server, "alice").await;
    let mut b = connect(&server, "bob").await;

    b.handle.join_channel(2).await.unwrap();
    for rx in [&mut a.events, &mut b.events] {
        let ev = next_matching(rx, |e| {
            matches!(
                e,
                ClientEvent::UserUpdated {
                    previous_channel: Some(_),
                    ..
                }
            )
        })
        .await;
        let ClientEvent::UserUpdated {
            user,
            previous_channel,
            ..
        } = ev
        else {
            unreachable!()
        };
        assert_eq!(
            (user.session, user.channel_id, previous_channel),
            (b.session, 2, Some(0))
        );
    }
    assert_eq!(server.users()[1].channel_id, 2);

    // Non-existent channel: denied, nothing moves.
    b.handle.join_channel(99).await.unwrap();
    next_matching(&mut b.events, |e| {
        matches!(e, ClientEvent::PermissionDenied(_))
    })
    .await;
    assert_eq!(server.users()[1].channel_id, 2);

    // Moving somebody else: denied.
    b.handle
        .send(proto::UserState {
            session: Some(a.session),
            channel_id: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    next_matching(&mut b.events, |e| {
        matches!(e, ClientEvent::PermissionDenied(_))
    })
    .await;
    assert_eq!(server.users()[0].channel_id, 0);

    // Self mute/deaf broadcast.
    b.handle.set_self_mute_deaf(true, true).await.unwrap();
    let ev = next_matching(
        &mut a.events,
        |e| matches!(e, ClientEvent::UserUpdated { user, .. } if user.self_deaf),
    )
    .await;
    let ClientEvent::UserUpdated { user, .. } = ev else {
        unreachable!()
    };
    assert!(user.self_mute);
    server.shutdown().await;
}

#[tokio::test]
async fn plugin_data_is_stamped_and_targeted() {
    let server = start(DevServerConfig::for_tests()).await;
    let a = connect(&server, "alice").await;
    let mut b = connect(&server, "bob").await;
    let mut c = connect(&server, "carol").await;

    // Spoofed sender session and an unknown receiver: server stamps the real
    // sender and ignores the unknown session.
    let mut m = plugin_msg(
        vec![b.session, 999, b.session],
        "mvid/hello",
        b"hi bob".to_vec(),
    );
    m.sender_session = Some(c.session);
    a.handle.send(m).await.unwrap();
    let ev = next_matching(&mut b.events, is_plugin).await;
    let ClientEvent::PluginData {
        sender,
        receivers,
        data_id,
        data,
    } = ev
    else {
        unreachable!()
    };
    assert_eq!(sender, a.session);
    assert!(
        receivers.is_empty(),
        "receivers are cleared like Murmur does"
    );
    assert_eq!(data_id, "mvid/hello");
    assert_eq!(data, b"hi bob");
    // duplicate receiver entries are delivered once
    assert_no_event(&mut b.events, QUIET, is_plugin).await;

    // Carol was not a receiver. The next plugin message she sees must be this
    // marker.
    a.handle
        .send_plugin_data(vec![c.session], "mvid/marker", b"m".to_vec())
        .await
        .unwrap();
    let ev = next_matching(&mut c.events, is_plugin).await;
    let ClientEvent::PluginData {
        data_id, sender, ..
    } = ev
    else {
        unreachable!()
    };
    assert_eq!((data_id.as_str(), sender), ("mvid/marker", a.session));

    // Batch receivers.
    a.handle
        .send_plugin_data(vec![b.session, c.session], "mvid/state", b"s".to_vec())
        .await
        .unwrap();
    for rx in [&mut b.events, &mut c.events] {
        let ev = next_matching(rx, is_plugin).await;
        assert!(
            matches!(ev, ClientEvent::PluginData { ref data_id, .. } if data_id == "mvid/state")
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn oversize_plugin_data_is_dropped() {
    let server = start(DevServerConfig::for_tests()).await;
    let a = connect(&server, "alice").await;
    let mut b = connect(&server, "bob").await;

    a.handle
        .send(plugin_msg(vec![b.session], "mvid/big", vec![0u8; 1001]))
        .await
        .unwrap();
    a.handle
        .send(plugin_msg(vec![b.session], &"x".repeat(101), b"d".to_vec()))
        .await
        .unwrap();
    a.handle
        .send(proto::PluginDataTransmission {
            sender_session: None,
            receiver_sessions: vec![b.session],
            data: None,
            data_id: Some("mvid/nodata".into()),
        })
        .await
        .unwrap();
    // Exactly at the limits: delivered.
    a.handle
        .send(plugin_msg(
            vec![b.session],
            &"y".repeat(100),
            vec![1u8; 1000],
        ))
        .await
        .unwrap();

    let ev = next_matching(&mut b.events, is_plugin).await;
    let ClientEvent::PluginData { data_id, data, .. } = ev else {
        unreachable!()
    };
    assert_eq!(data_id.len(), 100);
    assert_eq!(data.len(), 1000);
    assert_no_event(&mut b.events, QUIET, is_plugin).await;
    server.shutdown().await;
}

#[tokio::test]
async fn plugin_data_rate_limit() {
    let cfg = DevServerConfig {
        plugin_message_limit: 1,
        plugin_message_burst: 1,
        ..DevServerConfig::for_tests()
    };
    let server = start(cfg).await;
    let a = connect(&server, "alice").await;
    let mut b = connect(&server, "bob").await;

    for i in 0..5u8 {
        a.handle
            .send_plugin_data(vec![b.session], "mvid/rl", vec![i])
            .await
            .unwrap();
    }
    let ev = next_matching(&mut b.events, is_plugin).await;
    assert!(matches!(ev, ClientEvent::PluginData { ref data, .. } if data == &[0]));
    assert_no_event(&mut b.events, Duration::from_millis(500), is_plugin).await;

    // One token drains per second.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    a.handle
        .send_plugin_data(vec![b.session], "mvid/rl", vec![42])
        .await
        .unwrap();
    a.handle
        .send_plugin_data(vec![b.session], "mvid/rl", vec![43])
        .await
        .unwrap();
    let ev = next_matching(&mut b.events, is_plugin).await;
    assert!(matches!(ev, ClientEvent::PluginData { ref data, .. } if data == &[42]));
    assert_no_event(&mut b.events, QUIET, is_plugin).await;

    // One token per message regardless of how many receivers it has.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let c = connect(&server, "carol").await;
    a.handle
        .send_plugin_data(vec![b.session, c.session], "mvid/rl", vec![7])
        .await
        .unwrap();
    let ev = next_matching(&mut b.events, is_plugin).await;
    assert!(matches!(ev, ClientEvent::PluginData { ref data, .. } if data == &[7]));
    server.shutdown().await;
}

#[tokio::test]
async fn long_root_description_needs_request_blob() {
    let long = format!("mvid:v1;h={};{}", "0".repeat(40), "padding ".repeat(20));
    assert!(long.encode_utf16().count() >= 128);
    let cfg = DevServerConfig {
        root_description: long.clone(),
        ..DevServerConfig::for_tests()
    };
    let server = start(cfg).await;
    let mut a = connect(&server, "alice").await;

    let root = a.handle.with_state(|s| s.root_channel().cloned()).unwrap();
    assert_eq!(root.description, None);
    assert_eq!(
        root.description_hash.as_deref(),
        Some(&mvid_mumble::description::blob_hash(&long)[..])
    );
    assert!(root.description_pending());

    a.handle.request_blob(vec![0]).await.unwrap();
    let ev = next_matching(
        &mut a.events,
        |e| matches!(e, ClientEvent::ChannelUpdated { channel, .. } if channel.id == 0),
    )
    .await;
    let ClientEvent::ChannelUpdated { channel, .. } = ev else {
        unreachable!()
    };
    assert_eq!(channel.description.as_deref(), Some(long.as_str()));
    assert!(!channel.description_pending());

    // Runtime change to a short description: sent inline.
    server.set_channel_description(0, "mvid:v1;h=abc").unwrap();
    let ev = next_matching(&mut a.events, |e| {
        matches!(
            e,
            ClientEvent::ChannelUpdated {
                description_changed: true,
                ..
            }
        )
    })
    .await;
    let ClientEvent::ChannelUpdated { channel, .. } = ev else {
        unreachable!()
    };
    assert_eq!(channel.description.as_deref(), Some("mvid:v1;h=abc"));

    // And back to a long one: hash only.
    server.set_channel_description(0, &long).unwrap();
    let ev = next_matching(&mut a.events, |e| {
        matches!(
            e,
            ClientEvent::ChannelUpdated {
                description_changed: true,
                ..
            }
        )
    })
    .await;
    let ClientEvent::ChannelUpdated { channel, .. } = ev else {
        unreachable!()
    };
    assert!(channel.description_pending());

    assert!(server.set_channel_description(42, "x").is_err());
    assert_eq!(server.channels()[0].description, long);
    server.shutdown().await;
}

#[tokio::test]
async fn duplicate_username_rejected_and_ghost_replaced() {
    let server = start(DevServerConfig::for_tests()).await;
    let alice_id = Identity::generate("alice", &[]).unwrap();
    let alice_pem = (alice_id.cert_pem(), alice_id.key_pem());
    let (_a, mut a_events) = connect_cfg(client_config(&server, "alice", alice_id)).await;
    next_matching(&mut a_events, |e| matches!(e, ClientEvent::Synced { .. })).await;

    // Different certificate, same name (case-insensitive): rejected.
    let other = Identity::generate("impostor", &[]).unwrap();
    let (_x, mut x_events) = connect_cfg(client_config(&server, "ALICE", other)).await;
    let ev = next_matching(&mut x_events, |e| matches!(e, ClientEvent::Rejected { .. })).await;
    assert!(matches!(
        ev,
        ClientEvent::Rejected {
            kind: Some(proto::reject::RejectType::UsernameInUse),
            ..
        }
    ));
    let ev = next_matching(&mut x_events, |e| {
        matches!(e, ClientEvent::Disconnected { .. })
    })
    .await;
    assert!(matches!(
        ev,
        ClientEvent::Disconnected {
            reason: DisconnectReason::Rejected { .. }
        }
    ));

    // Same certificate: the old ("ghost") session is kicked, the new one gets in.
    let same = Identity::from_pem(alice_pem.0.as_bytes(), alice_pem.1.as_bytes()).unwrap();
    let (_a2, mut a2_events) = connect_cfg(client_config(&server, "alice", same)).await;
    let ev = next_matching(&mut a2_events, |e| matches!(e, ClientEvent::Synced { .. })).await;
    assert!(
        matches!(ev, ClientEvent::Synced { session: 2, .. }),
        "{ev:?}"
    );
    let ev = tokio::time::timeout(STEP, async {
        loop {
            if let Some(ClientEvent::Disconnected { reason }) = a_events.recv().await {
                return reason;
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(ev, DisconnectReason::Kicked { .. }), "{ev:?}");
    assert_eq!(server.users().len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn wrong_password_rejected() {
    let cfg = DevServerConfig {
        password: Some("sesame".into()),
        ..DevServerConfig::for_tests()
    };
    let server = start(cfg).await;
    let mut c = client_config(&server, "alice", Identity::generate("a", &[]).unwrap());
    c.password = Some("nope".into());
    let (_h, mut ev) = connect_cfg(c).await;
    let e = next_matching(&mut ev, |e| matches!(e, ClientEvent::Rejected { .. })).await;
    assert!(matches!(
        e,
        ClientEvent::Rejected {
            kind: Some(proto::reject::RejectType::WrongServerPw),
            ..
        }
    ));

    let mut c = client_config(&server, "alice", Identity::generate("a", &[]).unwrap());
    c.password = Some("sesame".into());
    let (_h, mut ev) = connect_cfg(c).await;
    next_matching(&mut ev, |e| matches!(e, ClientEvent::Synced { .. })).await;
    server.shutdown().await;
}

#[tokio::test]
async fn disconnect_broadcasts_user_remove() {
    let server = start(DevServerConfig::for_tests()).await;
    let mut a = connect(&server, "alice").await;
    let b = connect(&server, "bob").await;
    next_matching(&mut a.events, |e| {
        matches!(e, ClientEvent::UserUpdated { is_new: true, .. })
    })
    .await;

    b.handle.disconnect().await;
    let ev = next_matching(&mut a.events, |e| {
        matches!(e, ClientEvent::UserRemoved { .. })
    })
    .await;
    let ClientEvent::UserRemoved { session, user, .. } = ev else {
        unreachable!()
    };
    assert_eq!(session, b.session);
    assert_eq!(user.unwrap().name, "bob");
    assert_eq!(server.users().len(), 1);

    // Murmur-style allocation: a freed id goes to the back of the queue.
    let c = connect(&server, "bob").await;
    assert_eq!(c.session, 3);
    server.shutdown().await;
}

#[tokio::test]
async fn lowest_free_allocation_reuses_session_ids() {
    let server = start(DevServerConfig {
        session_allocation: SessionAllocation::LowestFree,
        ..DevServerConfig::for_tests()
    })
    .await;
    let mut a = connect(&server, "alice").await;
    let b = connect(&server, "bob").await;
    assert_eq!((a.session, b.session), (1, 2));
    b.handle.disconnect().await;
    let ev = next_matching(&mut a.events, |e| {
        matches!(e, ClientEvent::UserRemoved { .. })
    })
    .await;
    assert!(
        matches!(ev, ClientEvent::UserRemoved { session: 2, .. }),
        "{ev:?}"
    );

    // The next user gets session 2 again; alice sees it as a new user.
    let c = connect(&server, "carol").await;
    assert_eq!(c.session, 2);
    let ev = next_matching(&mut a.events, |e| {
        matches!(e, ClientEvent::UserUpdated { .. })
    })
    .await;
    let ClientEvent::UserUpdated { user, is_new, .. } = ev else {
        unreachable!()
    };
    assert!(is_new);
    assert_eq!((user.session, user.name.as_str()), (2, "carol"));
    server.shutdown().await;
}

#[tokio::test]
async fn initial_state_starts_with_crypt_setup() {
    let server = start(DevServerConfig::for_tests()).await;
    let a = RawClient::connect(&server, "a", mvid_mumble::msg::version_message("raw")).await;
    let names: Vec<_> = a.initial.iter().map(|m| m.name().into_owned()).collect();
    assert_eq!(
        &names[..3],
        ["Version", "CryptSetup", "CodecVersion"],
        "{names:?}"
    );
    let Message::CryptSetup(cs) = &a.initial[1] else {
        unreachable!()
    };
    for part in [&cs.key, &cs.client_nonce, &cs.server_nonce] {
        assert_eq!(part.as_ref().map(Vec::len), Some(16));
    }
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_username_rejected_like_murmur() {
    let server = start(DevServerConfig::for_tests()).await;
    let (_h, mut ev) = connect_cfg(client_config(
        &server,
        "mvid bridge",
        Identity::generate("x", &[]).unwrap(),
    ))
    .await;
    let ev = next_matching(&mut ev, |e| matches!(e, ClientEvent::Rejected { .. })).await;
    assert!(
        matches!(
            ev,
            ClientEvent::Rejected {
                kind: Some(proto::reject::RejectType::InvalidUsername),
                ..
            }
        ),
        "{ev:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn kick_api_and_shutdown() {
    let server = start(DevServerConfig::for_tests()).await;
    let mut a = connect(&server, "alice").await;
    let mut b = connect(&server, "bob").await;
    assert!(server.kick(b.session, Some("bye")));
    assert!(!server.kick(b.session, None));
    let ev = tokio::time::timeout(STEP, async {
        loop {
            if let Some(ClientEvent::Disconnected { reason }) = b.events.recv().await {
                return reason;
            }
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(ev, DisconnectReason::Kicked { reason: Some(ref r), .. } if r == "bye"),
        "{ev:?}"
    );
    next_matching(&mut a.events, |e| {
        matches!(e, ClientEvent::UserRemoved { .. })
    })
    .await;

    server.shutdown().await;
    let ev = tokio::time::timeout(STEP, async {
        loop {
            if let Some(ClientEvent::Disconnected { reason }) = a.events.recv().await {
                return reason;
            }
        }
    })
    .await
    .unwrap();
    assert!(!matches!(ev, DisconnectReason::Local), "{ev:?}");
}

#[tokio::test]
async fn text_messages_are_relayed() {
    let server = start(DevServerConfig {
        channels: vec!["Lobby".into(), "Lobby/Sub".into()],
        ..DevServerConfig::for_tests()
    })
    .await;
    let mut a = connect(&server, "alice").await;
    let mut b = connect(&server, "bob").await;
    let mut c = connect(&server, "carol").await;
    c.handle.join_channel(2).await.unwrap();
    next_matching(
        &mut c.events,
        |e| matches!(e, ClientEvent::UserUpdated { user, .. } if user.channel_id == 2),
    )
    .await;

    let is_text = |e: &ClientEvent| matches!(e, ClientEvent::TextMessage { .. });
    a.handle
        .send_text(TextTarget::channel(0), "hello root")
        .await
        .unwrap();
    let ev = next_matching(&mut b.events, is_text).await;
    assert!(
        matches!(ev, ClientEvent::TextMessage { actor: Some(1), ref message, .. } if message == "hello root")
    );
    assert_no_event(&mut c.events, QUIET, is_text).await;
    assert_no_event(&mut a.events, Duration::from_millis(50), is_text).await;

    a.handle
        .send_text(
            TextTarget {
                trees: vec![1],
                ..Default::default()
            },
            "tree",
        )
        .await
        .unwrap();
    let ev = next_matching(&mut c.events, is_text).await;
    assert!(matches!(ev, ClientEvent::TextMessage { ref message, .. } if message == "tree"));

    a.handle
        .send_text(TextTarget::user(c.session), "pm")
        .await
        .unwrap();
    let ev = next_matching(&mut c.events, is_text).await;
    assert!(matches!(ev, ClientEvent::TextMessage { ref message, .. } if message == "pm"));
    assert_no_event(&mut b.events, QUIET, is_text).await;

    a.handle
        .send_text(TextTarget::channel(0), "x".repeat(5001))
        .await
        .unwrap();
    next_matching(&mut a.events, |e| {
        matches!(e, ClientEvent::PermissionDenied(_))
    })
    .await;
    server.shutdown().await;
}

#[tokio::test]
async fn voice_relay_protobuf_and_legacy() {
    let server = start(DevServerConfig::for_tests()).await;
    let v15 = mvid_mumble::msg::version_message("raw-test");
    let mut a = RawClient::connect(&server, "a", v15.clone()).await;
    let mut b = RawClient::connect(&server, "b", v15.clone()).await;
    let mut legacy = RawClient::connect(&server, "legacy", legacy_version()).await;
    let mut away = RawClient::connect(&server, "away", v15).await;
    away.send(proto::UserState {
        channel_id: Some(1),
        ..Default::default()
    })
    .await;
    away.next_where(|m| matches!(m, Message::UserState(us) if us.channel_id == Some(1)))
        .await;
    let formats: Vec<_> = server.users().iter().map(|u| u.voice_format).collect();
    assert_eq!(
        formats,
        [
            VoiceFormat::Protobuf,
            VoiceFormat::Protobuf,
            VoiceFormat::Legacy,
            VoiceFormat::Protobuf
        ]
    );

    // protobuf sender -> protobuf + legacy receivers in the same channel
    a.send(Message::UdpTunnel(audio::client_protobuf_packet(
        0, 7, b"opus!", false,
    )))
    .await;
    let (sender, v) =
        audio::parse_server_packet(&b.next_voice().await, VoiceFormat::Protobuf).unwrap();
    assert_eq!(sender, a.session);
    let InboundVoice::Opus(p) = v else {
        panic!("not opus")
    };
    assert_eq!(
        (p.frame_number, &p.opus_data[..], p.target),
        (7, &b"opus!"[..], 0)
    );
    let (sender, v) =
        audio::parse_server_packet(&legacy.next_voice().await, VoiceFormat::Legacy).unwrap();
    assert_eq!(sender, a.session);
    assert!(
        matches!(v, InboundVoice::Opus(ref p) if &p.opus_data[..] == b"opus!" && p.frame_number == 7)
    );

    // legacy sender -> protobuf receiver
    legacy
        .send(Message::UdpTunnel(audio::client_legacy_opus_packet(
            0, 9, b"leg", true,
        )))
        .await;
    let (sender, v) =
        audio::parse_server_packet(&a.next_voice().await, VoiceFormat::Protobuf).unwrap();
    assert_eq!(sender, legacy.session);
    assert!(
        matches!(v, InboundVoice::Opus(ref p) if &p.opus_data[..] == b"leg" && p.is_terminator)
    );
    let (sender, _) =
        audio::parse_server_packet(&b.next_voice().await, VoiceFormat::Protobuf).unwrap();
    assert_eq!(sender, legacy.session);

    // server loopback goes only back to the sender
    a.send(Message::UdpTunnel(audio::client_protobuf_packet(
        31, 8, b"echo", false,
    )))
    .await;
    let (sender, _) =
        audio::parse_server_packet(&a.next_voice().await, VoiceFormat::Protobuf).unwrap();
    assert_eq!(sender, a.session);

    // nobody else heard the loopback; the user in another channel heard nothing
    b.assert_no_voice().await;
    away.assert_no_voice().await;

    // self-muted users are not relayed; deafened users receive nothing
    b.send(proto::UserState {
        self_deaf: Some(true),
        ..Default::default()
    })
    .await;
    b.next_where(|m| matches!(m, Message::UserState(us) if us.self_deaf == Some(true)))
        .await;
    b.send(Message::UdpTunnel(audio::client_protobuf_packet(
        0, 1, b"muted", false,
    )))
    .await;
    a.send(Message::UdpTunnel(audio::client_protobuf_packet(
        0, 2, b"to-deaf", false,
    )))
    .await;
    let (_, v) =
        audio::parse_server_packet(&legacy.next_voice().await, VoiceFormat::Legacy).unwrap();
    assert!(matches!(v, InboundVoice::Opus(ref p) if &p.opus_data[..] == b"to-deaf"));
    a.assert_no_voice().await;
    b.assert_no_voice().await;
    server.shutdown().await;
}

#[tokio::test]
async fn ping_permission_query_and_malformed_input() {
    let server = start(DevServerConfig::for_tests()).await;
    let mut a = RawClient::connect(&server, "a", mvid_mumble::msg::version_message("raw")).await;

    // Garbage in a known message type is logged and ignored.
    a.send(Message::Unknown {
        ty: 9,
        bytes: Bytes::from_static(&[0xFF, 0xFF, 0xFF]),
    })
    .await;

    a.send(proto::Ping {
        timestamp: Some(42),
        ..Default::default()
    })
    .await;
    let Message::Ping(p) = a.next_where(|m| matches!(m, Message::Ping(_))).await else {
        unreachable!()
    };
    assert_eq!(
        (p.timestamp, p.good, p.late, p.lost),
        (Some(42), Some(0), Some(0), Some(0))
    );

    a.send(proto::PermissionQuery {
        channel_id: Some(2),
        ..Default::default()
    })
    .await;
    let Message::PermissionQuery(pq) = a
        .next_where(|m| matches!(m, Message::PermissionQuery(_)))
        .await
    else {
        unreachable!()
    };
    assert_eq!(pq.channel_id, Some(2));
    assert_eq!(pq.permissions, Some(mvid_devserver::perm::DEFAULT as u32));

    a.send(proto::UserStats {
        session: Some(a.session),
        ..Default::default()
    })
    .await;
    let Message::UserStats(st) = a.next_where(|m| matches!(m, Message::UserStats(_))).await else {
        unreachable!()
    };
    assert_eq!(st.version.and_then(|v| v.release).as_deref(), Some("raw"));

    // Long comment: broadcast as a hash, fetched with RequestBlob.
    let comment = "c".repeat(300);
    a.send(proto::UserState {
        comment: Some(comment.clone()),
        ..Default::default()
    })
    .await;
    let Message::UserState(us) = a.next_where(|m| matches!(m, Message::UserState(_))).await else {
        unreachable!()
    };
    assert!(us.comment.is_none() && us.comment_hash.is_some());
    a.send(proto::RequestBlob {
        session_comment: vec![a.session],
        ..Default::default()
    })
    .await;
    let Message::UserState(us) = a.next_where(|m| matches!(m, Message::UserState(_))).await else {
        unreachable!()
    };
    assert_eq!(us.comment.as_deref(), Some(comment.as_str()));
    server.shutdown().await;
}

#[tokio::test]
async fn idle_clients_are_dropped() {
    let server = start(DevServerConfig {
        idle_timeout_secs: 1,
        ..DevServerConfig::for_tests()
    })
    .await;
    let mut a = RawClient::connect(&server, "idle", mvid_mumble::msg::version_message("raw")).await;
    let closed = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match a.framed.next().await {
                Some(Ok(_)) => continue,
                _ => return,
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "idle client was not disconnected");
    assert!(server.users().is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn persistent_certificate_is_stable() {
    init_tracing();
    let dir = tempfile::tempdir().unwrap();
    let cfg = DevServerConfig {
        cert_dir: Some(dir.path().join("certs")),
        ..DevServerConfig::for_tests()
    };
    let s1 = DevServer::start(cfg.clone()).await.unwrap();
    let h1 = s1.cert_sha1().to_owned();
    s1.shutdown().await;
    let s2 = DevServer::start(cfg).await.unwrap();
    assert_eq!(s2.cert_sha1(), h1);
    assert_eq!(
        mvid_devserver::load_or_create_identity(&dir.path().join("certs"))
            .unwrap()
            .hash(),
        h1
    );
    // a client pinning the hash connects
    let a = connect(&s2, "alice").await;
    assert_eq!(a.session, 1);
    s2.shutdown().await;
}

#[tokio::test]
async fn default_channel_and_mumble_url() {
    let server = start(DevServerConfig {
        default_channel: Some("Room B".into()),
        ..DevServerConfig::for_tests()
    })
    .await;
    let a = connect(&server, "alice").await;
    assert_eq!(a.handle.with_state(|s| s.own_channel()), Some(3));
    assert_eq!(
        server.mumble_url(),
        format!("mumble://127.0.0.1:{}/", server.port())
    );
    server.shutdown().await;
}
