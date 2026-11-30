//! Manual test peer for trying mvid with a real Mumble client.
//!
//! Starts `mvid-devserver` on 127.0.0.1 (default port 64738) and joins it as
//! the user `mvid-bot`, running the real plugin worker plus a headless
//! `mvid-app` controller that shares the synthetic test pattern as its
//! screen, with a stereo test tone (440 Hz left, 660 Hz right) as its
//! computer audio. The bot watches every stream anyone else in its channel
//! shares and prints how many frames it decoded and the level of the audio
//! it receives (muted, so it never plays your share back into your
//! microphone or capture), so both directions can be checked:
//!
//! * connect a real Mumble to `mumble://127.0.0.1:64738`, enable the mvid
//!   plugin, start the mvid app and watch `mvid-bot`'s screen;
//! * share your own screen or camera and watch the bot's frame counters.
//!
//! ```text
//! CARGO_TARGET_DIR=target-mvid-app cargo run -p mvid-e2e --example demo_peer -- \
//!     [--port 64738] [--cert-dir DIR] [--no-share] [--no-tone] [--root-description TEXT]
//! ```
//!
//! `--root-description "mvid:v1;h=<bridge cert sha1>"` advertises an
//! `mvid-bridge` (run separately against this server) for SFU tests.
//!
//! The server certificate is kept in `--cert-dir` (default
//! `$TMPDIR/mvid-demo-peer`) so Mumble only asks to accept it once.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use mvid_app::config::Config;
use mvid_app::core::{self, CoreOptions, UiCommand};
use mvid_app::media::TileKey;
use mvid_app::media::audio_playback::StreamGain;
use mvid_devserver::{DevServer, DevServerConfig};
use mvid_e2e::node::{NodeOptions, PluginNode};
use mvid_proto::StreamKind;

struct Args {
    port: u16,
    cert_dir: PathBuf,
    share: bool,
    /// Send the test tone as the screen share's audio.
    tone: bool,
    root_description: String,
}

fn parse_args() -> Args {
    let mut a = Args {
        port: 64738,
        cert_dir: std::env::temp_dir().join("mvid-demo-peer"),
        share: true,
        tone: true,
        root_description: String::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--port" => a.port = it.next().and_then(|p| p.parse().ok()).expect("--port N"),
            "--cert-dir" => a.cert_dir = it.next().map(PathBuf::from).expect("--cert-dir DIR"),
            "--no-share" => a.share = false,
            "--tone" => a.tone = true,
            "--no-tone" => a.tone = false,
            "--root-description" => {
                a.root_description = it.next().expect("--root-description TEXT")
            }
            other => panic!("unknown argument {other}"),
        }
    }
    a
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let args = parse_args();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,libwebrtc=error,livekit=error".into()),
        )
        .try_init();
    mvid_mumble::tls::install_default_crypto_provider();
    std::fs::create_dir_all(&args.cert_dir).expect("cert dir");

    let server = DevServer::start(DevServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], args.port)),
        cert_dir: Some(args.cert_dir.clone()),
        welcome_text: "mvid demo server (mvid-devserver)".into(),
        root_description: args.root_description.clone(),
        ..DevServerConfig::default()
    })
    .await
    .expect("start devserver");
    println!(
        "devserver: {}  cert sha1 {}",
        server.mumble_url(),
        server.cert_sha1()
    );

    let bot = PluginNode::start(&server, "mvid-bot", NodeOptions::default()).await;
    let me = bot.synced(Duration::from_secs(10)).await;
    println!("mvid-bot joined as session {me}");

    let app = core::spawn(CoreOptions {
        launch: Some(bot.launch_target()),
        forwarded: None,
        config: Config {
            p2p_consent: true,
            ..Default::default()
        },
        config_path: None,
        discovery_dir: None,
        test_pattern: args.share,
        test_tone: args.share && args.tone,
        share_on_start: args.share,
        log_stats: false,
        headless: false,
        updates: None,
    });

    let mut seen_logs = 0;
    let mut watching: HashSet<(u32, StreamKind)> = HashSet::new();
    let mut last_frames: HashMap<(u32, StreamKind), u64> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tick.tick() => {}
        }
        for l in bot.logs().iter().skip(seen_logs) {
            println!("[bot chat log] {l}");
            seen_logs += 1;
        }
        let (want, status) = {
            let vm = app.shared.vm.lock();
            for m in &vm.messages {
                tracing::debug!("app message: {m}");
            }
            let mut want = Vec::new();
            for u in vm.users.iter().filter(|u| !u.is_local) {
                if u.screen {
                    want.push((u.session, StreamKind::Screen));
                }
                if u.camera {
                    want.push((u.session, StreamKind::Camera));
                }
            }
            let users: Vec<String> = vm
                .users
                .iter()
                .map(|u| {
                    format!(
                        "{}#{}{}{}{}{}",
                        u.name,
                        u.session,
                        if u.capable { " plugin" } else { "" },
                        if u.app { "+app" } else { "" },
                        if u.screen { " [screen]" } else { "" },
                        if u.camera { " [camera]" } else { "" },
                    )
                })
                .collect();
            (
                want,
                format!(
                    "plugin={:?} mode={} sharing={} viewers={} users=[{}]",
                    vm.plugin,
                    vm.mode,
                    vm.sharing_screen,
                    vm.viewers,
                    users.join(", ")
                ),
            )
        };
        println!("{status}");
        for key in &want {
            if watching.insert(*key) {
                println!("watching {}:{:?}", key.0, key.1);
                // Measured, never played (the bot runs next to your Mumble).
                app.shared.audio.set_gain(
                    TileKey::remote(key.0, key.1),
                    StreamGain {
                        volume: 1.0,
                        muted: true,
                    },
                );
                let _ = app.cmd.send(UiCommand::Watch {
                    session: key.0,
                    kind: key.1,
                });
            }
        }
        watching.retain(|k| want.contains(k));
        for key in &watching {
            if let Some(f) = app.shared.frames.get(TileKey::remote(key.0, key.1)) {
                let prev = last_frames.insert(*key, f.received).unwrap_or(0);
                println!(
                    "  received {}:{:?} {}x{} total {} (+{} in 2 s)",
                    key.0,
                    key.1,
                    f.width,
                    f.height,
                    f.received,
                    f.received.saturating_sub(prev)
                );
            }
            if let Some(m) = app.shared.audio.meter(TileKey::remote(key.0, key.1)) {
                println!(
                    "  audio {}:{:?} {} frames, level {:.0} dBFS (peak {:.2})",
                    key.0,
                    key.1,
                    m.frames(),
                    m.rms_dbfs(),
                    m.peak()
                );
            }
        }
    }
    println!("shutting down");
    let _ = app.cmd.send(UiCommand::Quit);
    bot.shutdown().await;
    server.shutdown().await;
}
