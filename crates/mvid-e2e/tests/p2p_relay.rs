//! P2P relaying end to end: four real `mvid-app` controllers on four real
//! plugin workers, signalling over real Mumble plugin data through
//! `mvid-devserver` (ephemeral port).
//!
//! Alice shares the test pattern (with the test tone) and serves at most one
//! direct viewer. Bob, carol and dave watch her screen (relaying on,
//! capacity 2), staggered so bob connects first: bob watches directly, carol
//! and dave are redirected to bob, who re-publishes alice's stream. Then
//! bob's app quits: carol and dave re-route by themselves (one directly, the
//! other through that one) without a failure message. The plugin is the
//! unchanged one: relay messages travel as opaque `Answer` payloads.

use std::time::{Duration, Instant};

use mvid_app::config::Config;
use mvid_app::core::{self, CoreHandle, CoreOptions, PluginStatus, UiCommand};
use mvid_app::media::TileKey;
use mvid_app::media::audio_playback::StreamGain;
use mvid_app::p2p::WatchState;
use mvid_devserver::{DevServer, DevServerConfig};
use mvid_e2e::node::{NodeOptions, PluginNode};
use mvid_e2e::{init_tracing, wait_until};
use mvid_proto::StreamKind;
use mvid_proto::launch::LaunchTarget;

const STEP: Duration = Duration::from_secs(30);
const SCREEN: StreamKind = StreamKind::Screen;

fn config(max_viewers: usize) -> Config {
    Config {
        ice_servers: Vec::new(), // host candidates only, no STUN
        p2p_consent: true,
        p2p_max_viewers: max_viewers,
        p2p_relay: true,
        p2p_relay_capacity: 2,
        ..Default::default()
    }
}

fn spawn_viewer(node: &PluginNode, origin: u32) -> CoreHandle {
    let app = core::spawn(CoreOptions {
        launch: Some(LaunchTarget {
            watch: Some((origin, SCREEN)),
            ..node.launch_target()
        }),
        forwarded: None,
        config: config(4),
        config_path: None,
        test_pattern: false,
        test_tone: false,
        share_on_start: false,
        log_stats: false,
        headless: false,
        updates: None,
        discovery_dir: None,
    });
    // Receive the tone, but do not play it out loud on the test machine.
    app.shared.audio.set_gain(
        TileKey::remote(origin, SCREEN),
        StreamGain {
            volume: 1.0,
            muted: true,
        },
    );
    app
}

/// Frames received on `tile` (0 when none).
fn frames(app: &CoreHandle, tile: TileKey) -> u64 {
    app.shared.frames.get(tile).map_or(0, |f| f.received)
}

fn state(app: &CoreHandle, origin: u32) -> (Option<WatchState>, Option<u32>) {
    let vm = app.shared.vm.lock();
    (
        vm.watches.get(&(origin, SCREEN)).cloned(),
        vm.watch_via.get(&(origin, SCREEN)).copied(),
    )
}

fn dump(apps: &[(&str, &CoreHandle)], nodes: &[&PluginNode]) -> String {
    let mut s = String::new();
    for (who, app) in apps {
        let vm = app.shared.vm.lock();
        s.push_str(&format!(
            "{who}: plugin={:?} watches={:?} via={:?} relaying={:?} viewers={} relayed={} \
             messages={:?}\n",
            vm.plugin,
            vm.watches,
            vm.watch_via,
            vm.relaying,
            vm.viewers,
            vm.relayed_viewers,
            vm.messages
        ));
    }
    for n in nodes {
        s.push_str(&format!("chat: {:?}\n", n.logs()));
    }
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn viewers_relay_and_recover_when_the_relay_quits() {
    init_tracing();
    mvid_mumble::tls::install_default_crypto_provider();
    let server = DevServer::start(DevServerConfig::for_tests())
        .await
        .expect("devserver");
    let alice = PluginNode::start(&server, "alice", NodeOptions::default()).await;
    let bob = PluginNode::start(&server, "bob", NodeOptions::default()).await;
    let carol = PluginNode::start(&server, "carol", NodeOptions::default()).await;
    let dave = PluginNode::start(&server, "dave", NodeOptions::default()).await;
    let a = alice.synced(STEP).await;
    let b = bob.synced(STEP).await;
    let c = carol.synced(STEP).await;
    let d = dave.synced(STEP).await;
    let tile = TileKey::remote(a, SCREEN);

    let app_a = core::spawn(CoreOptions {
        launch: Some(alice.launch_target()),
        forwarded: None,
        config: config(1),
        config_path: None,
        test_pattern: true,
        test_tone: true,
        share_on_start: true,
        log_stats: false,
        headless: false,
        updates: None,
        discovery_dir: None,
    });
    wait_until(STEP, "alice's app connected", || {
        matches!(
            app_a.shared.vm.lock().plugin,
            PluginStatus::Connected { .. }
        )
        .then_some(())
    })
    .await;

    // Bob first: he gets alice's only direct slot.
    let app_b = spawn_viewer(&bob, a);
    let nodes = [&alice, &bob, &carol, &dave];
    let started = Instant::now();
    let ok = tokio::time::timeout(Duration::from_secs(60), async {
        while frames(&app_b, tile) < 10 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(
        ok.is_ok(),
        "bob got no frames\n{}",
        dump(&[("alice", &app_a), ("bob", &app_b)], &nodes)
    );
    eprintln!("bob watches directly after {:?}", started.elapsed());
    assert_eq!(state(&app_b, a).1, None);

    // Carol and dave: alice is full, so both go through bob.
    let app_c = spawn_viewer(&carol, a);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let app_d = spawn_viewer(&dave, a);
    let apps = || {
        [
            ("alice", &app_a),
            ("bob", &app_b),
            ("carol", &app_c),
            ("dave", &app_d),
        ]
    };
    let ok = tokio::time::timeout(Duration::from_secs(90), async {
        while frames(&app_c, tile) < 10 || frames(&app_d, tile) < 10 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    assert!(
        ok.is_ok(),
        "carol/dave did not receive relayed frames (carol {}, dave {})\n{}",
        frames(&app_c, tile),
        frames(&app_d, tile),
        dump(&apps(), &nodes)
    );
    eprintln!(
        "carol and dave watch through bob after {:?}",
        started.elapsed()
    );
    for (who, app) in [("carol", &app_c), ("dave", &app_d)] {
        assert_eq!(
            state(app, a),
            (Some(WatchState::Connected), Some(b)),
            "{who}\n{}",
            dump(&apps(), &nodes)
        );
        let f = app.shared.frames.get(tile).unwrap();
        assert_eq!((f.width, f.height), (1280, 720), "{who}: relayed size");
    }
    assert_eq!(app_a.shared.vm.lock().viewers, 1);
    wait_until(STEP, "bob relays to carol and dave", || {
        let vm = app_b.shared.vm.lock();
        let mut to = vm.relaying.get(&(a, SCREEN)).cloned().unwrap_or_default();
        to.sort_unstable();
        let mut want = vec![c, d];
        want.sort_unstable();
        (to == want).then_some(())
    })
    .await;
    // Alice learns about her relayed viewers from their Status.
    wait_until(
        Duration::from_secs(60),
        "alice counts 2 relayed viewers",
        || (app_a.shared.vm.lock().relayed_viewers == 2).then_some(()),
    )
    .await;
    // The relayed screen audio arrives too.
    wait_until(STEP, "carol plays alice's relayed screen audio", || {
        app_c.shared.audio.meter(tile).filter(|m| m.frames() > 100)
    })
    .await;

    // Bob's app quits (sends Bye to alice and to his children).
    app_b.cmd.send(UiCommand::Quit).unwrap();
    tokio::time::timeout(STEP, app_b.task)
        .await
        .expect("bob's app quits")
        .unwrap();
    let recovered = tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let (sc, vc) = state(&app_c, a);
            let (sd, vd) = state(&app_d, a);
            let moved = vc != Some(b) && vd != Some(b);
            if moved
                && sc == Some(WatchState::Connected)
                && sd == Some(WatchState::Connected)
                && frames(&app_c, tile) >= 10
                && frames(&app_d, tile) >= 10
            {
                return (vc, vd);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    let Ok((vc, vd)) = recovered else {
        panic!(
            "carol/dave did not recover after bob quit\n{}",
            dump(
                &[("alice", &app_a), ("carol", &app_c), ("dave", &app_d)],
                &nodes
            )
        );
    };
    eprintln!(
        "recovered after bob quit: carol via {vc:?}, dave via {vd:?} ({:?})",
        started.elapsed()
    );
    // One directly from alice, the other through that one.
    assert!(
        (vc.is_none() && vd == Some(c)) || (vd.is_none() && vc == Some(d)),
        "carol via {vc:?}, dave via {vd:?}"
    );
    assert_eq!(app_a.shared.vm.lock().viewers, 1);
    for (who, app) in [("carol", &app_c), ("dave", &app_d)] {
        let vm = app.shared.vm.lock();
        assert!(
            !vm.messages
                .iter()
                .any(|m| m.contains("failed") || m.contains("too many")),
            "{who} showed a failure: {:?}",
            vm.messages
        );
    }

    for app in [app_a, app_c, app_d] {
        let _ = app.cmd.send(UiCommand::Quit);
        let _ = tokio::time::timeout(STEP, app.task).await;
    }
}
