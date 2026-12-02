//! Two real libwebrtc peers in one process, negotiated by two `P2pManager`s
//! whose signals are wired directly to each other (no plugin). The sharer
//! publishes the synthetic test pattern; the viewer must decode frames of the
//! expected resolution. Host candidates only (no STUN/TURN), so this runs
//! offline and without any permission prompts.

use std::sync::Arc;
use std::time::{Duration, Instant};

use livekit::webrtc::prelude::{VideoBuffer, VideoResolution};
use mvid_app::media::source::LocalVideo;
use mvid_app::media::test_pattern::TestPattern;
use mvid_app::media::{FrameSink, Owner, TileKey};
use mvid_app::p2p::{
    DirectPolicy, P2pConfig, P2pEvent, P2pManager, P2pOutput, PeerBackend, WatchState,
};
use mvid_app::rtc::{RtcBackend, RtcSettings};
use mvid_proto::StreamKind;
use parking_lot::Mutex;
use tokio::sync::mpsc;

const SHARER: u32 = 101;
const VIEWER: u32 = 202;
const W: u32 = 640;
const H: u32 = 360;

#[derive(Default)]
struct CountingSink {
    frames: Mutex<Vec<(TileKey, u32, u32)>>,
    ended: Mutex<Vec<TileKey>>,
}

impl FrameSink for CountingSink {
    fn on_frame(&self, tile: TileKey, buffer: &dyn VideoBuffer) {
        self.frames
            .lock()
            .push((tile, buffer.width(), buffer.height()));
    }
    fn on_end(&self, tile: TileKey) {
        self.ended.lock().push(tile);
    }
}

/// Deliver every pending output of `from` to `to`; returns UI events.
fn pump<A: PeerBackend, B: PeerBackend>(
    from: &mut P2pManager<A>,
    from_id: u32,
    to: &mut P2pManager<B>,
    to_id: u32,
) -> Vec<P2pEvent> {
    let mut events = Vec::new();
    while let Some(o) = from.poll_output() {
        match o {
            P2pOutput::Send { to: dest, signal }
            | P2pOutput::Unreliable { to: dest, signal }
            | P2pOutput::RelayReply { to: dest, signal }
            | P2pOutput::Reply { to: dest, signal }
            | P2pOutput::HeldReply { to: dest, signal } => {
                assert_eq!(dest, to_id, "signal addressed to unexpected peer");
                to.on_signal(from_id, &signal, Instant::now());
            }
            P2pOutput::Event(e) => events.push(e),
        }
    }
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p2p_loopback_receives_test_pattern() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mvid_app=info".into()),
        )
        .with_test_writer()
        .try_init();

    let handle = tokio::runtime::Handle::current();
    let settings = RtcSettings {
        ice_servers: Vec::new(), // host candidates only
        gather_timeout: Duration::from_millis(1500),
    };
    let (s_tx, mut s_rx) = mpsc::unbounded_channel();
    let (v_tx, mut v_rx) = mpsc::unbounded_channel();
    let sharer_sink = Arc::new(CountingSink::default());
    let viewer_sink = Arc::new(CountingSink::default());

    let mut sharer = P2pManager::new(
        RtcBackend::new(settings.clone(), handle.clone(), s_tx, sharer_sink.clone()),
        P2pConfig {
            policy: DirectPolicy::Allowed,
            ..Default::default()
        },
        1,
    );
    let mut viewer = P2pManager::new(
        RtcBackend::new(settings, handle.clone(), v_tx, viewer_sink.clone()),
        P2pConfig {
            policy: DirectPolicy::Allowed,
            ..Default::default()
        },
        2,
    );

    let pattern = TestPattern::new(W, H, 30);
    let mut local = LocalVideo::start(
        StreamKind::Screen,
        "test pattern",
        VideoResolution {
            width: W,
            height: H,
        },
        Some(sharer_sink.clone()),
        move |out, stop| pattern.run(out, stop),
    )
    .expect("start test pattern");
    sharer
        .backend_mut()
        .set_local_track(StreamKind::Screen, Some(local.track()));
    sharer.set_sharing(StreamKind::Screen, true);

    viewer.watch(SHARER, StreamKind::Screen, Instant::now());

    let deadline = Instant::now() + Duration::from_secs(20);
    let expected_tile = TileKey::remote(SHARER, StreamKind::Screen);
    let mut connected = false;
    let mut ok_frames = 0usize;
    let mut changed_early = false;
    while Instant::now() < deadline {
        let events = pump(&mut viewer, VIEWER, &mut sharer, SHARER);
        if !changed_early && sharer.backend().peer_count() > 0 {
            // The sharer just started its offer (the encodings do not exist
            // until its local description is set): a settings change now
            // must not be overwritten by the offer task.
            changed_early = true;
            use mvid_app::settings::{Quality, ScreenContent, preset};
            sharer.backend_mut().set_send_params(
                StreamKind::Screen,
                preset(StreamKind::Screen, Quality::Balanced, ScreenContent::Text),
            );
        }
        for e in events {
            if let P2pEvent::Watch { state, .. } = &e {
                assert!(
                    !matches!(state, WatchState::Failed(_) | WatchState::Rejected(_)),
                    "watch failed: {state:?}"
                );
                if *state == WatchState::Connected {
                    connected = true;
                }
            }
        }
        pump(&mut sharer, SHARER, &mut viewer, VIEWER);
        tokio::select! {
            Some(ev) = s_rx.recv() => sharer.on_backend_event(ev),
            Some(ev) = v_rx.recv() => viewer.on_backend_event(ev),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        ok_frames = viewer_sink
            .frames
            .lock()
            .iter()
            .filter(|(t, w, h)| *t == expected_tile && *w == W && *h == H)
            .count();
        if connected && ok_frames >= 10 {
            break;
        }
    }

    let all = viewer_sink.frames.lock().len();
    assert!(connected, "viewer never connected");
    assert!(
        ok_frames >= 10,
        "expected >= 10 frames of {W}x{H}, got {ok_frames} matching of {all} total"
    );
    // The local preview tile was fed too.
    assert!(
        sharer_sink
            .frames
            .lock()
            .iter()
            .any(|(t, _, _)| t.owner == Owner::Local)
    );

    // Encoder settings: the values set while the offer was being made
    // (Balanced, replacing the Auto defaults) were applied when the session
    // was negotiated, and a change applies live to the running sender.
    use livekit::webrtc::rtp_parameters::DegradationPreference;
    use mvid_app::settings::{Codec, Quality, ScreenContent, preset};
    assert!(changed_early);
    assert_eq!(
        sharer.backend().sender_limits(StreamKind::Screen),
        vec![(
            Some(1_500_000),
            Some(15.0),
            Some(DegradationPreference::MaintainResolution)
        )]
    );
    let saver = preset(StreamKind::Screen, Quality::DataSaver, ScreenContent::Text);
    sharer
        .backend_mut()
        .set_send_params(StreamKind::Screen, saver);
    assert_eq!(
        sharer.backend().sender_limits(StreamKind::Screen),
        vec![(
            Some(800_000),
            Some(10.0),
            Some(DegradationPreference::MaintainResolution)
        )]
    );

    // Stats: libwebrtc's report parses and summarizes on both sides.
    let now = Instant::now();
    let sources = viewer.backend().stats_sources(expected_tile);
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].0, SHARER);
    let report = sources[0].1.get_stats().await.expect("viewer stats");
    let (inbound, _) = mvid_app::stats::summarize(&report, None, now);
    assert!(!inbound.outbound);
    assert_eq!((inbound.width, inbound.height), (W, H), "{inbound:?}");
    assert!(inbound.path.starts_with("host"), "{inbound:?}");
    // Screen shares prefer VP9 when this build can encode it.
    let want = if mvid_app::rtc::encodable_codecs().contains(&Codec::Vp9) {
        "VP9"
    } else {
        "VP8"
    };
    assert_eq!(inbound.codec, want, "{inbound:?}");
    let sources = sharer
        .backend()
        .stats_sources(TileKey::local(StreamKind::Screen));
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].0, VIEWER);
    let report = sources[0].1.get_stats().await.expect("sharer stats");
    let (outbound, _) = mvid_app::stats::summarize(&report, None, now);
    assert!(outbound.outbound);
    assert!(outbound.width > 0, "{outbound:?}");
    assert_eq!(outbound.codec, want);
    assert!(
        !mvid_app::stats::format_lines(&outbound).is_empty(),
        "{outbound:?}"
    );

    // Tear down: viewer unwatches, sharer gets Unwatch and closes.
    viewer.unwatch(SHARER, StreamKind::Screen);
    pump(&mut viewer, VIEWER, &mut sharer, SHARER);
    assert_eq!(sharer.viewer_count(), 0);
    assert_eq!(viewer.backend().peer_count(), 0);
    assert_eq!(sharer.backend().peer_count(), 0);
    assert!(viewer_sink.ended.lock().contains(&expected_tile));
    local.stop();
}

/// Screen-share audio over P2P: the sharer adds the `--test-tone` audio
/// (440 Hz left, 660 Hz right) next to the test pattern; the viewer must
/// receive and decode it as stereo (each tone on its own channel, so a mono
/// downmix would fail), with the sender capped at 128 kbps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p2p_loopback_carries_stereo_screen_audio() {
    use mvid_app::media::audio::{SAMPLE_RATE, goertzel_power, rms_peak_f32};
    use mvid_app::media::audio_capture::{ScreenAudio, ScreenAudioOptions};
    use mvid_app::media::audio_playback::AudioPlayback;

    let handle = tokio::runtime::Handle::current();
    let settings = RtcSettings {
        ice_servers: Vec::new(),
        gather_timeout: Duration::from_millis(1500),
    };
    let (s_tx, mut s_rx) = mpsc::unbounded_channel();
    let (v_tx, mut v_rx) = mpsc::unbounded_channel();
    let sink = Arc::new(CountingSink::default());
    let playback = AudioPlayback::new();
    // 0.5 s of stereo.
    playback.set_recording(SAMPLE_RATE as usize);
    // Decoded and measured, but not played out loud on the test machine.
    playback.set_gain(
        TileKey::remote(SHARER, StreamKind::Screen),
        mvid_app::media::audio_playback::StreamGain {
            volume: 1.0,
            muted: true,
        },
    );

    let mut sharer = P2pManager::new(
        RtcBackend::new(settings.clone(), handle.clone(), s_tx, sink.clone()),
        P2pConfig {
            policy: DirectPolicy::Allowed,
            ..Default::default()
        },
        3,
    );
    let mut viewer_backend = RtcBackend::new(settings, handle.clone(), v_tx, sink.clone());
    viewer_backend.set_audio_playback(playback.clone());
    let mut viewer = P2pManager::new(
        viewer_backend,
        P2pConfig {
            policy: DirectPolicy::Allowed,
            ..Default::default()
        },
        4,
    );

    let audio = ScreenAudio::start(
        ScreenAudioOptions {
            mumble_pid: None,
            test_tone: true,
            selection: None,
        },
        Arc::new(|_| {}),
    )
    .expect("screen audio");
    let pattern = TestPattern::new(W, H, 30);
    let mut local = LocalVideo::start(
        StreamKind::Screen,
        "test pattern",
        VideoResolution {
            width: W,
            height: H,
        },
        None,
        move |out, stop| pattern.run(out, stop),
    )
    .expect("start test pattern");
    sharer
        .backend_mut()
        .set_local_track(StreamKind::Screen, Some(local.track()));
    sharer.backend_mut().set_local_audio(Some(audio.track()));
    sharer.set_sharing(StreamKind::Screen, true);
    viewer.watch(SHARER, StreamKind::Screen, Instant::now());

    let tile = TileKey::remote(SHARER, StreamKind::Screen);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut frames = 0;
    while Instant::now() < deadline {
        pump(&mut viewer, VIEWER, &mut sharer, SHARER);
        pump(&mut sharer, SHARER, &mut viewer, VIEWER);
        tokio::select! {
            Some(ev) = s_rx.recv() => sharer.on_backend_event(ev),
            Some(ev) = v_rx.recv() => viewer.on_backend_event(ev),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        frames = playback.meter(tile).map_or(0, |m| m.frames());
        // 1.5 s of audio: the recording window is full of steady tone.
        if frames >= 150 {
            break;
        }
    }
    assert!(audio.is_capturing(), "{:?}", audio.status());
    assert!(
        playback.is_playing(tile),
        "viewer never got the audio track"
    );
    assert!(frames >= 150, "only {frames} audio frames decoded");

    let rec = playback.recorded(tile);
    assert_eq!(rec.len(), SAMPLE_RATE as usize);
    let (rms, _) = rms_peak_f32(&rec);
    assert!(rms > 0.1, "rms {rms}");
    let l440 = goertzel_power(&rec, 2, 0, SAMPLE_RATE, 440.0);
    let l660 = goertzel_power(&rec, 2, 0, SAMPLE_RATE, 660.0);
    let r440 = goertzel_power(&rec, 2, 1, SAMPLE_RATE, 440.0);
    let r660 = goertzel_power(&rec, 2, 1, SAMPLE_RATE, 660.0);
    eprintln!("rms {rms:.3}  left 440={l440:.5} 660={l660:.5}  right 440={r440:.5} 660={r660:.5}");
    assert!(l440 > 10.0 * l660, "left channel is not the 440 Hz tone");
    assert!(r660 > 10.0 * r440, "right channel is not the 660 Hz tone");
    assert!(
        l440 > 10.0 * r440 && r660 > 10.0 * l660,
        "channels mixed: not stereo"
    );

    assert_eq!(
        sharer.backend().audio_sender_bitrates(),
        vec![Some(128_000)]
    );
    let sources = viewer.backend().stats_sources(tile);
    let report = sources[0].1.get_stats().await.expect("viewer stats");
    let (s, _) = mvid_app::stats::summarize(&report, None, Instant::now());
    let a = s.audio.expect("audio in the viewer's stats");
    assert_eq!(a.codec, "opus", "{a:?}");
    assert_eq!(a.channels, 2, "{a:?}");

    // Unwatching ends playback of that stream.
    viewer.unwatch(SHARER, StreamKind::Screen);
    pump(&mut viewer, VIEWER, &mut sharer, SHARER);
    assert!(!playback.is_playing(tile));
    local.stop();
    audio.stop();
}

/// Watch a screen with audio, stop, and watch it again, three times in one
/// process: every session must decode the tone. libwebrtc used to shut its
/// audio pull thread down when the last connection closed and never start it
/// again, so every session after the first decoded nothing (see
/// `rtc::keep_media_engine`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p2p_rewatch_keeps_screen_audio() {
    use mvid_app::media::audio::{SAMPLE_RATE, rms_peak_f32};
    use mvid_app::media::audio_capture::{ScreenAudio, ScreenAudioOptions};
    use mvid_app::media::audio_playback::{AudioPlayback, StreamGain};

    let handle = tokio::runtime::Handle::current();
    let settings = RtcSettings {
        ice_servers: Vec::new(),
        gather_timeout: Duration::from_millis(1500),
    };
    let (s_tx, mut s_rx) = mpsc::unbounded_channel();
    let (v_tx, mut v_rx) = mpsc::unbounded_channel();
    let sink = Arc::new(CountingSink::default());
    let playback = AudioPlayback::new();
    playback.set_recording(SAMPLE_RATE as usize / 2);
    let tile = TileKey::remote(SHARER, StreamKind::Screen);
    playback.set_gain(
        tile,
        StreamGain {
            volume: 1.0,
            muted: true,
        },
    );

    let mut sharer = P2pManager::new(
        RtcBackend::new(settings.clone(), handle.clone(), s_tx, sink.clone()),
        P2pConfig {
            policy: DirectPolicy::Allowed,
            ..Default::default()
        },
        3,
    );
    let mut viewer_backend = RtcBackend::new(settings, handle.clone(), v_tx, sink.clone());
    viewer_backend.set_audio_playback(playback.clone());
    let mut viewer = P2pManager::new(
        viewer_backend,
        P2pConfig {
            policy: DirectPolicy::Allowed,
            ..Default::default()
        },
        4,
    );

    let audio = ScreenAudio::start(
        ScreenAudioOptions {
            mumble_pid: None,
            test_tone: true,
            selection: None,
        },
        Arc::new(|_| {}),
    )
    .expect("screen audio");
    let pattern = TestPattern::new(W, H, 30);
    let mut local = LocalVideo::start(
        StreamKind::Screen,
        "test pattern",
        VideoResolution {
            width: W,
            height: H,
        },
        None,
        move |out, stop| pattern.run(out, stop),
    )
    .expect("start test pattern");
    sharer
        .backend_mut()
        .set_local_track(StreamKind::Screen, Some(local.track()));
    sharer.backend_mut().set_local_audio(Some(audio.track()));
    sharer.set_sharing(StreamKind::Screen, true);

    for round in 1..=3 {
        viewer.watch(SHARER, StreamKind::Screen, Instant::now());
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut rms = 0.0;
        while Instant::now() < deadline {
            pump(&mut viewer, VIEWER, &mut sharer, SHARER);
            pump(&mut sharer, SHARER, &mut viewer, VIEWER);
            tokio::select! {
                Some(ev) = s_rx.recv() => sharer.on_backend_event(ev),
                Some(ev) = v_rx.recv() => viewer.on_backend_event(ev),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            if playback.meter(tile).map_or(0, |m| m.frames()) >= 100 {
                rms = rms_peak_f32(&playback.recorded(tile)).0;
                if rms > 0.1 {
                    break;
                }
            }
        }
        let frames = playback.meter(tile).map_or(0, |m| m.frames());
        eprintln!("round {round}: {frames} frames, rms {rms:.3}");
        assert!(
            rms > 0.1,
            "round {round}: no audio decoded ({frames} frames, rms {rms})"
        );

        viewer.unwatch(SHARER, StreamKind::Screen);
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            pump(&mut viewer, VIEWER, &mut sharer, SHARER);
            pump(&mut sharer, SHARER, &mut viewer, VIEWER);
            tokio::select! {
                Some(ev) = s_rx.recv() => sharer.on_backend_event(ev),
                Some(ev) = v_rx.recv() => viewer.on_backend_event(ev),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        assert!(!playback.is_playing(tile));
    }
    local.stop();
    audio.stop();
}
