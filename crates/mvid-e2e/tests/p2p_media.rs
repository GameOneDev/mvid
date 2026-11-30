//! Test C: full P2P media path.
//!
//! Two real `mvid-app` controllers (exactly what `mvid-app --headless` runs:
//! `mvid_app::core::spawn`) connect over the real IPC socket to two real
//! plugin workers, which signal over real Mumble plugin data through
//! `mvid-devserver` (Murmur's 4/s burst 15 limit). Alice publishes the test
//! pattern as her screen, with the `--test-tone` as its computer audio; bob is
//! started with `--watch <alice>:screen` and must decode frames and the
//! stereo tone over a direct WebRTC connection (host candidates only).

use std::time::{Duration, Instant};

use mvid_app::config::Config;
use mvid_app::core::{self, CoreOptions, PluginStatus, UiCommand};
use mvid_app::media::TileKey;
use mvid_app::media::audio::{SAMPLE_RATE, goertzel_power};
use mvid_app::media::audio_playback::StreamGain;
use mvid_devserver::{DevServer, DevServerConfig};
use mvid_e2e::node::{NodeOptions, PluginNode};
use mvid_e2e::{init_tracing, wait_until};
use mvid_proto::StreamKind;
use mvid_proto::launch::LaunchTarget;

const STEP: Duration = Duration::from_secs(20);

fn app_config() -> Config {
    Config {
        ice_servers: Vec::new(), // host candidates only, no STUN
        p2p_consent: true,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_apps_stream_test_pattern_over_p2p() {
    init_tracing();
    mvid_mumble::tls::install_default_crypto_provider();
    let server = DevServer::start(DevServerConfig::for_tests())
        .await
        .expect("devserver");
    let alice = PluginNode::start(&server, "alice", NodeOptions::default()).await;
    let bob = PluginNode::start(&server, "bob", NodeOptions::default()).await;
    let a_sess = alice.synced(STEP).await;
    let _b_sess = bob.synced(STEP).await;

    let started = Instant::now();
    let app_a = core::spawn(CoreOptions {
        launch: Some(alice.launch_target()),
        forwarded: None,
        config: app_config(),
        config_path: None,
        test_pattern: true,
        test_tone: true,
        share_on_start: true,
        log_stats: false,
        headless: false,
        updates: None,
        discovery_dir: None,
    });
    // As if the plugin launched bob's app from a "Watch" action.
    let app_b = core::spawn(CoreOptions {
        launch: Some(LaunchTarget {
            watch: Some((a_sess, StreamKind::Screen)),
            ..bob.launch_target()
        }),
        forwarded: None,
        config: app_config(),
        config_path: None,
        test_pattern: false,
        test_tone: false,
        share_on_start: false,
        log_stats: false,
        headless: false,
        updates: None,
        discovery_dir: None,
    });

    // Keep what bob receives for the frequency check, but do not play it
    // out loud on the test machine.
    let tile = TileKey::remote(a_sess, StreamKind::Screen);
    app_b.shared.audio.set_recording(SAMPLE_RATE as usize);
    app_b.shared.audio.set_gain(
        tile,
        StreamGain {
            volume: 1.0,
            muted: true,
        },
    );

    // Both apps authenticated with their plugin.
    for (app, who) in [(&app_a, "alice"), (&app_b, "bob")] {
        wait_until(STEP, &format!("{who}'s app connected"), || {
            matches!(app.shared.vm.lock().plugin, PluginStatus::Connected { .. }).then_some(())
        })
        .await;
    }

    let deadline = Instant::now() + Duration::from_secs(45);
    let mut received = 0;
    while Instant::now() < deadline {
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
    let took = started.elapsed();
    if received < 10 {
        let vb = app_b.shared.vm.lock();
        let va = app_a.shared.vm.lock();
        panic!(
            "bob's app decoded only {received} frames in {took:?}\n\
             bob: plugin={:?} users={:?} watches={:?} messages={:?}\n\
             alice: plugin={:?} sharing={} viewers={} messages={:?}\n\
             alice chat: {:?}\nbob chat: {:?}",
            vb.plugin,
            vb.users,
            vb.watches,
            vb.messages,
            va.plugin,
            va.sharing_screen,
            va.viewers,
            va.messages,
            alice.logs(),
            bob.logs(),
        );
    }
    eprintln!("bob decoded {received} frames {took:?} after both apps started");
    {
        let vm = app_b.shared.vm.lock();
        assert_eq!(vm.mode, "P2P");
        assert!(vm.watches.contains_key(&(a_sess, StreamKind::Screen)));
        // Bob's roster (from his plugin) shows alice sharing.
        assert!(
            vm.users
                .iter()
                .any(|u| u.session == a_sess && u.capable && u.app && u.screen)
        );
    }
    assert_eq!(app_a.shared.vm.lock().viewers, 1);

    // The tone arrives with the picture: > 100 frames (1 s), the right
    // level, 440 Hz left and 660 Hz right.
    let meter = wait_until(STEP, "bob plays alice's screen audio", || {
        app_b.shared.audio.meter(tile).filter(|m| m.frames() > 150)
    })
    .await;
    assert!(meter.rms() > 0.1, "rms {}", meter.rms());
    let rec = app_b.shared.audio.recorded(tile);
    let l440 = goertzel_power(&rec, 2, 0, SAMPLE_RATE, 440.0);
    let l660 = goertzel_power(&rec, 2, 0, SAMPLE_RATE, 660.0);
    let r440 = goertzel_power(&rec, 2, 1, SAMPLE_RATE, 440.0);
    let r660 = goertzel_power(&rec, 2, 1, SAMPLE_RATE, 660.0);
    assert!(
        l440 > 10.0 * l660 && r660 > 10.0 * r440 && l440 > 10.0 * r440,
        "not the stereo test tone: left 440={l440} 660={l660}, right 440={r440} 660={r660}"
    );
    // Both sides know the share has audio (state message through Mumble).
    assert!(app_a.shared.vm.lock().screen_audio);
    wait_until(STEP, "bob's roster shows alice's screen audio", || {
        app_b
            .shared
            .vm
            .lock()
            .users
            .iter()
            .any(|u| u.session == a_sess && u.screen_audio)
            .then_some(())
    })
    .await;
    assert!(
        bob.logs()
            .iter()
            .any(|l| l.contains("alice started sharing")),
        "bob's chat log: {:?}",
        bob.logs()
    );

    // Bob stops watching; alice's viewer count drops (Unwatch through Mumble).
    app_b
        .cmd
        .send(UiCommand::Unwatch {
            session: a_sess,
            kind: StreamKind::Screen,
        })
        .unwrap();
    wait_until(STEP, "alice's viewer count back to 0", || {
        (app_a.shared.vm.lock().viewers == 0).then_some(())
    })
    .await;
    // ... and his app stops receiving (and playing) her audio.
    assert!(!app_b.shared.audio.is_playing(tile));

    // Mumble exits on alice's side: her app is told and quits.
    let mut alice = alice;
    assert!(alice.unload_plugin().await);
    tokio::time::timeout(STEP, app_a.task)
        .await
        .expect("alice's app quits after the plugin shut down")
        .unwrap();

    app_b.cmd.send(UiCommand::Quit).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), app_b.task).await;
    alice.shutdown().await;
    bob.shutdown().await;
    server.shutdown().await;
}
