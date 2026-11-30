//! In-process loopback tests: a tiny TLS Mumble "server" built from this
//! crate's server-side pieces, and the real `Client`.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mvid_mumble::{
    Client, ClientConfig, ClientEvent, DisconnectReason, Identity, Message, Timeouts, description,
    msg, proto, server, tls,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

const STEP: Duration = Duration::from_secs(10);

type ServerConn = server::AcceptedClient<TcpStream>;

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
}

struct TestServer {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    identity: Identity,
}

impl TestServer {
    async fn new() -> Self {
        let identity = Identity::generate("test-server", &["localhost".into()]).unwrap();
        let acceptor = TlsAcceptor::from(tls::server_config(&identity).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self {
            listener,
            acceptor,
            identity,
        }
    }

    fn port(&self) -> u16 {
        self.listener.local_addr().unwrap().port()
    }

    async fn accept(&self) -> ServerConn {
        let (sock, _) = self.listener.accept().await.unwrap();
        server::accept(&self.acceptor, sock, STEP).await.unwrap()
    }
}

async fn recv(conn: &mut ServerConn) -> Message {
    tokio::time::timeout(STEP, conn.framed.next())
        .await
        .expect("server recv timed out")
        .expect("eof")
        .unwrap()
}

/// Receives the next non-Ping message (answering pings like Murmur does).
async fn recv_non_ping(conn: &mut ServerConn) -> Message {
    loop {
        match recv(conn).await {
            Message::Ping(p) => conn.framed.send(Message::Ping(p)).await.unwrap(),
            m => return m,
        }
    }
}

async fn next_event(rx: &mut tokio::sync::mpsc::Receiver<ClientEvent>) -> ClientEvent {
    tokio::time::timeout(STEP, rx.recv())
        .await
        .expect("client event timed out")
        .expect("event channel closed")
}

fn client_config(port: u16, server: &TestServer) -> (ClientConfig, Identity) {
    let id = Identity::generate("bot", &[]).unwrap();
    let mut cfg = ClientConfig::new("127.0.0.1", port, "mvid-bridge", id.clone());
    cfg.server_pin = Some(server.identity.hash().to_uppercase());
    cfg.version = "mvid-test 1".into();
    (cfg, id)
}

#[tokio::test]
async fn full_handshake_events_and_plugin_data() {
    init_tracing();
    let srv = TestServer::new().await;
    let (cfg, client_id) = client_config(srv.port(), &srv);
    let client_hash = client_id.hash();
    let long_desc = "x".repeat(300);

    let server_task = {
        let client_hash = client_hash.clone();
        let long_desc = long_desc.clone();
        tokio::spawn(async move {
            let mut c = srv.accept().await;
            assert_eq!(c.cert_hash.as_deref(), Some(client_hash.as_str()));

            let Message::Version(v) = recv(&mut c).await else {
                panic!("expected Version")
            };
            assert_eq!(v.version_v1, Some((1 << 16) | (5 << 8)));
            assert_eq!(v.version_v2, Some((1u64 << 48) | (5u64 << 32)));
            assert_eq!(v.release.as_deref(), Some("mvid-test 1"));
            assert!(v.os.is_some());

            let Message::Authenticate(a) = recv(&mut c).await else {
                panic!("expected Authenticate")
            };
            assert_eq!(a.username.as_deref(), Some("mvid-bridge"));
            assert_eq!(a.client_type, Some(1));
            assert_eq!(a.opus, Some(true));
            assert_eq!(a.password, None);

            let mut root = proto::ChannelState {
                channel_id: Some(0),
                name: Some("Root".into()),
                ..Default::default()
            };
            description::set_channel_description(&mut root, "mvid:v1;h=abc");
            let mut child = proto::ChannelState {
                channel_id: Some(1),
                parent: Some(0),
                name: Some("Games".into()),
                ..Default::default()
            };
            description::set_channel_description(&mut child, &long_desc);
            assert!(child.description.is_none() && child.description_hash.is_some());

            let initial: Vec<Message> = vec![
                Message::Version(msg::version_message("test-server")),
                Message::CryptSetup(proto::CryptSetup::default()),
                Message::CodecVersion(proto::CodecVersion {
                    alpha: 0,
                    beta: 0,
                    prefer_alpha: true,
                    opus: Some(true),
                }),
                root.into(),
                child.into(),
                proto::UserState {
                    session: Some(2),
                    name: Some("alice".into()),
                    channel_id: Some(0),
                    hash: Some("aa".repeat(20)),
                    ..Default::default()
                }
                .into(),
                proto::UserState {
                    session: Some(3),
                    name: Some("mvid-bridge".into()),
                    channel_id: Some(0),
                    hash: Some(client_hash.clone()),
                    ..Default::default()
                }
                .into(),
                Message::UdpTunnel(bytes::Bytes::from_static(b"voice-junk")),
                proto::ServerSync {
                    session: Some(3),
                    welcome_text: Some("hi".into()),
                    ..Default::default()
                }
                .into(),
                proto::ServerConfig {
                    allow_html: Some(true),
                    message_length: Some(5000),
                    ..Default::default()
                }
                .into(),
                proto::PluginDataTransmission {
                    sender_session: Some(2),
                    receiver_sessions: vec![3],
                    data: Some(vec![1, 2, 3]),
                    data_id: Some("mvid/hello".into()),
                }
                .into(),
            ];
            for m in initial {
                c.framed.feed(m).await.unwrap();
            }
            c.framed.flush().await.unwrap();

            // The client answers with plugin data, self mute/deaf and a blob request.
            let Message::PluginDataTransmission(pd) = recv_non_ping(&mut c).await else {
                panic!("expected PluginDataTransmission")
            };
            assert_eq!(pd.sender_session, None);
            assert_eq!(pd.receiver_sessions, vec![2]);
            assert_eq!(pd.data_id.as_deref(), Some("mvid/bridge-hello"));
            assert_eq!(pd.data.as_deref(), Some(&b"hello back"[..]));

            let Message::UserState(us) = recv_non_ping(&mut c).await else {
                panic!("expected UserState")
            };
            assert_eq!(
                (us.session, us.self_mute, us.self_deaf),
                (Some(3), Some(true), Some(true))
            );
            c.framed
                .send(
                    proto::UserState {
                        session: Some(3),
                        self_mute: Some(true),
                        self_deaf: Some(true),
                        ..Default::default()
                    }
                    .into(),
                )
                .await
                .unwrap();

            let Message::RequestBlob(rb) = recv_non_ping(&mut c).await else {
                panic!("expected RequestBlob")
            };
            assert_eq!(rb.channel_description, vec![1]);
            c.framed
                .send(description::description_blob_reply(1, &long_desc).into())
                .await
                .unwrap();

            // Move alice, then remove her.
            c.framed
                .send(
                    proto::UserState {
                        session: Some(2),
                        channel_id: Some(1),
                        ..Default::default()
                    }
                    .into(),
                )
                .await
                .unwrap();
            c.framed
                .send(
                    proto::UserRemove {
                        session: 2,
                        reason: Some("bye".into()),
                        ..Default::default()
                    }
                    .into(),
                )
                .await
                .unwrap();

            // Wait until the client closes.
            loop {
                match tokio::time::timeout(STEP, c.framed.next())
                    .await
                    .expect("client did not close")
                {
                    None | Some(Err(_)) => break,
                    Some(Ok(Message::Ping(p))) => {
                        let _ = c.framed.send(Message::Ping(p)).await;
                    }
                    Some(Ok(_)) => {}
                }
            }
        })
    };

    let (handle, mut rx) = Client::connect(cfg).await.unwrap();
    assert_eq!(next_event(&mut rx).await, ClientEvent::Connected);

    // Initial state, in wire order, before Synced.
    let ClientEvent::ChannelUpdated {
        channel,
        is_new: true,
        ..
    } = next_event(&mut rx).await
    else {
        panic!()
    };
    assert_eq!(
        (
            channel.id,
            channel.name.as_str(),
            channel.description.as_deref()
        ),
        (0, "Root", Some("mvid:v1;h=abc"))
    );
    let ClientEvent::ChannelUpdated { channel, .. } = next_event(&mut rx).await else {
        panic!()
    };
    assert_eq!(channel.parent, Some(0));
    assert!(channel.description_pending());
    let ClientEvent::UserUpdated {
        user,
        is_new: true,
        previous_channel: None,
    } = next_event(&mut rx).await
    else {
        panic!()
    };
    assert_eq!((user.session, user.name.as_str()), (2, "alice"));
    assert_eq!(user.hash, Some("aa".repeat(20)));
    let ClientEvent::UserUpdated { user, .. } = next_event(&mut rx).await else {
        panic!()
    };
    assert_eq!(user.hash.as_deref(), Some(client_hash.as_str()));
    // (The mirror may already be ahead of the event stream; only event order is checked.)

    assert_eq!(
        next_event(&mut rx).await,
        ClientEvent::Synced {
            session: 3,
            welcome_text: Some("hi".into())
        }
    );
    assert_eq!(handle.session(), Some(3));

    let ev = next_event(&mut rx).await;
    assert_eq!(
        ev,
        ClientEvent::PluginData {
            sender: 2,
            receivers: vec![3],
            data_id: "mvid/hello".into(),
            data: vec![1, 2, 3]
        }
    );

    let st = handle.state();
    assert!(st.synced);
    assert_eq!(st.own_user().unwrap().name, "mvid-bridge");
    assert_eq!(st.users.len(), 2);
    assert_eq!(st.server.allow_html, Some(true));
    assert_eq!(st.server_version, Some((1, 5, 0)));
    assert_eq!(st.users_in_channel(0).len(), 2);

    // Limits are enforced locally.
    assert!(
        handle
            .send_plugin_data(vec![2], "mvid/x", vec![0u8; 1001])
            .await
            .is_err()
    );
    assert!(
        handle
            .send_plugin_data(vec![2], "x".repeat(101), vec![])
            .await
            .is_err()
    );

    handle
        .send_plugin_data(vec![2], "mvid/bridge-hello", b"hello back".to_vec())
        .await
        .unwrap();
    handle.set_self_mute_deaf(true, true).await.unwrap();
    let ClientEvent::UserUpdated {
        user,
        is_new: false,
        ..
    } = next_event(&mut rx).await
    else {
        panic!()
    };
    assert!(user.self_mute && user.self_deaf);

    let pending: Vec<u32> = handle.with_state(|s| {
        s.channels
            .values()
            .filter(|c| c.description_pending())
            .map(|c| c.id)
            .collect()
    });
    assert_eq!(pending, vec![1]);
    handle.request_blob(pending).await.unwrap();
    let ClientEvent::ChannelUpdated {
        channel,
        description_changed: true,
        ..
    } = next_event(&mut rx).await
    else {
        panic!()
    };
    assert_eq!(channel.description.as_deref(), Some(long_desc.as_str()));

    let ClientEvent::UserUpdated {
        user,
        previous_channel,
        is_new: false,
    } = next_event(&mut rx).await
    else {
        panic!()
    };
    assert_eq!(
        (user.session, user.channel_id, previous_channel),
        (2, 1, Some(0))
    );
    assert_eq!(user.name, "alice", "partial update must keep the name");

    let ClientEvent::UserRemoved {
        session,
        user,
        reason,
        ..
    } = next_event(&mut rx).await
    else {
        panic!()
    };
    assert_eq!((session, reason.as_deref()), (2, Some("bye")));
    assert_eq!(user.unwrap().channel_id, 1);
    assert!(handle.state().user(2).is_none());

    handle.disconnect().await;
    assert!(handle.is_closed());
    assert_eq!(
        next_event(&mut rx).await,
        ClientEvent::Disconnected {
            reason: DisconnectReason::Local
        }
    );
    assert!(rx.recv().await.is_none());
    assert!(matches!(
        handle.send_plugin_data(vec![2], "mvid/x", vec![]).await,
        Err(mvid_mumble::Error::Closed)
    ));

    server_task.await.unwrap();
}

#[tokio::test]
async fn wrong_pin_fails_handshake() {
    init_tracing();
    let srv = TestServer::new().await;
    let (mut cfg, _) = client_config(srv.port(), &srv);
    cfg.server_pin = Some("00".repeat(20));
    let server_task = tokio::spawn(async move {
        let (sock, _) = srv.listener.accept().await.unwrap();
        assert!(server::accept(&srv.acceptor, sock, STEP).await.is_err());
    });
    let err = Client::connect(cfg).await.unwrap_err();
    assert!(matches!(err, mvid_mumble::Error::Io(_)), "{err:?}");
    server_task.await.unwrap();
}

#[tokio::test]
async fn accept_any_connects_and_reject_is_reported() {
    init_tracing();
    let srv = TestServer::new().await;
    let (mut cfg, _) = client_config(srv.port(), &srv);
    cfg.server_pin = None;
    cfg.accept_invalid_server_cert = true;
    let server_task = tokio::spawn(async move {
        let mut c = srv.accept().await;
        let _ = recv(&mut c).await;
        let _ = recv(&mut c).await;
        c.framed
            .send(
                proto::Reject {
                    r#type: Some(proto::reject::RejectType::WrongUserPw as i32),
                    reason: Some("Wrong password".into()),
                }
                .into(),
            )
            .await
            .unwrap();
        // Murmur closes after Reject; give the client a moment to read first.
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    let (_handle, mut rx) = Client::connect(cfg).await.unwrap();
    assert_eq!(next_event(&mut rx).await, ClientEvent::Connected);
    let kind = Some(proto::reject::RejectType::WrongUserPw);
    assert_eq!(
        next_event(&mut rx).await,
        ClientEvent::Rejected {
            reason: "Wrong password".into(),
            kind
        }
    );
    assert_eq!(
        next_event(&mut rx).await,
        ClientEvent::Disconnected {
            reason: DisconnectReason::Rejected {
                reason: "Wrong password".into(),
                kind
            }
        }
    );
    server_task.await.unwrap();
}

#[tokio::test]
async fn idle_timeout_and_pings() {
    init_tracing();
    let srv = TestServer::new().await;
    let (mut cfg, _) = client_config(srv.port(), &srv);
    cfg.timeouts = Timeouts {
        connect: STEP,
        ping_interval: Duration::from_millis(100),
        idle: Duration::from_millis(600),
    };
    let server_task = tokio::spawn(async move {
        let mut c = srv.accept().await;
        let _ = recv(&mut c).await; // Version
        let _ = recv(&mut c).await; // Authenticate
        // Read pings but never answer: the client must time out.
        let mut pings = 0;
        while let Ok(Some(Ok(m))) = tokio::time::timeout(STEP, c.framed.next()).await {
            if let Message::Ping(p) = m {
                assert!(p.timestamp.is_some());
                pings += 1;
            }
        }
        pings
    });
    let (_handle, mut rx) = Client::connect(cfg).await.unwrap();
    assert_eq!(next_event(&mut rx).await, ClientEvent::Connected);
    assert_eq!(
        next_event(&mut rx).await,
        ClientEvent::Disconnected {
            reason: DisconnectReason::Timeout
        }
    );
    let pings = server_task.await.unwrap();
    assert!(pings >= 3, "expected several pings, got {pings}");
}

#[tokio::test]
async fn kicked_and_dropping_handles() {
    init_tracing();
    let srv = TestServer::new().await;
    let port = srv.port();
    let (cfg, _) = client_config(port, &srv);
    let (cfg2, _) = client_config(port, &srv);
    let server_task = tokio::spawn(async move {
        // Connection 1: kick.
        let mut c = srv.accept().await;
        let _ = recv(&mut c).await;
        let _ = recv(&mut c).await;
        c.framed
            .send(
                proto::UserState {
                    session: Some(5),
                    name: Some("bot".into()),
                    channel_id: Some(0),
                    ..Default::default()
                }
                .into(),
            )
            .await
            .unwrap();
        c.framed
            .send(
                proto::ServerSync {
                    session: Some(5),
                    ..Default::default()
                }
                .into(),
            )
            .await
            .unwrap();
        c.framed
            .send(
                proto::UserRemove {
                    session: 5,
                    actor: Some(1),
                    reason: Some("go away".into()),
                    ban: Some(false),
                }
                .into(),
            )
            .await
            .unwrap();
        while let Ok(Some(Ok(_))) = tokio::time::timeout(STEP, c.framed.next()).await {}

        // Connection 2: client drops all handles -> connection closes.
        let mut c = srv.accept().await;
        let mut closed = false;
        while let Ok(next) = tokio::time::timeout(STEP, c.framed.next()).await {
            if !matches!(next, Some(Ok(_))) {
                closed = true;
                break;
            }
        }
        assert!(closed, "client should close when all handles are dropped");
    });

    let (_h, mut rx) = Client::connect(cfg).await.unwrap();
    let mut last = None;
    while let Some(ev) = tokio::time::timeout(STEP, rx.recv()).await.unwrap() {
        last = Some(ev);
    }
    assert_eq!(
        last,
        Some(ClientEvent::Disconnected {
            reason: DisconnectReason::Kicked {
                reason: Some("go away".into()),
                actor: Some(1),
                ban: false
            }
        })
    );

    let (h2, mut rx2) = Client::connect(cfg2).await.unwrap();
    assert_eq!(next_event(&mut rx2).await, ClientEvent::Connected);
    drop(h2);
    assert_eq!(
        next_event(&mut rx2).await,
        ClientEvent::Disconnected {
            reason: DisconnectReason::Local
        }
    );
    server_task.await.unwrap();
}

/// A consumer that stops draining events blocks reading, but keepalive pings
/// continue, and `disconnect()` still returns promptly with `Disconnected`
/// delivered last.
#[tokio::test]
async fn stalled_consumer_keeps_pinging_and_disconnects() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    init_tracing();
    let srv = TestServer::new().await;
    let (mut cfg, _) = client_config(srv.port(), &srv);
    cfg.timeouts = Timeouts {
        connect: STEP,
        ping_interval: Duration::from_millis(100),
        idle: Duration::from_secs(30),
    };
    let flood = mvid_mumble::client::EVENT_CHANNEL_CAPACITY + 500;
    let flooded = Arc::new(AtomicBool::new(false));
    let server_task = {
        let flooded = flooded.clone();
        tokio::spawn(async move {
            let mut c = srv.accept().await;
            let _ = recv(&mut c).await; // Version
            let _ = recv(&mut c).await; // Authenticate
            let (mut tx, mut rx) = c.framed.split();
            let done = flooded.clone();
            let sender = tokio::spawn(async move {
                for i in 0..flood {
                    let tm = proto::TextMessage {
                        actor: Some(1),
                        message: format!("m{i}"),
                        ..Default::default()
                    };
                    tx.feed(Message::TextMessage(tm)).await.unwrap();
                }
                tx.flush().await.unwrap();
                done.store(true, Ordering::SeqCst);
                tx // keep the write half open
            });
            let mut pings_after_flood = 0;
            while let Ok(Some(Ok(m))) = tokio::time::timeout(STEP, rx.next()).await {
                if matches!(m, Message::Ping(_)) && flooded.load(Ordering::SeqCst) {
                    pings_after_flood += 1;
                }
            }
            drop(sender);
            pings_after_flood
        })
    };

    let (handle, mut rx) = Client::connect(cfg).await.unwrap();
    // Never read events while the server floods us.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        flooded.load(Ordering::SeqCst),
        "server could not send the flood"
    );

    let t = std::time::Instant::now();
    handle.disconnect().await;
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "disconnect took {:?}",
        t.elapsed()
    );
    tokio::time::timeout(STEP, handle.closed())
        .await
        .expect("closed() hung");

    let pings = server_task.await.unwrap();
    assert!(
        pings >= 5,
        "expected keepalive pings while the consumer stalled, got {pings}"
    );

    let mut count = 0;
    let mut last = None;
    while let Some(ev) = tokio::time::timeout(STEP, rx.recv())
        .await
        .expect("events hung")
    {
        count += 1;
        last = Some(ev);
    }
    assert!(
        count <= mvid_mumble::client::EVENT_CHANNEL_CAPACITY + 1,
        "{count} events"
    );
    assert_eq!(
        last,
        Some(ClientEvent::Disconnected {
            reason: DisconnectReason::Local
        })
    );
}
