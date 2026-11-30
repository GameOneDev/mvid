//! Test B: Murmur's silent plugin-message rate limit.
//!
//! The devserver allows 1 plugin message per second with a burst of 1 (much
//! stricter than the plugin's pacer assumes). A large, multi-chunk reliable
//! signal (an SDP offer) must still arrive intact: dropped chunks are
//! retransmitted, the receiver reassembles across attempts and the pacer
//! backs off.

use std::time::{Duration, Instant};

use mvid_devserver::{DevServer, DevServerConfig};
use mvid_e2e::fake_app::FakeApp;
use mvid_e2e::init_tracing;
use mvid_e2e::node::{NodeOptions, PluginNode};
use mvid_proto::ipc::{AppToPlugin, PluginToApp};
use mvid_proto::{Signal, StreamKind};

const STEP: Duration = Duration::from_secs(20);
/// Generous bound for the whole offer exchange under the 1/s limit.
const OFFER_TIMEOUT: Duration = Duration::from_secs(60);

/// An SDP-like text that deflate cannot shrink much (pseudo-random tokens),
/// so it needs several 1000-byte plugin messages.
fn fake_sdp(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut s =
        String::from("v=0\r\no=- 4611731400430051336 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n");
    while s.len() < len {
        s.push_str("a=x-fingerprint:");
        for _ in 0..64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push(ALPHABET[(x % 64) as usize] as char);
        }
        s.push_str("\r\n");
    }
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_reliable_signal_survives_one_message_per_second() {
    init_tracing();
    mvid_mumble::tls::install_default_crypto_provider();
    let server = DevServer::start(DevServerConfig {
        plugin_message_limit: 1,
        plugin_message_burst: 1,
        ..DevServerConfig::for_tests()
    })
    .await
    .expect("devserver");

    // Production plugin configuration (pacer 2/s, burst 8: above this
    // server's limit, so it must adapt).
    let alice = PluginNode::start(&server, "alice", NodeOptions::default()).await;
    let bob = PluginNode::start(&server, "bob", NodeOptions::default()).await;
    let a_sess = alice.synced(STEP).await;
    let b_sess = bob.synced(STEP).await;
    let mut app_a = FakeApp::connect(&alice.launch_target()).await.unwrap();
    let mut app_b = FakeApp::connect(&bob.launch_target()).await.unwrap();

    // Presence must get through the limit too (probes are retried).
    let capable = |m: &PluginToApp, who: u32| match m {
        PluginToApp::Channel { users, .. } => users
            .iter()
            .any(|u| u.session == who && u.capable)
            .then_some(()),
        _ => None,
    };
    app_a
        .seen_or_wait(OFFER_TIMEOUT, "bob capable", |m| capable(m, b_sess))
        .await;
    app_b
        .seen_or_wait(OFFER_TIMEOUT, "alice capable", |m| capable(m, a_sess))
        .await;

    let sdp = fake_sdp(4000);
    let sent_before = alice.api.sent().len();
    let started = Instant::now();
    app_a
        .send(&AppToPlugin::Send {
            req: 9,
            to: vec![b_sess],
            signal: Signal::Offer {
                sid: 42,
                kind: StreamKind::Screen,
                sdp: sdp.clone(),
            },
            reliable: true,
        })
        .await;
    let msg_id = app_a
        .wait_for(STEP, "Queued", |m| match m {
            PluginToApp::Queued { req: 9, msg_id } => Some(*msg_id),
            PluginToApp::SendRejected { req: 9, reason } => panic!("rejected: {reason}"),
            _ => None,
        })
        .await;
    let got = app_b
        .wait_for(OFFER_TIMEOUT, "the offer", |m| match m {
            PluginToApp::Signal {
                from,
                from_hash,
                signal: Signal::Offer { sid: 42, kind, sdp },
                ..
            } => {
                assert_eq!(*from, a_sess);
                assert_eq!(from_hash, &alice.hash);
                assert_eq!(*kind, StreamKind::Screen);
                Some(sdp.clone())
            }
            _ => None,
        })
        .await;
    let took = started.elapsed();
    assert_eq!(got, sdp, "offer corrupted");

    let chunks = mvid_proto::frame::chunk(
        &mvid_proto::frame::encode_signal(&Signal::Offer {
            sid: 42,
            kind: StreamKind::Screen,
            sdp: sdp.clone(),
        })
        .unwrap(),
        1,
        true,
    )
    .unwrap()
    .len();
    let sig_packets = alice.api.sent()[sent_before..]
        .iter()
        .filter(|(_, id, _)| id == "mvid/sig")
        .count();
    eprintln!(
        "offer: {} bytes, {chunks} chunks, {sig_packets} mvid/sig packets sent, delivered after {took:?}",
        sdp.len()
    );
    assert!(
        chunks >= 3,
        "offer should need several plugin messages, got {chunks}"
    );
    assert!(
        sig_packets > chunks,
        "expected retransmissions under the 1/s limit ({sig_packets} packets for {chunks} chunks)"
    );

    // The sender eventually sees no failure for this message (bob ACKs
    // through the same limit). Give the ACK time to arrive, then make sure no
    // SendFailed was reported for it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Some(PluginToApp::SendFailed { msg_id: id, .. }) =
            app_a.recv(Duration::from_millis(500)).await
        {
            assert_ne!(id, msg_id, "offer reported as failed although it arrived");
        }
    }

    alice.shutdown().await;
    bob.shutdown().await;
    server.shutdown().await;
}
