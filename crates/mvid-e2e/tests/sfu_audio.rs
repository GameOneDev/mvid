//! Screen-share audio through a real LiveKit SFU.
//!
//! Two real `mvid_app::sfu::SfuSession`s join one room of a running
//! `livekit-server`: alice publishes the test pattern as her screen with the
//! `--test-tone` audio (440 Hz left, 660 Hz right); bob subscribes on watch
//! and must decode the tone as **stereo**. LiveKit strips `stereo=1` unless
//! the track asks for stereo (the `vendor/livekit-0.12.1` patch), so a mono
//! downmix would put both tones on both channels and fail.
//!
//! Needs a LiveKit server; skipped (passes with a note) unless
//! `MVID_SFU_TEST_API_KEY` and `MVID_SFU_TEST_API_SECRET` are set and
//! `MVID_SFU_TEST_URL` (default `ws://127.0.0.1:7880`) is reachable:
//!
//! ```text
//! MVID_SFU_TEST_API_KEY=... MVID_SFU_TEST_API_SECRET=... \
//!     cargo test --offline -p mvid-e2e --test sfu_audio -- --nocapture
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant};

use livekit_api::access_token::{AccessToken, VideoGrants};
use mvid_app::media::audio::{SAMPLE_RATE, goertzel_power, rms_peak_f32};
use mvid_app::media::audio_capture::{ScreenAudio, ScreenAudioOptions};
use mvid_app::media::audio_playback::{AudioPlayback, StreamGain};
use mvid_app::media::test_pattern::TestPattern;
use mvid_app::media::{FrameStore, TileKey};
use mvid_app::settings::{Quality, ScreenContent, preset};
use mvid_app::sfu::{PublishParams, SfuCommand, SfuEvent, SfuParams, SfuSession};
use mvid_e2e::init_tracing;
use mvid_proto::StreamKind;
use mvid_proto::identity::participant_identity;
use tokio::sync::mpsc;

const ALICE: u32 = 11;
const BOB: u32 = 12;

struct Lk {
    url: String,
    key: String,
    secret: String,
}

/// The test server, if configured and reachable.
async fn livekit() -> Option<Lk> {
    let key = std::env::var("MVID_SFU_TEST_API_KEY").ok()?;
    let secret = std::env::var("MVID_SFU_TEST_API_SECRET").ok()?;
    let url = std::env::var("MVID_SFU_TEST_URL").unwrap_or_else(|_| "ws://127.0.0.1:7880".into());
    let hostport = url
        .trim_start_matches("ws://")
        .trim_start_matches("wss://")
        .trim_end_matches('/')
        .to_string();
    let reachable = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::TcpStream::connect(&hostport),
    )
    .await
    .is_ok_and(|r| r.is_ok());
    if !reachable {
        eprintln!("skipped: LiveKit at {url} is not reachable");
        return None;
    }
    Some(Lk { url, key, secret })
}

fn token(lk: &Lk, room: &str, identity: &str) -> String {
    AccessToken::with_api_key(&lk.key, &lk.secret)
        .with_identity(identity)
        .with_name(identity)
        .with_grants(VideoGrants {
            room_join: true,
            room: room.into(),
            can_publish: Some(true),
            can_subscribe: Some(true),
            // What the bridge grants (a missing source is NOT_ALLOWED).
            can_publish_sources: mvid_bridge::token::PUBLISH_SOURCES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ..Default::default()
        })
        .to_jwt()
        .expect("token")
}

async fn connected(rx: &mut mpsc::UnboundedReceiver<(u64, SfuEvent)>, who: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some((_, SfuEvent::Connected { .. }))) => return,
            Ok(Some((_, SfuEvent::Ended { error }))) => panic!("{who} left the room: {error:?}"),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => panic!("{who} did not join the room"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sfu_carries_stereo_screen_audio() {
    init_tracing();
    let Some(lk) = livekit().await else {
        eprintln!(
            "skipped: set MVID_SFU_TEST_API_KEY / MVID_SFU_TEST_API_SECRET (and \
             MVID_SFU_TEST_URL) to run against a LiveKit server"
        );
        return;
    };
    let room = format!(
        "mvid-audio-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    let frames = Arc::new(FrameStore::new(30, 640));
    let playback = AudioPlayback::new();
    let tile = TileKey::remote(ALICE, StreamKind::Screen);
    playback.set_recording(SAMPLE_RATE as usize);
    // Measured, not played out loud on the test machine.
    playback.set_gain(
        tile,
        StreamGain {
            volume: 1.0,
            muted: true,
        },
    );

    let (a_tx, mut a_rx) = mpsc::unbounded_channel();
    let (b_tx, mut b_rx) = mpsc::unbounded_channel();
    let alice = SfuSession::spawn(
        SfuParams {
            url: lk.url.clone(),
            token: token(&lk, &room, &participant_identity(ALICE, "aa")),
            local_session: Some(ALICE),
        },
        frames.clone(),
        None,
        a_tx,
        1,
    );
    let bob = SfuSession::spawn(
        SfuParams {
            url: lk.url.clone(),
            token: token(&lk, &room, &participant_identity(BOB, "bb")),
            local_session: Some(BOB),
        },
        frames.clone(),
        Some(playback.clone()),
        b_tx,
        2,
    );
    connected(&mut a_rx, "alice").await;
    connected(&mut b_rx, "bob").await;

    let audio = ScreenAudio::start(
        ScreenAudioOptions {
            mumble_pid: None,
            test_tone: true,
            selection: None,
        },
        Arc::new(|_| {}),
    )
    .expect("screen audio");
    let mut video = TestPattern::new(640, 360, 15)
        .start_local(StreamKind::Screen)
        .expect("test pattern");
    let params = PublishParams::from_settings(
        &preset(StreamKind::Screen, Quality::Balanced, ScreenContent::Text),
        &mvid_app::rtc::encodable_codecs(),
    );
    alice.send(SfuCommand::Publish {
        kind: StreamKind::Screen,
        source: video.source(),
        params,
        audio: Some(audio.source()),
    });
    // Subscribe on watch: nothing (audio included) is received before.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!playback.is_playing(tile), "audio received before watching");
    bob.send(SfuCommand::Subscribe {
        session: ALICE,
        kind: StreamKind::Screen,
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut n = 0;
    while Instant::now() < deadline {
        n = playback.meter(tile).map_or(0, |m| m.frames());
        if n >= 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(n >= 200, "bob decoded only {n} audio frames");
    let rec = playback.recorded(tile);
    let (rms, _) = rms_peak_f32(&rec);
    let l440 = goertzel_power(&rec, 2, 0, SAMPLE_RATE, 440.0);
    let l660 = goertzel_power(&rec, 2, 0, SAMPLE_RATE, 660.0);
    let r440 = goertzel_power(&rec, 2, 1, SAMPLE_RATE, 440.0);
    let r660 = goertzel_power(&rec, 2, 1, SAMPLE_RATE, 660.0);
    eprintln!(
        "sfu: rms {rms:.3} left 440={l440:.5} 660={l660:.5} right 440={r440:.5} 660={r660:.5}"
    );
    assert!(rms > 0.1, "rms {rms}");
    assert!(
        l440 > 10.0 * l660 && r660 > 10.0 * r440,
        "tones not on their channels (mono through the SFU?)"
    );

    // The overlay's stats include the audio (Opus, 2 channels).
    let (tx, mut rx) = mpsc::unbounded_channel();
    bob.send(SfuCommand::Stats { tile, reply: tx });
    let report = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("stats in time")
        .expect("stats");
    let (s, _) = mvid_app::stats::summarize(&report.stats, None, Instant::now());
    let a = s.audio.expect("audio stats");
    assert_eq!((a.codec.as_str(), a.channels), ("opus", 2), "{a:?}");

    // Unwatching stops the audio too.
    bob.send(SfuCommand::Unsubscribe {
        session: ALICE,
        kind: StreamKind::Screen,
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while playback.is_playing(tile) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !playback.is_playing(tile),
        "audio still playing after unwatch"
    );

    alice.send(SfuCommand::Unpublish {
        kind: StreamKind::Screen,
    });
    alice.leave();
    bob.leave();
    video.stop();
    audio.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// The real app's order: the screen (and its audio) is already published
/// when the viewer joins, and the watch arrives right after the viewer's
/// `Connected` (the room's publications are reported twice: initial sync and
/// `RoomEvent::Connected`). Audio used to stay silent here: the unwatched
/// audio publication was explicitly unsubscribed twice and then subscribed
/// within a millisecond, and the SDK sent each update from its own spawned
/// task, so an unsubscribe could reach the SFU last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_viewer_watching_on_join_gets_screen_audio() {
    init_tracing();
    let Some(lk) = livekit().await else {
        eprintln!("skipped: no LiveKit test server configured");
        return;
    };
    let room = format!(
        "mvid-audio-late-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    let frames = Arc::new(FrameStore::new(30, 640));
    let tile = TileKey::remote(ALICE, StreamKind::Screen);

    let (a_tx, mut a_rx) = mpsc::unbounded_channel();
    let alice = SfuSession::spawn(
        SfuParams {
            url: lk.url.clone(),
            token: token(&lk, &room, &participant_identity(ALICE, "aa")),
            local_session: Some(ALICE),
        },
        frames.clone(),
        None,
        a_tx,
        1,
    );
    connected(&mut a_rx, "alice").await;
    let audio = ScreenAudio::start(
        ScreenAudioOptions {
            mumble_pid: None,
            test_tone: true,
            selection: None,
        },
        Arc::new(|_| {}),
    )
    .expect("screen audio");
    let mut video = TestPattern::new(640, 360, 15)
        .start_local(StreamKind::Screen)
        .expect("test pattern");
    alice.send(SfuCommand::Publish {
        kind: StreamKind::Screen,
        source: video.source(),
        params: PublishParams::from_settings(
            &preset(StreamKind::Screen, Quality::Balanced, ScreenContent::Text),
            &mvid_app::rtc::encodable_codecs(),
        ),
        audio: Some(audio.source()),
    });
    // Both tracks are in the room before bob joins.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Several joins: the lost update was a race, not certain every time.
    for round in 0..5 {
        let playback = AudioPlayback::new();
        playback.set_gain(
            tile,
            StreamGain {
                volume: 1.0,
                muted: true,
            },
        );
        let (b_tx, mut b_rx) = mpsc::unbounded_channel();
        let bob = SfuSession::spawn(
            SfuParams {
                url: lk.url.clone(),
                token: token(&lk, &room, &participant_identity(BOB, "bb")),
                local_session: Some(BOB),
            },
            frames.clone(),
            Some(playback.clone()),
            b_tx,
            10 + round,
        );
        connected(&mut b_rx, "bob").await;
        bob.send(SfuCommand::Subscribe {
            session: ALICE,
            kind: StreamKind::Screen,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut n = 0;
        while Instant::now() < deadline {
            n = playback.meter(tile).map_or(0, |m| m.frames());
            if n >= 50 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(n >= 50, "round {round}: bob decoded only {n} audio frames");
        bob.leave();
        // Let the SFU drop bob before the next join under the same identity.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    alice.send(SfuCommand::Unpublish {
        kind: StreamKind::Screen,
    });
    alice.leave();
    video.stop();
    audio.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;
}
