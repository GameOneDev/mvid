//! P2P relaying with real libwebrtc in one process: the origin publishes the
//! test pattern with room for one direct viewer; the relay watches it
//! directly; the newcomer is rejected, probes, is redirected to the relay and
//! must decode the origin's frames, re-encoded by the relay, on the origin's
//! tile. Signals are wired directly between three `P2pManager`s (no plugin).
//! Host candidates only, offline.
//!
//! Also the ship gate of the SDP capability attribute: an SDP carrying
//! `a=x-mvid-relay:...` must parse and be answerable by libwebrtc as an old
//! app (which does not strip it) would.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use livekit::webrtc::prelude::{SdpType, SessionDescription, VideoBuffer, VideoResolution};
use mvid_app::media::source::LocalVideo;
use mvid_app::media::test_pattern::TestPattern;
use mvid_app::media::{FrameSink, TileKey};
use mvid_app::p2p::{
    BackendEvent, DirectPolicy, P2pConfig, P2pEvent, P2pManager, P2pOutput, PeerBackend, Role,
    SessionKey, WatchState,
};
use mvid_app::rtc::{RtcBackend, RtcSettings};
use mvid_proto::relay::{SdpRelayAttr, add_sdp_relay_attr, parse_sdp_relay_attr};
use mvid_proto::{Signal, StreamKind};
use parking_lot::Mutex;
use tokio::sync::mpsc;

const ORIGIN: u32 = 101;
const RELAY: u32 = 202;
const NEWCOMER: u32 = 303;
const W: u32 = 640;
const H: u32 = 360;

#[derive(Default)]
struct CountingSink {
    frames: Mutex<Vec<(TileKey, u32, u32)>>,
}

impl FrameSink for CountingSink {
    fn on_frame(&self, tile: TileKey, buffer: &dyn VideoBuffer) {
        self.frames
            .lock()
            .push((tile, buffer.width(), buffer.height()));
    }
    fn on_end(&self, _tile: TileKey) {}
}

struct Node {
    m: P2pManager<RtcBackend>,
    rx: mpsc::UnboundedReceiver<BackendEvent>,
    sink: Arc<CountingSink>,
}

fn node(id: u32, max_viewers: usize) -> Node {
    let (tx, rx) = mpsc::unbounded_channel();
    let sink = Arc::new(CountingSink::default());
    let backend = RtcBackend::new(
        RtcSettings {
            ice_servers: Vec::new(),
            gather_timeout: Duration::from_millis(1500),
        },
        tokio::runtime::Handle::current(),
        tx,
        sink.clone(),
    );
    let mut m = P2pManager::new(
        backend,
        P2pConfig {
            max_viewers,
            policy: DirectPolicy::Allowed,
            relay: true,
            relay_capacity: 2,
            ..Default::default()
        },
        u64::from(id),
    );
    m.set_local_session(Some(id));
    Node { m, rx, sink }
}

/// Deliver all outputs; returns (node, event) pairs and every signal sent.
/// A signal as delivered: (from, to, signal).
type Sent = (u32, u32, Signal);

fn pump(nodes: &mut BTreeMap<u32, Node>) -> (Vec<(u32, P2pEvent)>, Vec<Sent>) {
    let mut events = Vec::new();
    let mut sent = Vec::new();
    loop {
        let mut queue = Vec::new();
        for (&id, n) in nodes.iter_mut() {
            n.m.handle_timeout(Instant::now());
            while let Some(o) = n.m.poll_output() {
                match o {
                    P2pOutput::Event(e) => events.push((id, e)),
                    P2pOutput::Send { to, signal }
                    | P2pOutput::Unreliable { to, signal }
                    | P2pOutput::Reply { to, signal }
                    | P2pOutput::RelayReply { to, signal }
                    | P2pOutput::HeldReply { to, signal } => queue.push((id, to, signal)),
                }
            }
        }
        if queue.is_empty() {
            return (events, sent);
        }
        for (from, to, signal) in queue {
            if let Some(n) = nodes.get_mut(&to) {
                n.m.on_signal(from, &signal, Instant::now());
            }
            sent.push((from, to, signal));
        }
    }
}

/// Run until `done` or the deadline; fails on any failed/rejected watch.
async fn run_until(
    nodes: &mut BTreeMap<u32, Node>,
    sent_all: &mut Vec<Sent>,
    secs: u64,
    mut done: impl FnMut(&BTreeMap<u32, Node>) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        let (events, sent) = pump(nodes);
        sent_all.extend(sent);
        for (id, e) in events {
            if let P2pEvent::Watch { state, .. } = &e {
                assert!(
                    !matches!(state, WatchState::Failed(_) | WatchState::Rejected(_)),
                    "{id}: watch failed: {state:?}"
                );
            }
        }
        if done(nodes) {
            return true;
        }
        for n in nodes.values_mut() {
            while let Ok(ev) = n.rx.try_recv() {
                n.m.on_backend_event(ev);
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    false
}

fn frames_of(n: &Node, tile: TileKey) -> usize {
    n.sink
        .frames
        .lock()
        .iter()
        .filter(|(t, w, h)| *t == tile && *w == W && *h == H)
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_forwards_origin_stream_to_newcomer() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mvid_app=info".into()),
        )
        .with_test_writer()
        .try_init();

    let mut nodes = BTreeMap::new();
    nodes.insert(ORIGIN, node(ORIGIN, 1));
    nodes.insert(RELAY, node(RELAY, 4));
    nodes.insert(NEWCOMER, node(NEWCOMER, 4));

    let pattern = TestPattern::new(W, H, 30);
    let origin_sink = nodes[&ORIGIN].sink.clone();
    let mut local = LocalVideo::start(
        StreamKind::Screen,
        "test pattern",
        VideoResolution {
            width: W,
            height: H,
        },
        Some(origin_sink),
        move |out, stop| pattern.run(out, stop),
    )
    .expect("start test pattern");
    {
        let o = nodes.get_mut(&ORIGIN).unwrap();
        o.m.backend_mut()
            .set_local_track(StreamKind::Screen, Some(local.track()));
        o.m.set_sharing(StreamKind::Screen, true);
    }
    let tile = TileKey::remote(ORIGIN, StreamKind::Screen);
    let mut sent = Vec::new();

    // The relay watches directly.
    nodes
        .get_mut(&RELAY)
        .unwrap()
        .m
        .watch(ORIGIN, StreamKind::Screen, Instant::now());
    assert!(
        run_until(&mut nodes, &mut sent, 20, |n| frames_of(&n[&RELAY], tile)
            >= 5)
        .await,
        "relay never received the origin's frames"
    );

    // The newcomer: origin full -> reject -> probe -> redirect -> relay.
    nodes
        .get_mut(&NEWCOMER)
        .unwrap()
        .m
        .watch(ORIGIN, StreamKind::Screen, Instant::now());
    let ok = run_until(&mut nodes, &mut sent, 30, |n| {
        frames_of(&n[&NEWCOMER], tile) >= 10
    })
    .await;
    assert!(
        ok,
        "newcomer decoded only {} relayed frames",
        frames_of(&nodes[&NEWCOMER], tile)
    );
    let n = &nodes[&NEWCOMER];
    assert_eq!(n.m.watch_via(ORIGIN, StreamKind::Screen), Some(RELAY));
    let r = &nodes[&RELAY];
    assert!(r.m.backend().has_relay_hub(tile));
    assert_eq!(r.m.backend().relay_peers(tile), vec![NEWCOMER]);
    assert_eq!(r.m.relay_count(), 1);
    assert_eq!(nodes[&ORIGIN].m.viewer_count(), 1);
    // Our own stream's stats/encoder views do not include relay peers.
    assert!(
        r.m.backend()
            .stats_sources(TileKey::local(StreamKind::Screen))
            .is_empty()
    );
    // The newcomer's stats for the tile come from its connection to the relay.
    let sources = n.m.backend().stats_sources(tile);
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].0, RELAY);

    // Ship gate: the offers we sent carry the attribute, and libwebrtc
    // parses and answers such an SDP unchanged (what an old app does).
    let offer = sent
        .iter()
        .find_map(|(f, t, s)| match s {
            Signal::Offer { sdp, .. } if *f == ORIGIN && *t == RELAY => Some(sdp.clone()),
            _ => None,
        })
        .expect("origin's offer");
    assert_eq!(
        parse_sdp_relay_attr(&offer),
        Some(SdpRelayAttr {
            cap: 1,
            depth: None
        }),
        "while sharing, at most one relay slot is advertised: {offer}"
    );
    let relay_offer = sent
        .iter()
        .find_map(|(f, t, s)| match s {
            Signal::Offer { sdp, .. } if *f == RELAY && *t == NEWCOMER => Some(sdp.clone()),
            _ => None,
        })
        .expect("relay's offer");
    assert_eq!(
        parse_sdp_relay_attr(&relay_offer).and_then(|a| a.depth),
        Some(2)
    );
    SessionDescription::parse(&offer, SdpType::Offer).expect("libwebrtc parses the attribute");
    let extended = add_sdp_relay_attr(
        &offer,
        SdpRelayAttr {
            cap: 8,
            depth: Some(3),
        },
    )
    .replace(";cap=8", ";cap=8;future=1");
    SessionDescription::parse(&extended, SdpType::Offer).expect("parses with unknown parts");
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut legacy = RtcBackend::new(
        RtcSettings {
            ice_servers: Vec::new(),
            gather_timeout: Duration::from_millis(300),
        },
        tokio::runtime::Handle::current(),
        tx,
        Arc::new(CountingSink::default()),
    );
    let key = SessionKey {
        peer: ORIGIN,
        sid: 77,
        role: Role::Viewer,
    };
    legacy.create_answer(key, ORIGIN, StreamKind::Screen, &extended);
    match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
        Ok(Some(BackendEvent::LocalSdp { sdp, .. })) => {
            assert!(sdp.contains("m=video"), "{sdp}");
        }
        other => panic!("old-app answer to an SDP with the attribute failed: {other:?}"),
    }
    legacy.close(key);

    // The relay stops watching: the newcomer re-routes to the origin, whose
    // direct slot is free now, and keeps receiving.
    nodes
        .get_mut(&RELAY)
        .unwrap()
        .m
        .unwatch(ORIGIN, StreamKind::Screen);
    let before = frames_of(&nodes[&NEWCOMER], tile);
    let ok = run_until(&mut nodes, &mut sent, 30, |n| {
        frames_of(&n[&NEWCOMER], tile) >= before + 10
            && n[&NEWCOMER]
                .m
                .watch_via(ORIGIN, StreamKind::Screen)
                .is_none()
    })
    .await;
    assert!(ok, "newcomer did not recover through the origin");
    assert!(!nodes[&RELAY].m.backend().has_relay_hub(tile));
    local.stop();
}
