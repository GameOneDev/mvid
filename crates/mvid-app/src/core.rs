//! The controller: owns the IPC client, P2P manager, SFU session, local
//! sources and the bridge trust state, and publishes a [`ViewModel`] for the
//! UI. Runs as one tokio task; the UI talks to it with [`UiCommand`]s.
//!
//! The companion app starts it with [`spawn`]; a host that embeds it (no
//! egui window) uses [`spawn_with`] and [`HostOptions`]: its own
//! [`FrameSink`] for decoded video, a [`ViewObserver`] that gets every new
//! [`ViewModel`], its own settings and secrets stores, and the
//! [`CoreHandle::cmd`] sender for [`UiCommand`]s.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use livekit::rtc_engine::lk_runtime::LkRuntime;
use livekit::webrtc::MediaType;
use livekit::webrtc::prelude::VideoResolution;
use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, PeerInfo, PluginToApp, TagStatus};
use mvid_proto::launch::LaunchTarget;
use mvid_proto::seal::EphemeralKey;
use mvid_proto::tag::hash_eq;
use mvid_proto::{Caps, RejectReason, Signal, StreamKind};
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[cfg(feature = "gui")]
use crate::autostart;
use crate::config::{Config, TurnConfig, normalize_log_level};
use crate::discovery;
use crate::ipc::{Backoff, IpcClient, IpcEvent};
use crate::media::audio::AudioMeter;
use crate::media::audio_capture::{AudioStatus, ScreenAudio, ScreenAudioOptions};
use crate::media::audio_playback::{AudioPlayback, StreamGain};
use crate::media::source::{CaptureLimits, ErrorFn, GpuEncode, LiveFn, LocalVideo, SourceOptions};
use crate::media::test_pattern::TestPattern;
use crate::media::{FrameSink, FrameStore, Owner, TileKey};
use crate::p2p::{
    BackendEvent, DirectPolicy, P2pConfig, P2pEvent, P2pManager, P2pOutput, RosterPeer, WatchState,
};
use crate::rtc::{DEFAULT_GATHER_TIMEOUT, RtcBackend, RtcSettings};
use crate::settings::{
    CameraEntry, Codec, ScreenContent, StreamParams, VideoSettings, capped_size, declared_size,
};
use crate::sfu::{PublishParams, SfuCommand, SfuEvent, SfuParams, SfuSession, StreamKey};
use crate::stats::{Counters, StatsReport, Via, VideoStats};
use crate::store::{ConfigStore, FileConfigStore, TokenStore};
use crate::trust::{BridgeTracker, BridgeUpdate, Mode, TofuPrompt};
use crate::update::{PostExit, UpdateEvent, UpdateOptions, UpdateView, Updater};

/// Token request retry interval and count (after the first attempt).
const TOKEN_RETRY: Duration = Duration::from_secs(3);
const TOKEN_RETRIES: u32 = 3;
/// Delays before asking again after the bridge answered `rate_limited` or
/// `busy`; after the last one the bridge counts as unavailable.
const TOKEN_BUSY_BACKOFF: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];
/// Discovery directory poll interval while waiting for Mumble.
const DISCOVERY_POLL: Duration = Duration::from_secs(2);
/// A discovered endpoint that did not answer is skipped this long.
const DISCOVERY_SKIP: Duration = Duration::from_secs(10);
/// SFU reconnect attempts before falling back to P2P.
const SFU_MAX_FAILURES: u32 = 3;
/// Messages kept for the UI.
const MAX_MESSAGES: usize = 6;
/// In-flight `AppToPlugin::Send` requests remembered for `SendRejected`.
const MAX_PENDING_SENDS: usize = 512;
/// After joining an SFU room, wait this long for remote tracks before
/// falling back to P2P for a stream that is not in the room.
const SFU_SETTLE: Duration = Duration::from_secs(3);
/// Right after connecting to a server the mode is P2P until the bridge's
/// hello arrives (the plugin replays it at once): ask about sharing without
/// a bridge only once the server connection is this old, so the prompt does
/// not flash up and vanish again.
const SHARE_PROMPT_DELAY: Duration = Duration::from_secs(3);
/// Most watches waiting to be retried (`--watch`, forwarded URLs, clicks
/// while the bridge room settles).
const MAX_PENDING_WATCHES: usize = 8;
/// Unsolicited replies (Reject, Bye for unknown sessions): at most one per
/// sender per interval, and a global budget (burst, refill per second).
const REPLY_PEER_INTERVAL: Duration = Duration::from_secs(2);
/// Settings changes that need a new SFU publication are applied this long
/// after the last change (a slider being dragged republishes once).
const REPUBLISH_DELAY: Duration = Duration::from_millis(1500);
/// Video statistics refresh while an overlay is shown.
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// Statistics not refreshed for this long are dropped (connection gone).
const STATS_MAX_AGE: Duration = Duration::from_secs(3);
const REPLY_BURST: f64 = 4.0;
const REPLY_PER_SEC: f64 = 1.0;
/// Relay answers (`Redirect`, `RelayReject`, full-origin `Reject`) have
/// their own bucket: a requester gets a reject and then, for its probe, a
/// redirect within a moment, so there is no per-sender gap (only channel
/// members get these, and the plain replies keep their own bucket).
const RELAY_REPLY_PEER_INTERVAL: Duration = Duration::ZERO;
const RELAY_REPLY_BURST: f64 = 8.0;
const RELAY_REPLY_PER_SEC: f64 = 2.0;

/// Commands from the UI (or a signal handler).
#[derive(Clone, Debug, PartialEq)]
pub enum UiCommand {
    /// Share the main screen (or, on macOS, what the system picker offers).
    StartScreen,
    /// Share a monitor or window chosen in mvid's picker (Windows).
    StartScreenSource(crate::media::capture_source::ScreenChoice),
    StartCamera,
    Stop(StreamKind),
    Watch {
        session: u32,
        kind: StreamKind,
    },
    Unwatch {
        session: u32,
        kind: StreamKind,
    },
    AnswerTofu {
        prompt: TofuPrompt,
        trust: bool,
    },
    /// The user's answer to [`ViewModel::p2p_prompt`].
    AnswerP2p(P2pAnswer),
    ClearMessages,
    /// New video settings (applied live and saved).
    SetVideoSettings(VideoSettings),
    /// Use this camera (`id` = stable id, may be empty).
    SetCamera {
        device: u32,
        id: String,
    },
    /// List the cameras again ([`ViewModel::cameras`]).
    RefreshCameras,
    /// Forget "Always allow" / "Connect this time" for direct connections:
    /// mvid asks again before the next one.
    ResetP2pConsent,
    /// "Start mvid automatically when Mumble connects".
    SetAutostart(bool),
    /// STUN/TURN servers for direct connections (new sessions).
    SetNetwork {
        ice_servers: Vec<String>,
        turn: Option<TurnConfig>,
    },
    SetLogLevel(String),
    /// Most people who may watch one of our streams directly (P2P).
    SetP2pMaxViewers(usize),
    /// Pass streams we watch directly on to other viewers (P2P relaying),
    /// to at most `capacity` of them.
    SetRelay {
        enabled: bool,
        capacity: usize,
    },
    /// Tiles whose statistics overlay is shown (besides "show on all").
    SetStatsWanted(Vec<TileKey>),
    /// Volume/mute of a watched stream's computer audio (kept for the run).
    SetStreamGain {
        tile: TileKey,
        gain: StreamGain,
    },
    /// "Check for mvid updates automatically".
    SetAutoUpdate(bool),
    /// "Check now" (works whatever `auto_update` says).
    CheckForUpdates,
    /// The Update button. While sharing or watching it is refused unless
    /// `stop_streams` (the user confirmed that updating stops them).
    InstallUpdate {
        stop_streams: bool,
    },
    /// Hide the update banner for this version.
    DismissUpdate(String),
    Quit,
}

/// Whether direct (P2P) connections are allowed, for the settings window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ConsentState {
    /// mvid asks before the first direct connection.
    #[default]
    Ask,
    /// "Connect this time": on this server until mvid quits.
    ThisServer,
    /// "Always allow" (saved).
    Always,
}

/// Answers to the "connect directly?" prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P2pAnswer {
    /// Allow direct connections on this Mumble server until the app quits.
    Once,
    /// Allow direct connections and remember it (`Config::p2p_consent`).
    Always,
    /// Not now: what the prompt was about is dropped (watch requests from
    /// others are rejected, and the same people are turned away without
    /// asking for a while).
    Cancel,
}

/// Why the app asks before connecting directly. Direct (P2P) connections
/// reveal the user's IP address to the other side, so nothing that carries
/// an address (offer, answer, ICE) is sent before the user agrees.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct P2pPrompt {
    /// Streams the user asked to watch, which need a direct connection:
    /// (session, kind).
    pub watch: Vec<(u32, StreamKind)>,
    /// People asking to watch us directly, held until the user answers:
    /// (session, kind).
    pub viewers: Vec<(u32, StreamKind)>,
    /// We share without a video bridge, so viewers would connect directly.
    pub sharing: bool,
    /// ICE (STUN/TURN) servers a direct connection contacts, which learn
    /// our public IP address too (host names from the config).
    pub ice_hosts: Vec<String>,
}

impl P2pPrompt {
    fn is_empty(&self) -> bool {
        self.watch.is_empty() && self.viewers.is_empty() && !self.sharing
    }
}

/// Plugin connection status.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum PluginStatus {
    /// Started without `--ipc` / URL and no discovery directory exists.
    #[default]
    NotConfigured,
    /// Started without `--ipc` / URL: polling the discovery directory until a
    /// running plugin (Mumble) shows up there.
    Waiting,
    Connecting,
    Connected {
        version: String,
    },
    Disconnected {
        reason: String,
    },
    /// The plugin announced it is shutting down (Mumble exiting).
    Shutdown,
    /// The plugin speaks another IPC version. The app does not reconnect to
    /// that endpoint/token again (only a new launch target, forwarded URL or
    /// discovery file with another token is tried).
    VersionMismatch {
        plugin: u16,
        app: u16,
    },
}

/// SFU session status.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum SfuStatus {
    #[default]
    Idle,
    RequestingToken,
    Connecting,
    Connected {
        room: String,
    },
    Failed(String),
}

/// Bridge info for the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeView {
    pub hash: String,
    pub url: String,
    /// Trust source label, `None` if untrusted.
    pub trusted: Option<&'static str>,
}

/// Everything the UI shows. Cloned by the UI each frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewModel {
    pub plugin: PluginStatus,
    pub server_connected: bool,
    pub local_session: Option<u32>,
    pub channel_name: Option<String>,
    pub users: Vec<PeerInfo>,
    pub mode: &'static str,
    pub bridge: Option<BridgeView>,
    pub tag_status: Option<TagStatus>,
    pub sfu: SfuStatus,
    pub sharing_screen: bool,
    pub sharing_camera: bool,
    /// Our screen share carries computer audio right now.
    pub screen_audio: bool,
    pub screen_label: String,
    pub viewers: usize,
    /// Viewers of our streams reached through relays (P2P).
    pub relayed_viewers: usize,
    pub watches: HashMap<(u32, StreamKind), WatchState>,
    /// Streams we watch through a relay: (origin, kind) -> relay session.
    pub watch_via: HashMap<(u32, StreamKind), u32>,
    /// Streams we pass on: (origin, kind) -> the viewers we relay to.
    pub relaying: HashMap<(u32, StreamKind), Vec<u32>>,
    /// Streams received from the SFU room (subscribed and rendering).
    pub sfu_streams: HashSet<(u32, StreamKind)>,
    /// Streams published in the SFU room (watchable through the bridge).
    pub sfu_available: HashSet<(u32, StreamKind)>,
    /// Streams the user watches through the bridge (subscribe on watch).
    pub sfu_watching: HashSet<(u32, StreamKind)>,
    pub tofu: Option<TofuPrompt>,
    /// Asking whether direct connections may be made (see [`P2pPrompt`]).
    pub p2p_prompt: Option<P2pPrompt>,
    pub messages: VecDeque<String>,
    pub camera_supported: bool,
    /// The settings as saved (for the settings window).
    pub config: Config,
    /// Codecs this machine can encode.
    pub encodable: Vec<Codec>,
    /// Cameras found by the last listing.
    pub cameras: Vec<CameraEntry>,
    pub cameras_loading: bool,
    pub cameras_error: Option<String>,
    pub consent: ConsentState,
    /// "Start with Mumble" (`None`: no config directory to keep it in).
    pub autostart: Option<bool>,
    /// `RUST_LOG` decides the log level (the setting is ignored).
    pub log_env_override: bool,
    /// Why settings are not being saved (shown in the settings window);
    /// `None` while they are.
    pub settings_unsaved: Option<String>,
    /// New versions of mvid (see [`crate::update`]).
    pub update: UpdateView,
}

impl ViewModel {
    /// Display name of a Mumble session (falls back to `#<id>`).
    pub fn user_name(&self, session: u32) -> String {
        self.users
            .iter()
            .find(|u| u.session == session)
            .map(|u| u.name.clone())
            .unwrap_or_else(|| format!("#{session}"))
    }
}

/// State shared with the UI.
pub struct Shared {
    pub vm: Mutex<ViewModel>,
    /// Where decoded video (and our own previews) go:
    /// [`HostOptions::frame_sink`], or [`Shared::frame_store`] by default.
    pub frames: Arc<dyn FrameSink>,
    /// The default sink, when no other was given: converted frames for the
    /// companion app's window (and tests). `None` with a host's own sink.
    pub frame_store: Option<Arc<FrameStore>>,
    /// Video statistics per tile (only while an overlay asks for them).
    pub stats: Mutex<HashMap<TileKey, Vec<VideoStats>>>,
    /// Overlay tiles that have no connection to take stats from, and why
    /// (e.g. a local share nobody receives yet).
    pub stats_idle: Mutex<HashMap<TileKey, &'static str>>,
    /// Set when the controller stopped (quit command, or the plugin said
    /// Mumble is exiting); the window closes itself when it sees this.
    pub quit: AtomicBool,
    /// The "keep the screen awake while watching" setting, for
    /// [`crate::keep_awake`] (changes apply live).
    pub keep_awake: tokio::sync::watch::Sender<bool>,
    /// Playback of watched streams' computer audio (volume per tile,
    /// levels for the overlay and tests).
    pub audio: Arc<AudioPlayback>,
    /// Level of the computer audio we send with our screen share (while
    /// it is shared).
    pub screen_audio_meter: Mutex<Option<Arc<AudioMeter>>>,
    /// An installed update to finish once the app has exited (`main.rs`
    /// runs it after the window and the runtime stopped).
    pub post_exit: Mutex<Option<PostExit>>,
}

/// Options for [`spawn`].
pub struct CoreOptions {
    pub launch: Option<LaunchTarget>,
    pub forwarded: Option<mpsc::UnboundedReceiver<LaunchTarget>>,
    pub config: Config,
    pub config_path: Option<PathBuf>,
    /// Where to look for the plugin's discovery files when `launch` is
    /// `None` (see [`crate::discovery`]); `None` disables discovery.
    pub discovery_dir: Option<PathBuf>,
    /// Publish the synthetic test pattern as the screen source.
    pub test_pattern: bool,
    /// Send a synthetic stereo tone (440 Hz left, 660 Hz right) as the
    /// screen share's audio instead of computer audio. Without it, a test
    /// pattern share has no audio.
    pub test_tone: bool,
    /// Start sharing the screen immediately (with `test_pattern`: the pattern).
    pub share_on_start: bool,
    /// Log frame statistics periodically (headless runs).
    pub log_stats: bool,
    /// No window to ask in: without `Config::p2p_consent`, direct (P2P)
    /// connections are refused (and logged) instead of asked about.
    pub headless: bool,
    /// Update checks against GitHub; `None` turns them off for this run
    /// (headless runs, tests): then nothing contacts GitHub.
    pub updates: Option<UpdateOptions>,
}

/// Called with every new [`ViewModel`] the controller publishes (only when
/// something in it changed), on the controller's task: keep it quick and
/// never block on the controller from it (no [`UiCommand`] round trips).
pub type ViewObserver = Arc<dyn Fn(&ViewModel) + Send + Sync>;

/// What a host embedding the controller replaces ([`spawn_with`]). The
/// default is the companion app: frames into a [`FrameStore`], settings in
/// `CoreOptions::config_path`, secrets in the same file, "start with Mumble"
/// managed (with the `gui` feature).
pub struct HostOptions {
    /// Where decoded video and local previews go instead of a
    /// [`FrameStore`] ([`Shared::frame_store`] is then `None`).
    pub frame_sink: Option<Arc<dyn FrameSink>>,
    /// Gets every new [`ViewModel`] (see [`ViewObserver`]).
    pub on_view: Option<ViewObserver>,
    /// Where settings are saved, instead of the file at
    /// `CoreOptions::config_path`. Neither: settings are not saved (and
    /// the settings window says so).
    pub config_store: Option<Arc<dyn ConfigStore>>,
    /// Where secrets (the TURN password) are saved instead of with the
    /// settings (see [`crate::store`]).
    pub token_store: Option<Arc<dyn TokenStore>>,
    /// Manage the "start with Mumble" marker (`gui` builds with a config
    /// file). A host that starts mvid itself turns this off; then
    /// [`ViewModel::autostart`] is `None`.
    pub autostart: bool,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            frame_sink: None,
            on_view: None,
            config_store: None,
            token_store: None,
            autostart: true,
        }
    }
}

/// Handle to the running controller.
pub struct CoreHandle {
    pub cmd: mpsc::UnboundedSender<UiCommand>,
    pub shared: Arc<Shared>,
    pub task: JoinHandle<()>,
}

/// Capabilities we advertise to the plugin (decodable codecs from libwebrtc).
pub fn local_caps() -> Caps {
    let caps = LkRuntime::instance()
        .pc_factory()
        .get_rtp_receiver_capabilities(MediaType::Video);
    let mut codecs: Vec<String> = Vec::new();
    for c in caps.codecs {
        let name = c
            .mime_type
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(name.as_str(), "vp8" | "vp9" | "av1" | "h264" | "h265")
            && !codecs.contains(&name)
        {
            codecs.push(name);
        }
    }
    if codecs.is_empty() {
        codecs.push("vp8".into());
    }
    Caps {
        p2p: true,
        sfu: true,
        codecs,
    }
}

/// Whether going from `a` to `b` changes the simulcast layer sizes the
/// SFU is told about, which only a new source can (picture-size caps
/// apply at capture at once either way).
fn size_change_needs_restart(a: &StreamParams, b: &StreamParams) -> bool {
    a.max_height != b.max_height && (a.simulcast || b.simulcast)
}

/// What to open the camera with for `params`: at least 720p30 (so raising
/// the caps up to that applies live), more when the caps ask for more.
/// Height 0 = as captured, which asks for 720p.
#[cfg_attr(not(feature = "camera"), allow(dead_code))]
fn camera_request(params: &StreamParams) -> (u32, u32) {
    let h = if params.max_height == 0 {
        720
    } else {
        params.max_height.max(720)
    };
    (h, params.max_fps.max(30))
}

/// Whether the "start with Mumble" marker at `path` says yes (always no
/// without the `gui` feature, which has no marker).
fn autostart_enabled(path: &std::path::Path) -> bool {
    #[cfg(feature = "gui")]
    return autostart::is_enabled(path);
    #[cfg(not(feature = "gui"))]
    {
        let _ = path;
        false
    }
}

/// Shown in the settings window when there is no usable config file.
const NO_CONFIG_FILE: &str = "Settings are not saved: the settings file could not be used (see \
     the log for why). Changes last until mvid closes, and \"Start mvid automatically\" is \
     unavailable.";

/// Why an overlay tile has no stats when no connection carries it: a
/// local share nobody receives (no direct viewer, no video bridge), or one
/// not started yet. Remote tiles always wait for their connection.
fn stats_idle_reason(tile: TileKey, live: bool) -> Option<&'static str> {
    match tile.owner {
        Owner::Local if !live => Some("starting…"),
        Owner::Local => Some("not sent to anyone yet\n(nobody is watching)"),
        Owner::Remote(_) => None,
    }
}

/// Spawn the controller on the current tokio runtime.
pub fn spawn(opts: CoreOptions) -> CoreHandle {
    spawn_with(opts, HostOptions::default())
}

/// Spawn the controller on the current tokio runtime, with what `host`
/// replaces (see [`HostOptions`]). Send [`UiCommand::Quit`] on
/// [`CoreHandle::cmd`] and await [`CoreHandle::task`] to stop it.
pub fn spawn_with(opts: CoreOptions, host: HostOptions) -> CoreHandle {
    // One libwebrtc runtime for the whole run, whose audio engine never
    // shuts down between connections (see rtc::keep_media_engine).
    crate::rtc::keep_media_engine();
    let (frames, frame_store): (Arc<dyn FrameSink>, _) = match host.frame_sink.clone() {
        Some(sink) => (sink, None),
        None => {
            // Show every frame up to the highest rate a stream can be sent at.
            let store = Arc::new(FrameStore::new(crate::settings::MAX_FPS, 1920));
            (store.clone(), Some(store))
        }
    };
    let shared = Arc::new(Shared {
        vm: Mutex::new(ViewModel {
            mode: "P2P",
            camera_supported: cfg!(feature = "camera"),
            ..Default::default()
        }),
        frames,
        frame_store,
        stats: Mutex::new(HashMap::new()),
        stats_idle: Mutex::new(HashMap::new()),
        quit: AtomicBool::new(false),
        keep_awake: tokio::sync::watch::Sender::new(opts.config.video.keep_screen_awake),
        audio: AudioPlayback::new(),
        screen_audio_meter: Mutex::new(None),
        post_exit: Mutex::new(None),
    });
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let core = Core::new(opts, host, shared.clone());
    let task = tokio::spawn(core.run(cmd_rx));
    CoreHandle {
        cmd: cmd_tx,
        shared,
        task,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SfuKey {
    bridge_session: u32,
    url: String,
    channel_id: u32,
}

struct TokenFlow {
    req: u32,
    key: EphemeralKey,
    bridge_session: u32,
    attempts: u32,
    next_retry: Instant,
}

/// What an in-flight `AppToPlugin::Send` was for, so a `SendRejected` can be
/// surfaced on the request or session it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SentWhat {
    /// A P2P negotiation signal (`Watch` / `Offer` / `Answer`) of session `sid`.
    P2p { sid: u64 },
    /// A `TokenRequest` of token flow `req`.
    TokenRequest { req: u32 },
    /// Anything else (teardown, replies): only logged.
    Other,
}

impl SentWhat {
    fn of(signal: &Signal) -> Self {
        match signal {
            // A relay request in the tunnel belongs to its session.
            s @ Signal::Answer {
                sid: mvid_proto::relay::RELAY_SID,
                ..
            } => match mvid_proto::relay::decode_tunnel(s) {
                Some(
                    mvid_proto::relay::RelayMsg::Watch { sid, .. }
                    | mvid_proto::relay::RelayMsg::RelayWatch { sid, .. },
                ) => SentWhat::P2p { sid },
                _ => SentWhat::Other,
            },
            Signal::Watch { sid, .. } | Signal::Offer { sid, .. } | Signal::Answer { sid, .. } => {
                SentWhat::P2p { sid: *sid }
            }
            Signal::TokenRequest { req, .. } => SentWhat::TokenRequest { req: *req },
            _ => SentWhat::Other,
        }
    }
}

#[derive(Clone, Debug)]
struct PendingSend {
    to: Vec<u32>,
    what: SentWhat,
}

/// Rate limit for unsolicited replies, which any user on the server can
/// trigger: per sender at most one per [`REPLY_PEER_INTERVAL`], plus a
/// global token bucket.
#[derive(Debug)]
struct ReplyLimiter {
    last: HashMap<u32, Instant>,
    tokens: f64,
    refilled: Instant,
    peer_interval: Duration,
    burst: f64,
    per_sec: f64,
}

impl ReplyLimiter {
    fn new(now: Instant) -> Self {
        Self::with(now, REPLY_PEER_INTERVAL, REPLY_BURST, REPLY_PER_SEC)
    }

    fn with(now: Instant, peer_interval: Duration, burst: f64, per_sec: f64) -> Self {
        Self {
            last: HashMap::new(),
            tokens: burst,
            refilled: now,
            peer_interval,
            burst,
            per_sec,
        }
    }

    fn allow(&mut self, to: u32, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.refilled).as_secs_f64();
        self.tokens = (self.tokens + dt * self.per_sec).min(self.burst);
        self.refilled = now;
        let interval = self.peer_interval;
        if self
            .last
            .get(&to)
            .is_some_and(|t| now.saturating_duration_since(*t) < interval)
        {
            return false;
        }
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        if self.last.len() >= 256 {
            self.last
                .retain(|_, t| now.saturating_duration_since(*t) < interval);
        }
        self.last.insert(to, now);
        true
    }
}

/// Polling of the discovery directory (started without a launch target).
struct Discovery {
    dir: PathBuf,
    /// Next scan; `None` while connected or connecting to a discovered
    /// endpoint.
    next_scan: Option<Instant>,
    /// Endpoints `(ipc, token)` that did not answer, skipped until then.
    failed: HashMap<(String, String), Instant>,
    /// Last logged scan problem (each one is logged once).
    last_note: String,
}

fn target_key(t: &LaunchTarget) -> (String, String) {
    (t.ipc.clone(), t.token.clone())
}

/// The computer audio of the screen share with source id `id`.
struct ScreenAudioShare {
    audio: ScreenAudio,
    id: u64,
}

/// Shown once per run when local playback has to be muted while sharing.
const SUPPRESS_NOTICE: &str = "While you share your screen with audio, other streams' audio is \
     muted on this computer (Windows can only leave out Mumble).";

/// A running local source. It is announced (P2P sharing, SFU publish,
/// `SetState`) only once it produced its first frame (`live`).
struct Local {
    video: LocalVideo,
    id: u64,
    live: bool,
}

struct Core {
    cfg: Config,
    /// Where settings are saved (`None`: not saved).
    cfg_store: Option<Arc<dyn ConfigStore>>,
    /// Where secrets are saved (`None`: with the settings).
    token_store: Option<Arc<dyn TokenStore>>,
    /// Told about every new view model.
    on_view: Option<ViewObserver>,
    shared: Arc<Shared>,
    vm: ViewModel,

    launch: Option<LaunchTarget>,
    forwarded: Option<mpsc::UnboundedReceiver<LaunchTarget>>,
    ipc: Option<IpcClient>,
    ipc_rx: mpsc::UnboundedReceiver<IpcEvent>,
    ipc_tx: mpsc::UnboundedSender<IpcEvent>,
    ipc_up: bool,
    /// The current IPC client was started from a discovery file.
    ipc_from_discovery: bool,
    /// Endpoints `(ipc, token)` whose plugin speaks another IPC version,
    /// with that version: never connected to again.
    ipc_mismatch: HashMap<(String, String), u16>,
    discovery: Option<Discovery>,
    req: u64,
    pending_sends: BTreeMap<u64, PendingSend>,
    replies: ReplyLimiter,
    relay_replies: ReplyLimiter,
    quit_requested: bool,

    p2p: P2pManager<RtcBackend>,
    be_rx: mpsc::UnboundedReceiver<BackendEvent>,

    bridge: BridgeTracker,
    server_hash: Option<String>,
    channel: Option<(u32, String)>,
    users: Vec<PeerInfo>,
    /// Watches to retry: waiting for the stream to be published (a
    /// `--watch` launch or forwarded URL) or for the bridge room to settle.
    pending_watches: Vec<(u32, StreamKind)>,
    tofu_queue: VecDeque<TofuPrompt>,

    /// No window to ask in (see [`CoreOptions::headless`]).
    headless: bool,
    /// "Connect this time": direct connections allowed on this Mumble
    /// server (its hash) until we quit.
    p2p_session_consent: Option<Option<String>>,
    /// Streams the user wants to watch directly, waiting for consent.
    consent_watches: Vec<(u32, StreamKind)>,
    /// Watch requests the P2P manager holds for consent.
    held_viewers: Vec<(u32, StreamKind)>,
    /// The prompt asks about sharing without a bridge (see
    /// [`Core::update_sharing_prompt`]).
    prompt_sharing: bool,
    /// When to show the sharing prompt (see [`SHARE_PROMPT_DELAY`]).
    share_prompt_at: Option<Instant>,
    /// The user cancelled the sharing prompt: not asked again while the
    /// situation lasts (incoming watch requests are still asked about).
    sharing_declined: bool,
    /// Headless: the "sharing without a bridge" warning was logged.
    share_warned: bool,
    /// When the current server connection started.
    server_since: Option<Instant>,
    /// The mode was SFU at the last [`Core::ensure_mode`] (to notice a
    /// fallback to P2P).
    mode_was_sfu: bool,

    local: HashMap<StreamKind, Local>,
    local_id: u64,
    test_pattern: bool,
    test_tone: bool,
    /// Computer audio of the current screen share (see [`ScreenAudioShare`]).
    screen_audio: Option<ScreenAudioShare>,
    audio_tx: mpsc::UnboundedSender<(u64, AudioStatus)>,
    audio_rx: mpsc::UnboundedReceiver<(u64, AudioStatus)>,
    /// Mumble's PID from the plugin's `Welcome` (`None`: older plugin).
    mumble_pid: Option<u32>,
    /// Why the current share has no audio was already said.
    audio_notified: bool,
    /// [`SUPPRESS_NOTICE`] was shown (once per run).
    suppress_noticed: bool,
    share_on_start: bool,
    err_tx: mpsc::UnboundedSender<(StreamKind, u64, String)>,
    err_rx: mpsc::UnboundedReceiver<(StreamKind, u64, String)>,
    live_tx: mpsc::UnboundedSender<(StreamKind, u64)>,
    live_rx: mpsc::UnboundedReceiver<(StreamKind, u64)>,

    sfu: Option<SfuSession>,
    sfu_id: u64,
    sfu_key: Option<SfuKey>,
    sfu_tx: mpsc::UnboundedSender<(u64, SfuEvent)>,
    sfu_rx: mpsc::UnboundedReceiver<(u64, SfuEvent)>,
    sfu_failures: u32,
    sfu_retry_at: Option<Instant>,
    sfu_settle_at: Option<Instant>,
    token: Option<TokenFlow>,
    /// Token request deferred after `rate_limited` / `busy`: when, and to
    /// which bridge session.
    token_wait: Option<(Instant, u32)>,
    /// `rate_limited` / `busy` answers in a row (index into
    /// [`TOKEN_BUSY_BACKOFF`]).
    token_busy: u32,
    /// Bridge certificate hash that answered `cert_required` on this server
    /// connection: no more token requests to it until reconnecting.
    cert_required: Option<String>,

    log_stats: bool,
    rng: u64,

    /// Live capture caps per kind (from the video settings).
    limits: HashMap<StreamKind, Arc<CaptureLimits>>,
    /// Codecs this machine can encode.
    encodable: Vec<Codec>,
    /// Streams the user watches through the SFU (subscribe on watch); sent
    /// again to every new SFU session.
    sfu_wanted: HashSet<StreamKey>,
    /// Kinds to republish to the SFU (new encoder settings), and when.
    republish: HashSet<StreamKind>,
    republish_at: Option<Instant>,
    /// Statistics: tiles with an overlay, raw reports, counters for rates,
    /// and the current summaries.
    stats_wanted: HashSet<TileKey>,
    stats_tx: mpsc::UnboundedSender<StatsReport>,
    stats_rx: mpsc::UnboundedReceiver<StatsReport>,
    stats_prev: HashMap<(TileKey, Via), Counters>,
    stats_cur: HashMap<TileKey, BTreeMap<Via, (VideoStats, Instant)>>,
    cam_tx: mpsc::UnboundedSender<Result<Vec<CameraEntry>, String>>,
    cam_rx: mpsc::UnboundedReceiver<Result<Vec<CameraEntry>, String>>,
    /// The "start with Mumble" marker file (`None`: settings not saved).
    autostart_path: Option<PathBuf>,
    /// New versions of mvid.
    updater: Updater,
    update_rx: mpsc::UnboundedReceiver<UpdateEvent>,
    /// The running install was started with "Update anyway" (the user
    /// agreed to stop streams), so it may restart while streaming.
    update_confirmed: bool,
}

impl Core {
    fn new(opts: CoreOptions, host: HostOptions, shared: Arc<Shared>) -> Self {
        let (ipc_tx, ipc_rx) = mpsc::unbounded_channel();
        let (be_tx, be_rx) = mpsc::unbounded_channel();
        let (err_tx, err_rx) = mpsc::unbounded_channel();
        let (sfu_tx, sfu_rx) = mpsc::unbounded_channel();
        let (live_tx, live_rx) = mpsc::unbounded_channel();
        let (stats_tx, stats_rx) = mpsc::unbounded_channel();
        let (cam_tx, cam_rx) = mpsc::unbounded_channel();
        let (audio_tx, audio_rx) = mpsc::unbounded_channel();
        let (update_tx, update_rx) = mpsc::unbounded_channel();
        let seed = seed();
        let sink: Arc<dyn FrameSink> = shared.frames.clone();
        let mut backend = RtcBackend::new(
            RtcSettings {
                ice_servers: opts.config.ice_servers(),
                gather_timeout: DEFAULT_GATHER_TIMEOUT,
            },
            tokio::runtime::Handle::current(),
            be_tx,
            sink,
        );
        backend.set_audio_playback(shared.audio.clone());
        backend.set_receive_buffer(crate::settings::watch_buffer_seconds(
            opts.config.video.watch_buffer_ms,
        ));
        let mut limits = HashMap::new();
        for kind in [StreamKind::Screen, StreamKind::Camera] {
            let p = opts.config.video.effective(kind);
            limits.insert(kind, CaptureLimits::new(p.max_height, p.max_fps));
            backend.set_send_params(kind, p);
        }
        let encodable = crate::rtc::encodable_codecs();
        tracing::info!(
            codecs = ?encodable.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
            "encodable video codecs"
        );
        // No config file (tests, unusable file): nothing is saved, the
        // autostart marker included.
        #[cfg(feature = "gui")]
        let autostart_path = opts
            .config_path
            .as_ref()
            .filter(|_| host.autostart)
            .and_then(|_| autostart::default_path());
        #[cfg(not(feature = "gui"))]
        let autostart_path: Option<PathBuf> = None;
        let cfg_store: Option<Arc<dyn ConfigStore>> = host.config_store.or_else(|| {
            opts.config_path
                .clone()
                .map(|p| Arc::new(FileConfigStore::new(p)) as Arc<dyn ConfigStore>)
        });
        let p2p = P2pManager::new(
            backend,
            P2pConfig {
                max_viewers: opts.config.p2p_max_viewers,
                policy: direct_policy(opts.config.p2p_consent, opts.headless),
                relay: true,
                relay_capacity: opts.config.relay_capacity(),
                ..Default::default()
            },
            seed,
        );
        if opts.headless && !opts.config.p2p_consent {
            tracing::warn!(
                "headless without p2p_consent: direct (P2P) connections are refused, since \
                 they reveal this computer's IP address; set p2p_consent = true in the \
                 config to allow them"
            );
        }
        let mut vm = shared.vm.lock().clone();
        vm.config = opts.config.clone();
        vm.encodable = encodable.clone();
        vm.autostart = autostart_path.as_deref().map(autostart_enabled);
        vm.log_env_override = crate::logging::env_overrides();
        if cfg_store.is_none() {
            vm.settings_unsaved = Some(NO_CONFIG_FILE.into());
        }
        Self {
            pending_watches: opts
                .launch
                .as_ref()
                .and_then(|l| l.watch)
                .into_iter()
                .collect(),
            cfg: opts.config,
            cfg_store,
            token_store: host.token_store,
            on_view: host.on_view,
            shared,
            vm,
            launch: opts.launch,
            forwarded: opts.forwarded,
            ipc: None,
            ipc_rx,
            ipc_tx,
            ipc_up: false,
            ipc_from_discovery: false,
            ipc_mismatch: HashMap::new(),
            discovery: opts.discovery_dir.map(|dir| Discovery {
                dir,
                next_scan: None,
                failed: HashMap::new(),
                last_note: String::new(),
            }),
            req: 0,
            pending_sends: BTreeMap::new(),
            replies: ReplyLimiter::new(Instant::now()),
            relay_replies: ReplyLimiter::with(
                Instant::now(),
                RELAY_REPLY_PEER_INTERVAL,
                RELAY_REPLY_BURST,
                RELAY_REPLY_PER_SEC,
            ),
            quit_requested: false,
            p2p,
            be_rx,
            bridge: BridgeTracker::new(),
            server_hash: None,
            channel: None,
            users: Vec::new(),
            tofu_queue: VecDeque::new(),
            headless: opts.headless,
            p2p_session_consent: None,
            consent_watches: Vec::new(),
            held_viewers: Vec::new(),
            prompt_sharing: false,
            share_prompt_at: None,
            sharing_declined: false,
            share_warned: false,
            server_since: None,
            mode_was_sfu: false,
            local: HashMap::new(),
            local_id: 0,
            test_pattern: opts.test_pattern,
            test_tone: opts.test_tone,
            screen_audio: None,
            audio_tx,
            audio_rx,
            mumble_pid: None,
            audio_notified: false,
            suppress_noticed: false,
            share_on_start: opts.share_on_start,
            err_tx,
            err_rx,
            live_tx,
            live_rx,
            sfu: None,
            sfu_id: 0,
            sfu_key: None,
            sfu_tx,
            sfu_rx,
            sfu_failures: 0,
            sfu_retry_at: None,
            sfu_settle_at: None,
            token: None,
            token_wait: None,
            token_busy: 0,
            cert_required: None,
            log_stats: opts.log_stats,
            rng: seed.rotate_left(17) | 1,
            limits,
            encodable,
            sfu_wanted: HashSet::new(),
            republish: HashSet::new(),
            republish_at: None,
            stats_wanted: HashSet::new(),
            stats_tx,
            stats_rx,
            stats_prev: HashMap::new(),
            stats_cur: HashMap::new(),
            cam_tx,
            cam_rx,
            autostart_path,
            updater: Updater::new(opts.updates, update_tx),
            update_rx,
            update_confirmed: false,
        }
    }

    fn next_rand(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<UiCommand>) {
        if let Some(t) = self.launch.clone() {
            self.start_ipc(t, false);
        } else if let Some(d) = &self.discovery {
            tracing::info!(
                dir = %d.dir.display(),
                "no plugin socket given; waiting for a plugin discovery file"
            );
            self.vm.plugin = PluginStatus::Waiting;
            self.discovery_scan(Instant::now());
        } else {
            tracing::warn!(
                "no plugin socket given (--ipc/--token or mvid:// URL) and no discovery \
                 directory; running unconnected"
            );
        }
        if self.share_on_start {
            self.start_screen();
        }
        self.publish();

        let mut stats = tokio::time::interval(Duration::from_secs(5));
        stats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut stats_poll = tokio::time::interval(STATS_INTERVAL);
        stats_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let deadline = self.next_deadline();
            let sleep = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d.into()).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let stats_on = self.stats_active();
            let forwarded = async {
                match self.forwarded.as_mut() {
                    Some(r) => r.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                Some(ev) = self.ipc_rx.recv() => self.on_ipc(ev),
                cmd = cmd_rx.recv() => match cmd {
                    None | Some(UiCommand::Quit) => break,
                    Some(c) => self.on_ui(c),
                },
                Some(ev) = self.be_rx.recv() => self.p2p.on_backend_event(ev),
                Some((id, ev)) = self.sfu_rx.recv() => self.on_sfu(id, ev),
                Some((kind, id, msg)) = self.err_rx.recv() => {
                    // Ignore errors of a source that was already replaced.
                    if self.local.get(&kind).is_some_and(|l| l.id == id) {
                        self.message(msg);
                        self.stop_local(kind);
                    }
                }
                Some((kind, id)) = self.live_rx.recv() => self.local_live(kind, id),
                Some(t) = forwarded => self.on_forwarded(t),
                _ = sleep => self.on_timeout(Instant::now()),
                _ = stats.tick(), if self.log_stats => self.log_frame_stats(),
                _ = stats_poll.tick(), if stats_on => self.poll_stats(),
                Some(r) = self.stats_rx.recv() => self.on_stats(r),
                Some(r) = self.cam_rx.recv() => self.on_cameras(r),
                Some((id, st)) = self.audio_rx.recv() => self.on_audio_status(id, st),
                Some(ev) = self.update_rx.recv() => self.on_update(ev),
            }
            self.try_pending_watch();
            self.update_sharing_prompt(Instant::now());
            self.drain_p2p();
            self.publish();
            if self.quit_requested {
                break;
            }
        }
        self.shutdown().await;
    }

    fn next_deadline(&self) -> Option<Instant> {
        [
            self.p2p.poll_timeout(),
            self.token.as_ref().map(|t| t.next_retry),
            self.token_wait.map(|w| w.0),
            self.discovery.as_ref().and_then(|d| d.next_scan),
            self.sfu_retry_at,
            self.sfu_settle_at,
            self.share_prompt_at,
            self.republish_at,
            self.updater.next_wake(self.cfg.auto_update),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    async fn shutdown(&mut self) {
        tracing::info!("shutting down");
        // An installed update the user did not restart for: finish it
        // quietly after exit (Windows runs the installer, without starting
        // mvid again).
        if let Some(p) = self.updater.shutdown() {
            let mut post = self.shared.post_exit.lock();
            if post.is_none() {
                *post = Some(p);
            }
        }
        self.p2p.shutdown();
        self.drain_p2p();
        self.leave_sfu();
        let kinds: Vec<StreamKind> = self.local.keys().copied().collect();
        for k in kinds {
            self.stop_local(k);
        }
        self.shared.audio.clear();
        if let Some(ipc) = &self.ipc {
            ipc.send(AppToPlugin::SetState {
                screen: false,
                camera: false,
                screen_audio: false,
            });
            ipc.send(AppToPlugin::Bye);
        }
        // Give the IPC writer a moment to flush.
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Stop reconnecting.
        self.ipc = None;
        if !matches!(self.vm.plugin, PluginStatus::Shutdown) {
            self.vm.plugin = PluginStatus::Disconnected {
                reason: "app quit".into(),
            };
        }
        self.publish();
        // Tell the window to close (no-op when it initiated the quit).
        self.shared.quit.store(true, Ordering::SeqCst);
        self.shared.frames.wake();
    }

    // ---------------------------------------------------------------- UI

    fn publish(&mut self) {
        self.vm.mode = self.bridge.mode().label();
        self.vm.bridge = self.bridge.bridge().map(|b| BridgeView {
            hash: b.hash.clone(),
            url: b.url.clone(),
            trusted: b.trusted.map(|t| t.label()),
        });
        self.vm.sharing_screen = self.local.contains_key(&StreamKind::Screen);
        self.vm.sharing_camera = self.local.contains_key(&StreamKind::Camera);
        self.vm.screen_audio = self.screen_audio_live();
        self.vm.screen_label = self
            .local
            .get(&StreamKind::Screen)
            .map(|l| {
                if l.live {
                    l.video.label().to_string()
                } else {
                    format!("{} (waiting for a picture…)", l.video.label())
                }
            })
            .unwrap_or_default();
        self.vm.users = self.users.clone();
        self.vm.channel_name = self.channel.as_ref().map(|c| c.1.clone());
        self.vm.sfu_watching = self.sfu_wanted.clone();
        if self.vm.config != self.cfg {
            self.vm.config = self.cfg.clone();
        }
        self.vm.update = self.updater.view(&self.cfg.update_dismissed);
        self.vm.consent = if self.cfg.p2p_consent {
            ConsentState::Always
        } else if self.p2p_allowed() {
            ConsentState::ThisServer
        } else {
            ConsentState::Ask
        };
        // Repaint the window only when something it shows changed (this
        // runs after every controller event).
        {
            let mut vm = self.shared.vm.lock();
            if *vm == self.vm {
                return;
            }
            *vm = self.vm.clone();
        }
        if let Some(f) = &self.on_view {
            f(&self.vm);
        }
        self.shared.frames.wake();
    }

    fn message(&mut self, m: impl Into<String>) {
        let m = m.into();
        tracing::info!(message = %m, "user notice");
        self.vm.messages.push_back(m);
        while self.vm.messages.len() > MAX_MESSAGES {
            self.vm.messages.pop_front();
        }
    }

    // ------------------------------------------------------- P2P consent

    /// Whether the user allowed direct connections (always, or on this
    /// server for this run).
    fn p2p_allowed(&self) -> bool {
        self.cfg.p2p_consent
            || self
                .p2p_session_consent
                .as_ref()
                .is_some_and(|h| self.vm.server_connected && *h == self.server_hash)
    }

    /// Give the P2P manager the policy for the current consent state.
    /// Allowing serves held requests; consent that no longer applies (other
    /// server) only takes effect after `P2pManager::reset`, so no session
    /// that could still produce an offer or answer exists then.
    fn sync_policy(&mut self) {
        let want = direct_policy(self.p2p_allowed(), self.headless);
        if self.p2p.policy() != want {
            tracing::debug!(?want, "direct connection policy");
            self.p2p.set_policy(want, Instant::now());
        }
    }

    /// Show, update or hide the "connect directly?" prompt.
    fn refresh_p2p_prompt(&mut self) {
        let p = P2pPrompt {
            watch: self.consent_watches.clone(),
            viewers: self.held_viewers.clone(),
            sharing: self.prompt_sharing,
            ice_hosts: ice_hosts(&self.cfg),
        };
        self.vm.p2p_prompt = (!self.p2p_allowed() && !self.headless && !p.is_empty()).then_some(p);
    }

    /// We share while only direct connections could reach viewers (P2P
    /// mode, connected, no consent).
    fn sharing_needs_consent(&self) -> bool {
        self.vm.server_connected
            && self.ipc_up
            && self.bridge.mode() == Mode::P2p
            && self.local.values().any(|l| l.live)
            && !self.p2p_allowed()
    }

    /// Ask about sharing without a bridge whenever that is the situation,
    /// however it came about: a share going live in P2P mode, sharing
    /// before the plugin or server connected (`--share-screen`), sharing on
    /// through a reconnect or server change, or a bridge fallback. The
    /// prompt closes when the situation ends (sharing stopped, bridge in
    /// use, consent given). Watch requests are held by the P2P manager in
    /// any case; this only asks before the first one arrives.
    fn update_sharing_prompt(&mut self, now: Instant) {
        if !self.sharing_needs_consent() {
            self.share_prompt_at = None;
            self.sharing_declined = false;
            self.share_warned = false;
            if self.prompt_sharing {
                self.prompt_sharing = false;
                self.refresh_p2p_prompt();
            }
            return;
        }
        if self.headless {
            if !self.share_warned {
                self.share_warned = true;
                tracing::warn!(
                    "sharing without a video bridge: direct (P2P) viewers are refused \
                     (set p2p_consent = true in the config to allow them)"
                );
            }
            return;
        }
        if self.prompt_sharing || self.sharing_declined {
            return;
        }
        let at = *self.share_prompt_at.get_or_insert_with(|| {
            self.server_since
                .map_or(now, |t| t + SHARE_PROMPT_DELAY)
                .max(now)
        });
        if at <= now {
            self.share_prompt_at = None;
            self.prompt_sharing = true;
            self.refresh_p2p_prompt();
        }
    }

    fn answer_p2p(&mut self, answer: P2pAnswer) {
        let now = Instant::now();
        let watches = std::mem::take(&mut self.consent_watches);
        self.prompt_sharing = false;
        self.share_prompt_at = None;
        match answer {
            P2pAnswer::Cancel => {
                tracing::info!("direct connections declined");
                for (session, kind) in watches {
                    let who = self.vm.user_name(session);
                    self.message(format!(
                        "Not watching {who}'s {}: direct connection cancelled",
                        kind.as_str()
                    ));
                }
                let mut asked: Vec<String> = Vec::new();
                for (session, _) in &self.held_viewers {
                    let who = self.vm.user_name(*session);
                    if !asked.contains(&who) {
                        asked.push(who);
                    }
                }
                // Rejects held requests; drain_p2p updates held_viewers.
                self.p2p.decline_held(now);
                if !asked.is_empty() {
                    self.message(format!(
                        "Turned away {}: not asked about again for {} minutes",
                        asked.join(", "),
                        P2pConfig::default().decline_quiet.as_secs() / 60
                    ));
                }
                if self.sharing_needs_consent() {
                    self.sharing_declined = true;
                    self.message(
                        "Still sharing, but nobody watches directly: you are asked again when \
                         someone wants to watch",
                    );
                }
            }
            P2pAnswer::Once | P2pAnswer::Always => {
                tracing::info!(
                    always = answer == P2pAnswer::Always,
                    "direct connections allowed"
                );
                // Only for the server the prompt was about (a stale answer
                // after a disconnect grants nothing for the next server).
                if self.vm.server_connected {
                    self.p2p_session_consent = Some(self.server_hash.clone());
                }
                if answer == P2pAnswer::Always && !self.cfg.p2p_consent {
                    self.cfg.p2p_consent = true;
                    self.save_config();
                }
                // Serves the held requests.
                self.sync_policy();
                for (session, kind) in watches {
                    if !self.watch(session, kind) {
                        self.queue_watch(session, kind);
                    }
                }
            }
        }
        self.refresh_p2p_prompt();
    }

    /// Retry watching `session`'s `kind` later (see `pending_watches`).
    fn queue_watch(&mut self, session: u32, kind: StreamKind) {
        if self.pending_watches.contains(&(session, kind)) {
            return;
        }
        if self.pending_watches.len() >= MAX_PENDING_WATCHES {
            self.pending_watches.remove(0);
        }
        self.pending_watches.push((session, kind));
    }

    fn save_config(&mut self) {
        let Some(store) = &self.cfg_store else {
            return;
        };
        match crate::store::save_config(&self.cfg, store.as_ref(), self.token_store.as_deref()) {
            Ok(()) => self.vm.settings_unsaved = None,
            Err(e) => {
                tracing::warn!(error = %e, "saving config failed");
                self.vm.settings_unsaved = Some(format!(
                    "Settings could not be saved ({e}); changes last until mvid closes."
                ));
                self.message(format!("Could not save settings: {e}"));
            }
        }
    }

    fn on_ui(&mut self, cmd: UiCommand) {
        match cmd {
            UiCommand::StartScreen => self.start_screen(),
            UiCommand::StartScreenSource(c) => self.start_screen_with(Some(c)),
            UiCommand::StartCamera => self.start_camera(),
            UiCommand::Stop(kind) => self.stop_local(kind),
            UiCommand::Watch { session, kind } => {
                if !self.watch(session, kind) {
                    self.queue_watch(session, kind);
                    self.message("Waiting for the video bridge before watching directly");
                }
            }
            UiCommand::Unwatch { session, kind } => {
                if self.sfu_wanted.remove(&(session, kind))
                    && let Some(s) = &self.sfu
                {
                    s.send(SfuCommand::Unsubscribe { session, kind });
                }
                self.p2p.unwatch(session, kind);
                self.consent_watches.retain(|w| *w != (session, kind));
                self.pending_watches.retain(|w| *w != (session, kind));
                self.refresh_p2p_prompt();
            }
            UiCommand::AnswerTofu { prompt, trust } => {
                self.vm.tofu = None;
                self.tofu_queue
                    .retain(|p| p.bridge_hash != prompt.bridge_hash);
                if trust {
                    self.cfg
                        .pin_bridge(&prompt.server_hash, &prompt.bridge_hash);
                    self.save_config();
                    self.message(format!(
                        "Trusted video bridge {} for this server",
                        short_hash(&prompt.bridge_hash)
                    ));
                    if self.bridge.reevaluate(&self.cfg) {
                        self.ensure_mode();
                    }
                } else {
                    self.bridge
                        .decline(&prompt.server_hash, &prompt.bridge_hash);
                }
                self.next_tofu();
            }
            UiCommand::AnswerP2p(answer) => self.answer_p2p(answer),
            UiCommand::ClearMessages => self.vm.messages.clear(),
            UiCommand::SetVideoSettings(v) => self.set_video_settings(v),
            UiCommand::SetCamera { device, id } => self.set_camera(device, id),
            UiCommand::RefreshCameras => self.refresh_cameras(),
            UiCommand::ResetP2pConsent => self.reset_p2p_consent(),
            UiCommand::SetAutostart(on) => self.set_autostart(on),
            UiCommand::SetNetwork { ice_servers, turn } => self.set_network(ice_servers, turn),
            UiCommand::SetLogLevel(level) => {
                self.cfg.log_level = normalize_log_level(&level);
                self.save_config();
                if let Err(e) = crate::logging::apply_level(&self.cfg.log_level) {
                    tracing::info!(error = %e, "log level not applied");
                }
            }
            UiCommand::SetStatsWanted(tiles) => {
                self.stats_wanted = tiles.into_iter().collect();
                if !self.stats_active() {
                    self.clear_stats();
                }
            }
            UiCommand::SetStreamGain { tile, gain } => self.shared.audio.set_gain(tile, gain),
            UiCommand::SetP2pMaxViewers(n) => {
                let n = n.clamp(1, crate::config::P2P_MAX_VIEWERS_LIMIT);
                if self.cfg.p2p_max_viewers != n {
                    self.cfg.p2p_max_viewers = n;
                    // New watch requests only; nobody watching is cut off.
                    self.p2p.set_max_viewers(n);
                    self.save_config();
                }
            }
            UiCommand::SetRelay { enabled, capacity } => {
                let capacity = capacity.min(crate::config::P2P_RELAY_CAPACITY_LIMIT);
                if self.cfg.p2p_relay != enabled
                    || self.cfg.p2p_relay_capacity != capacity
                    || !self.cfg.p2p_relay_asked
                {
                    self.cfg.p2p_relay = enabled;
                    self.cfg.p2p_relay_capacity = capacity;
                    // Any choice answers "Help others watch this stream?".
                    self.cfg.p2p_relay_asked = true;
                    // Ends surplus relay sessions with Bye.
                    self.p2p.set_relay_capacity(self.cfg.relay_capacity());
                    self.save_config();
                }
            }
            UiCommand::SetAutoUpdate(on) => {
                if self.cfg.auto_update != on {
                    self.cfg.auto_update = on;
                    self.save_config();
                    // Turning it on checks soon if none ran lately.
                    self.updater.poll(on);
                }
            }
            UiCommand::CheckForUpdates => self.updater.check_now(),
            UiCommand::InstallUpdate { stop_streams } => self.install_update(stop_streams),
            UiCommand::DismissUpdate(version) => {
                if self.cfg.update_dismissed != version {
                    self.cfg.update_dismissed = version;
                    self.save_config();
                }
            }
            UiCommand::Quit => {}
        }
    }

    // ------------------------------------------------------------ updates

    /// Something is shared, watched or relayed (an update restarts mvid).
    fn streaming(&self) -> bool {
        !self.local.is_empty()
            || !self.vm.watches.is_empty()
            || !self.sfu_wanted.is_empty()
            || !self.vm.relaying.is_empty()
    }

    /// The Update button, and "Restart now" once an update is installed.
    fn install_update(&mut self, stop_streams: bool) {
        if self.streaming() && !stop_streams {
            self.message(
                "Updating restarts mvid: stop sharing and watching first, or confirm the update.",
            );
            return;
        }
        if self.updater.ready_to_restart() {
            self.restart_for_update();
            return;
        }
        if !self.updater.busy() {
            self.update_confirmed = stop_streams && self.streaming();
        }
        if let Err(e) = self.updater.install() {
            self.message(e);
        }
    }

    fn on_update(&mut self, ev: UpdateEvent) {
        if !self.updater.on_event(ev) {
            return;
        }
        // Installed. The click on Update may be minutes old: something
        // shared or watched since then is not stopped without a new click
        // (unless the click was "Update anyway" during a share or watch).
        if self.streaming() && !self.update_confirmed {
            self.message(
                "The update is installed. Click \"Restart now\" when you are done sharing and \
                 watching.",
            );
        } else {
            self.restart_for_update();
        }
    }

    /// Quit and run the installed update's post-exit step.
    fn restart_for_update(&mut self) {
        if let Some(p) = self.updater.take_restart() {
            *self.shared.post_exit.lock() = Some(p);
            self.message("Restarting to finish the update…");
            // The normal shutdown stops streams and tells the plugin.
            self.quit_requested = true;
        }
    }

    // ------------------------------------------------------------ settings

    /// The effective encoder settings of `kind` as SFU publish options.
    fn publish_params(&self, kind: StreamKind) -> PublishParams {
        let mut p = PublishParams::from_settings(&self.cfg.video.effective(kind), &self.encodable);
        p.pre_encoded = self
            .local
            .get(&kind)
            .and_then(|l| l.video.pre_encoded_codec());
        p
    }

    /// Apply new video settings live and save them: capture caps at once,
    /// P2P encoders in place (bitrate, frame rate, degradation; the codec
    /// preference for new viewers), the SFU by republishing (debounced).
    fn set_video_settings(&mut self, new: VideoSettings) {
        let new = new.sanitized();
        if new == self.cfg.video {
            return;
        }
        let old = std::mem::replace(&mut self.cfg.video, new);
        self.save_config();
        let keep_awake = self.cfg.video.keep_screen_awake;
        self.shared
            .keep_awake
            .send_if_modified(|v| std::mem::replace(v, keep_awake) != keep_awake);
        for kind in [StreamKind::Screen, StreamKind::Camera] {
            let (a, b) = (old.effective(kind), self.cfg.video.effective(kind));
            if a == b {
                continue;
            }
            tracing::info!(
                kind = kind.as_str(),
                quality = ?self.cfg.video.stream(kind).quality,
                max_height = b.max_height,
                max_fps = b.max_fps,
                max_kbps = b.max_bitrate_kbps,
                codecs = ?b.codecs.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
                "video settings changed"
            );
            if let Some(l) = self.limits.get(&kind) {
                l.set(b.max_height, b.max_fps);
                l.set_adapt_size(b.degradation != crate::settings::Degradation::KeepResolution);
                l.set_max_bitrate(b.max_bitrate_bps());
            }
            self.p2p.backend_mut().set_send_params(kind, b.clone());
            if size_change_needs_restart(&a, &b) && self.is_live(kind) && self.sfu.is_some() {
                // The source's declared size (which LiveKit sizes the
                // simulcast layers from) is fixed when it is created.
                self.message(match kind {
                    StreamKind::Screen => {
                        "The new picture size is fully used by the video bridge the next \
                         time you start sharing your screen"
                    }
                    StreamKind::Camera => {
                        "The new picture size is fully used by the video bridge the next \
                         time you start your camera"
                    }
                });
            }
            if a.needs_republish(&b) && self.is_live(kind) && self.sfu.is_some() {
                self.republish.insert(kind);
                self.republish_at = Some(Instant::now() + REPUBLISH_DELAY);
            }
        }
        if old.share_audio != self.cfg.video.share_audio {
            self.share_audio_changed();
        }
        if old.watch_buffer_ms != self.cfg.video.watch_buffer_ms {
            let seconds = crate::settings::watch_buffer_seconds(self.cfg.video.watch_buffer_ms);
            tracing::info!(
                ms = self.cfg.video.watch_buffer_ms,
                "receive buffering changed"
            );
            self.p2p.backend_mut().set_receive_buffer(seconds);
            if let Some(s) = &self.sfu {
                s.send(SfuCommand::SetReceiveBuffer { seconds });
            }
        }
        if old.screen_content != self.cfg.video.screen_content
            && self.local.contains_key(&StreamKind::Screen)
        {
            self.message(
                "Sharp/smooth tuning fully applies the next time you start sharing your screen",
            );
        }
    }

    /// "Share computer audio" was switched. Off applies at once (capture
    /// stops, viewers are told); on applies from the next screen share (on
    /// macOS the picker choice it needs was made already).
    fn share_audio_changed(&mut self) {
        if self.cfg.video.share_audio {
            if self.local.contains_key(&StreamKind::Screen) && self.screen_audio.is_none() {
                self.message(
                    "Computer audio is shared from the next time you start sharing your screen",
                );
            }
        } else if self.screen_audio.is_some() && !self.test_tone {
            self.stop_screen_audio();
            if let Some(s) = &self.sfu {
                s.send(SfuCommand::UnpublishAudio);
            }
            self.send_state();
            self.message("Computer audio is no longer shared");
        }
    }

    /// Republish the kinds whose SFU encoder settings changed.
    fn republish_now(&mut self) {
        self.republish_at = None;
        for kind in std::mem::take(&mut self.republish) {
            let Some(l) = self.local.get(&kind).filter(|l| l.live) else {
                continue;
            };
            let source = l.video.source();
            let params = self.publish_params(kind);
            let audio = self.audio_source(kind);
            if let Some(s) = &self.sfu {
                tracing::info!(kind = kind.as_str(), "republishing with new settings");
                s.send(SfuCommand::Publish {
                    kind,
                    source,
                    params,
                    audio,
                });
            }
        }
    }

    fn set_camera(&mut self, device: u32, id: String) {
        if self.cfg.camera_device == device && self.cfg.camera_id == id {
            return;
        }
        self.cfg.camera_device = device;
        self.cfg.camera_id = id;
        self.save_config();
        if self.local.contains_key(&StreamKind::Camera) {
            self.stop_local(StreamKind::Camera);
            self.start_camera();
        }
    }

    fn refresh_cameras(&mut self) {
        if self.vm.cameras_loading {
            return;
        }
        #[cfg(feature = "camera")]
        {
            self.vm.cameras_loading = true;
            let tx = self.cam_tx.clone();
            tokio::task::spawn_blocking(move || {
                let _ = tx.send(crate::media::camera::list_cameras());
            });
        }
        #[cfg(not(feature = "camera"))]
        {
            let _ = &self.cam_tx;
            self.vm.cameras_error = Some("camera support is not included in this build".into());
        }
    }

    fn on_cameras(&mut self, r: Result<Vec<CameraEntry>, String>) {
        self.vm.cameras_loading = false;
        match r {
            Ok(list) => {
                tracing::debug!(cameras = list.len(), "camera list");
                self.vm.cameras = list;
                self.vm.cameras_error = None;
            }
            Err(e) => {
                tracing::info!(error = %e, "listing cameras failed");
                self.vm.cameras = Vec::new();
                self.vm.cameras_error = Some(e);
            }
        }
    }

    /// Back to asking before direct connections. Running ones go on; the
    /// consent gating itself is unchanged.
    fn reset_p2p_consent(&mut self) {
        tracing::info!("direct connection consent reset");
        let saved = self.cfg.p2p_consent;
        self.cfg.p2p_consent = false;
        self.p2p_session_consent = None;
        if saved {
            self.save_config();
        }
        self.sync_policy();
        self.refresh_p2p_prompt();
        self.message("mvid will ask again before connecting directly");
    }

    fn set_autostart(&mut self, on: bool) {
        let Some(path) = self.autostart_path.clone() else {
            self.message("Cannot save \"start with Mumble\": no settings folder");
            return;
        };
        #[cfg(feature = "gui")]
        if let Err(e) = autostart::set(&path, on, autostart::app_location().as_deref()) {
            tracing::warn!(error = %e, path = %path.display(), "autostart marker");
            self.message(format!("Could not save \"start with Mumble\": {e}"));
        }
        #[cfg(not(feature = "gui"))]
        let _ = on;
        self.vm.autostart = Some(autostart_enabled(&path));
    }

    fn set_network(&mut self, ice_servers: Vec<String>, turn: Option<TurnConfig>) {
        self.cfg.ice_servers = ice_servers
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.cfg.turn = turn
            .map(|mut t| {
                t.urls = t
                    .urls
                    .into_iter()
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty())
                    .collect();
                t
            })
            .filter(|t| !t.urls.is_empty());
        self.save_config();
        let servers = self.cfg.ice_servers();
        self.p2p.backend_mut().set_ice_servers(servers);
        self.refresh_p2p_prompt();
    }

    // ---------------------------------------------------------- statistics

    fn stats_active(&self) -> bool {
        self.cfg.video.show_stats_all || !self.stats_wanted.is_empty()
    }

    fn clear_stats(&mut self) {
        self.shared.stats_idle.lock().clear();
        self.stats_cur.clear();
        self.stats_prev.clear();
        self.shared.stats.lock().clear();
    }

    /// Ask every connection of the tiles with an overlay for its stats;
    /// the answers arrive as [`StatsReport`]s ([`Core::on_stats`]).
    fn poll_stats(&mut self) {
        let tiles: Vec<TileKey> = if self.cfg.video.show_stats_all {
            self.shared.frames.tiles()
        } else {
            self.stats_wanted.iter().copied().collect()
        };
        let mut idle = HashMap::new();
        for &tile in &tiles {
            let sources = self.p2p.backend().stats_sources(tile);
            let mut polled = !sources.is_empty();
            for (peer, pc) in sources {
                let tx = self.stats_tx.clone();
                tokio::spawn(async move {
                    match pc.get_stats().await {
                        Ok(stats) => {
                            let _ = tx.send(StatsReport {
                                tile,
                                via: Via::P2p { peer },
                                stats,
                            });
                        }
                        Err(e) => tracing::debug!(error = %e, "p2p stats"),
                    }
                });
            }
            let in_room = match tile.owner {
                Owner::Local => self.is_live(tile.kind),
                Owner::Remote(s) => self.vm.sfu_streams.contains(&(s, tile.kind)),
            };
            if in_room && let Some(s) = &self.sfu {
                polled = true;
                s.send(SfuCommand::Stats {
                    tile,
                    reply: self.stats_tx.clone(),
                });
            }
            if !polled && let Some(why) = stats_idle_reason(tile, self.is_live(tile.kind)) {
                idle.insert(tile, why);
            }
        }
        *self.shared.stats_idle.lock() = idle;
        let now = Instant::now();
        self.stats_cur.retain(|t, m| {
            m.retain(|_, (_, at)| now.saturating_duration_since(*at) < STATS_MAX_AGE);
            tiles.contains(t) && !m.is_empty()
        });
        self.stats_prev.retain(|(t, _), _| tiles.contains(t));
        self.publish_stats();
    }

    fn on_stats(&mut self, r: StatsReport) {
        if !self.stats_active() {
            return;
        }
        let now = Instant::now();
        let key = (r.tile, r.via);
        let (mut s, counters) = crate::stats::summarize(&r.stats, self.stats_prev.get(&key), now);
        if let Some(a) = s.audio.as_mut()
            && a.level_dbfs.is_none()
        {
            let meter = match r.tile.owner {
                Owner::Local => self.shared.screen_audio_meter.lock().clone(),
                Owner::Remote(_) => self.shared.audio.meter(r.tile),
            };
            a.level_dbfs = meter.map(|m| f64::from(m.rms_dbfs()));
        }
        s.label = match (r.via, r.tile.owner) {
            (Via::Sfu, _) => "SFU".into(),
            (Via::P2p { peer }, Owner::Local) => {
                let name = self
                    .users
                    .iter()
                    .find(|u| u.session == peer)
                    .map_or_else(|| format!("#{peer}"), |u| u.name.clone());
                format!("P2P → {name}")
            }
            (Via::P2p { .. }, Owner::Remote(origin)) => {
                relayed_label(&self.vm, origin, r.tile.kind)
            }
        };
        self.stats_prev.insert(key, counters);
        self.stats_cur
            .entry(r.tile)
            .or_default()
            .insert(r.via, (s, now));
        self.publish_stats();
    }

    fn publish_stats(&self) {
        let map: HashMap<TileKey, Vec<VideoStats>> = self
            .stats_cur
            .iter()
            .map(|(t, m)| (*t, m.values().map(|(s, _)| s.clone()).collect()))
            .collect();
        *self.shared.stats.lock() = map;
        self.shared.frames.wake();
    }

    fn on_forwarded(&mut self, t: LaunchTarget) {
        tracing::info!(watch = ?t.watch, "launch request forwarded (second instance or URL)");
        if let Some(v) = self.ipc_mismatch.get(&target_key(&t)) {
            tracing::warn!(
                ipc_version = *v,
                "forwarded launch target speaks another IPC version; ignored"
            );
            return;
        }
        if let Some((session, kind)) = t.watch {
            self.queue_watch(session, kind);
        }
        let target_changed = self
            .launch
            .as_ref()
            .is_none_or(|l| l.token != t.token || l.ipc != t.ipc);
        self.launch = Some(t.clone());
        match &self.ipc {
            Some(ipc) if target_changed => {
                ipc.set_target(t);
                // The current session is going away and the reconnect drops
                // whatever is queued for it, so act on nothing (pending watch
                // included) until the new connection's Welcome / snapshot.
                if self.ipc_up {
                    self.ipc_up = false;
                    self.reset_server();
                }
                self.pending_sends.clear();
                self.vm.plugin = PluginStatus::Connecting;
                // An explicit target: reconnect to it like to a `--ipc` one.
                self.ipc_from_discovery = false;
            }
            Some(_) => {}
            None => self.start_ipc(t, false),
        }
        self.try_pending_watch();
    }

    fn log_frame_stats(&self) {
        for tile in self.shared.frames.tiles() {
            if let Some(f) = self.shared.frames.get(tile) {
                let who = match tile.owner {
                    Owner::Local => "local".to_string(),
                    Owner::Remote(s) => format!("session {s}"),
                };
                tracing::info!(
                    tile = %who,
                    kind = tile.kind.as_str(),
                    frames = f.received,
                    width = f.source_width,
                    height = f.source_height,
                    "frame stats"
                );
            }
        }
    }

    // ---------------------------------------------------------- local media

    fn capture_error_fn(&self, kind: StreamKind, id: u64) -> ErrorFn {
        let tx = self.err_tx.clone();
        Arc::new(move |msg| {
            let _ = tx.send((kind, id, msg));
        })
    }

    fn live_fn(&self, kind: StreamKind, id: u64) -> LiveFn {
        let tx = self.live_tx.clone();
        Arc::new(move || {
            let _ = tx.send((kind, id));
        })
    }

    fn start_screen(&mut self) {
        self.start_screen_with(None);
    }

    /// Share `choice` (`None`: the main screen / system picker).
    fn start_screen_with(&mut self, choice: Option<crate::media::capture_source::ScreenChoice>) {
        if self.local.contains_key(&StreamKind::Screen) {
            return;
        }
        let preview: Arc<dyn FrameSink> = self.shared.frames.clone();
        self.local_id += 1;
        let id = self.local_id;
        // Before the video capture: on macOS the audio side has to watch the
        // picker before it opens.
        let audio = self.start_screen_audio(id, choice.as_ref().map(|c| c.audio_selection()));
        let on_live = self.live_fn(StreamKind::Screen, id);
        let params = self.cfg.video.effective(StreamKind::Screen);
        let limits = self.limit(StreamKind::Screen, &params);
        // Text: libwebrtc's screencast mode (sharp, keeps resolution).
        // Motion: a regular video source (smooth). Fixed per source.
        let is_screencast = self.cfg.video.screen_content == ScreenContent::Text;
        // GPU H.264 (Windows) when on and a hardware encoder opens.
        let gpu_encode = self.cfg.video.gpu_encode.then(|| GpuEncode {
            bitrate_bps: params.max_bitrate_bps().min(u64::from(u32::MAX)) as u32,
            codec: crate::settings::gpu_codec(&params.codecs),
        });
        let res = if self.test_pattern {
            let p = TestPattern::new(1280, 720, params.max_fps);
            let (width, height) = capped_size(1280, 720, params.max_height);
            LocalVideo::start_with(
                SourceOptions {
                    kind: StreamKind::Screen,
                    label: "Test pattern",
                    resolution: VideoResolution { width, height },
                    is_screencast,
                    limits: Some(limits),
                    gpu_encode,
                },
                Some(preview),
                Some(on_live),
                move |out, stop| p.run(out, stop),
            )
        } else {
            start_screen_capture(
                &params,
                choice.as_ref(),
                is_screencast,
                gpu_encode,
                limits,
                preview,
                on_live,
                self.capture_error_fn(StreamKind::Screen, id),
            )
        };
        match res {
            Ok(l) => {
                if let Some(audio) = audio {
                    self.p2p.backend_mut().set_local_audio(Some(audio.track()));
                    *self.shared.screen_audio_meter.lock() = Some(audio.meter());
                    self.screen_audio = Some(ScreenAudioShare { audio, id });
                }
                self.local_started(l, id);
            }
            Err(e) => {
                if let Some(audio) = audio {
                    tokio::task::spawn_blocking(move || audio.stop());
                }
                self.message(format!("Could not start screen sharing: {e}"));
            }
        }
    }

    /// Computer audio for the screen share `id`, when wanted: the setting
    /// (not with the test pattern, which is no real screen) or `--test-tone`.
    fn start_screen_audio(
        &mut self,
        id: u64,
        selection: Option<crate::media::audio_capture::ShareSelection>,
    ) -> Option<ScreenAudio> {
        let wanted = self.test_tone || (self.cfg.video.share_audio && !self.test_pattern);
        if !wanted {
            return None;
        }
        self.audio_notified = false;
        let tx = self.audio_tx.clone();
        let res = ScreenAudio::start(
            ScreenAudioOptions {
                mumble_pid: self.mumble_pid,
                test_tone: self.test_tone,
                selection,
            },
            Arc::new(move |st| {
                let _ = tx.send((id, st));
            }),
        );
        match res {
            Ok(a) => Some(a),
            Err(e) => {
                self.message(format!("Computer audio is not shared: {e}"));
                None
            }
        }
    }

    /// Mumble's PID changed (Welcome, or the plugin went away): a running
    /// screen-audio capture is re-targeted so the current Mumble stays out.
    fn set_mumble_pid(&mut self, pid: Option<u32>) {
        if self.mumble_pid == pid {
            return;
        }
        tracing::info!(?pid, "Mumble process");
        self.mumble_pid = pid;
        if let Some(s) = &self.screen_audio {
            s.audio.set_mumble_pid(pid);
        }
    }

    /// Stops the screen share's computer audio (share ended, or the setting
    /// was switched off). Viewers keep the (now silent) track.
    fn stop_screen_audio(&mut self) {
        self.p2p.backend_mut().set_local_audio(None);
        *self.shared.screen_audio_meter.lock() = None;
        if let Some(s) = self.screen_audio.take() {
            // Joins the pump thread (and the OS capture's teardown).
            tokio::task::spawn_blocking(move || s.audio.stop());
        }
        self.shared.audio.set_suppressed(false);
    }

    /// A status change of the screen share `id`'s audio.
    fn on_audio_status(&mut self, id: u64, st: AudioStatus) {
        if self.screen_audio.as_ref().is_none_or(|s| s.id != id) {
            return;
        }
        match &st {
            AudioStatus::Capturing { self_excluded, .. } => {
                // Our playback would be captured and sent back unless excluded.
                self.shared.audio.set_suppressed(!*self_excluded);
                if !*self_excluded && !self.suppress_noticed {
                    self.suppress_noticed = true;
                    self.message(SUPPRESS_NOTICE);
                }
                // Published only while capturing (a capture that starts after
                // the video went live is added now; no-op if published).
                if self.is_live(StreamKind::Screen)
                    && let (Some(sfu), Some(a)) = (&self.sfu, &self.screen_audio)
                {
                    sfu.send(SfuCommand::PublishAudio {
                        audio: a.audio.source(),
                    });
                }
            }
            AudioStatus::Unavailable(e) => {
                self.shared.audio.set_suppressed(false);
                // Viewers would subscribe to a dead track. The ScreenAudio stays:
                // a new picker selection or Mumble's PID can bring audio back.
                if let Some(sfu) = &self.sfu {
                    sfu.send(SfuCommand::UnpublishAudio);
                }
                if !self.audio_notified {
                    self.audio_notified = true;
                    self.message(e.to_string());
                }
            }
            AudioStatus::Warning(e) => {
                if !self.audio_notified {
                    self.audio_notified = true;
                    self.message(e.to_string());
                }
                return;
            }
            AudioStatus::Starting | AudioStatus::Stopped => {}
        }
        self.send_state();
    }

    /// The screen share is announced and carries computer audio now.
    fn screen_audio_live(&self) -> bool {
        self.is_live(StreamKind::Screen)
            && self
                .screen_audio
                .as_ref()
                .is_some_and(|s| s.audio.is_capturing())
    }

    /// The audio source published next to `kind` in the SFU: only while it
    /// captures (otherwise [`Self::on_audio_status`] adds it later).
    fn audio_source(
        &self,
        kind: StreamKind,
    ) -> Option<livekit::webrtc::audio_source::native::NativeAudioSource> {
        (kind == StreamKind::Screen)
            .then(|| {
                self.screen_audio
                    .as_ref()
                    .filter(|s| s.audio.is_capturing())
                    .map(|s| s.audio.source())
            })
            .flatten()
    }

    fn start_camera(&mut self) {
        if self.local.contains_key(&StreamKind::Camera) {
            return;
        }
        #[cfg(feature = "camera")]
        {
            use crate::media::camera::{self, CameraSettings, NokhwaCamera};
            let params = self.cfg.video.effective(StreamKind::Camera);
            let limits = self.limit(StreamKind::Camera, &params);
            // The source declares the capped size (LiveKit sizes simulcast
            // layers from it). The camera is asked for at least 720p30, so
            // raising the caps later (up to that) works without reopening
            // it; anything above the caps is scaled down / paced before
            // encoding.
            let (width, height) = declared_size(params.max_height, 720);
            let (req_h, req_fps) = camera_request(&params);
            let (req_w, req_h) = declared_size(req_h, 720);
            let settings = CameraSettings {
                device: self.cfg.camera_device,
                id: self.cfg.camera_id.clone(),
                width: req_w,
                height: req_h,
                fps: req_fps,
            };
            self.local_id += 1;
            let id = self.local_id;
            let on_err = self.capture_error_fn(StreamKind::Camera, id);
            let on_live = self.live_fn(StreamKind::Camera, id);
            let preview: Arc<dyn FrameSink> = self.shared.frames.clone();
            let fps = settings.fps;
            let res = LocalVideo::start_with(
                SourceOptions {
                    kind: StreamKind::Camera,
                    label: "Camera",
                    resolution: VideoResolution { width, height },
                    is_screencast: false,
                    limits: Some(limits),
                    gpu_encode: None,
                },
                Some(preview),
                Some(on_live),
                move |out, stop| {
                    let stop_open = stop.clone();
                    camera::run(
                        move || NokhwaCamera::open_with_stop(&settings, &stop_open),
                        fps,
                        out,
                        stop,
                        on_err,
                    )
                },
            );
            match res {
                Ok(l) => self.local_started(l, id),
                Err(e) => self.message(format!("Could not start camera: {e}")),
            }
        }
        #[cfg(not(feature = "camera"))]
        self.message("Camera support is not included in this build");
    }

    /// The capture caps of `kind`, set to `params`.
    fn limit(&self, kind: StreamKind, params: &StreamParams) -> Arc<CaptureLimits> {
        let l = self.limits[&kind].clone();
        l.set(params.max_height, params.max_fps);
        l.set_adapt_size(params.degradation != crate::settings::Degradation::KeepResolution);
        l.set_max_bitrate(params.max_bitrate_bps());
        l
    }

    /// A capture thread is running. Nothing is announced until its first
    /// frame ([`Core::local_live`]): the macOS picker or a permission prompt
    /// may still be open, and may be cancelled.
    fn local_started(&mut self, l: LocalVideo, id: u64) {
        let kind = l.kind();
        self.p2p
            .backend_mut()
            .set_local_track(kind, Some(l.track()));
        self.p2p
            .backend_mut()
            .set_local_pre_encoded(kind, l.pre_encoded_codec());
        self.local.insert(
            kind,
            Local {
                video: l,
                id,
                live: false,
            },
        );
    }

    /// The source `id` of `kind` produced its first frame: announce it.
    fn local_live(&mut self, kind: StreamKind, id: u64) {
        let Some(l) = self.local.get_mut(&kind).filter(|l| l.id == id && !l.live) else {
            return;
        };
        l.live = true;
        let source = l.video.source();
        tracing::info!(kind = kind.as_str(), "local source live");
        self.p2p.set_sharing(kind, true);
        let params = self.publish_params(kind);
        let audio = self.audio_source(kind);
        if let Some(s) = &self.sfu {
            s.send(SfuCommand::Publish {
                kind,
                source,
                params,
                audio,
            });
        }
        // A new share: ask about direct viewers again even if a sharing
        // prompt was cancelled (update_sharing_prompt does the asking).
        self.sharing_declined = false;
        self.send_state();
    }

    fn stop_local(&mut self, kind: StreamKind) {
        let Some(l) = self.local.remove(&kind) else {
            return;
        };
        if l.live {
            self.p2p.set_sharing(kind, false);
            if let Some(s) = &self.sfu {
                s.send(SfuCommand::Unpublish { kind });
            }
        }
        self.p2p.backend_mut().set_local_track(kind, None);
        self.p2p.backend_mut().set_local_pre_encoded(kind, None);
        if kind == StreamKind::Screen {
            self.stop_screen_audio();
        }
        // Joining the capture thread may block briefly (camera read).
        let video = l.video;
        tokio::task::spawn_blocking(move || drop(video));
        self.send_state();
    }

    fn is_live(&self, kind: StreamKind) -> bool {
        self.local.get(&kind).is_some_and(|l| l.live)
    }

    fn send_state(&self) {
        if let Some(ipc) = &self.ipc {
            ipc.send(AppToPlugin::SetState {
                screen: self.is_live(StreamKind::Screen),
                camera: self.is_live(StreamKind::Camera),
                screen_audio: self.screen_audio_live(),
            });
        }
    }

    // ----------------------------------------------------------------- P2P

    /// Watch `session`'s `kind`. Returns false if this has to wait (SFU mode,
    /// room not settled yet) and should be retried.
    ///
    /// In SFU mode a stream in the room is subscribed now (subscribe on
    /// watch: nothing is received before); a stream that is not in the room
    /// (its owner uses P2P only, e.g. declined or has not pinned the bridge)
    /// is watched directly instead.
    fn watch(&mut self, session: u32, kind: StreamKind) -> bool {
        if !self
            .users
            .iter()
            .any(|u| u.session == session && !u.is_local)
        {
            self.message("That user is not in your channel");
            return true;
        }
        if matches!(self.bridge.mode(), Mode::Sfu { .. }) {
            if self.vm.sfu_streams.contains(&(session, kind))
                || self.sfu_wanted.contains(&(session, kind))
            {
                return true; // already shown (or coming) from the room
            }
            if self.vm.sfu_available.contains(&(session, kind)) && self.sfu.is_some() {
                self.sfu_subscribe(session, kind);
                return true;
            }
            if !self.sfu_settled(Instant::now()) {
                return false;
            }
            tracing::info!(
                session,
                kind = kind.as_str(),
                "stream not in the SFU room; watching directly"
            );
        }
        // Direct connections expose IP addresses, in SFU mode too: nothing
        // is requested before the user agreed. (The Watch itself carries no
        // address, but the sharer answers it with an offer at once.)
        if !self.p2p_allowed() {
            let who = self.vm.user_name(session);
            if self.headless {
                tracing::warn!(
                    session,
                    kind = kind.as_str(),
                    "direct (P2P) watch refused: direct connections reveal this computer's \
                     IP address and were not allowed (set p2p_consent = true in the config)"
                );
                self.message(format!(
                    "Not watching {who}: direct connections are not allowed (p2p_consent)"
                ));
                return true;
            }
            if !self.consent_watches.contains(&(session, kind)) {
                tracing::info!(
                    session,
                    kind = kind.as_str(),
                    "watch waits for consent to connect directly"
                );
                self.consent_watches.push((session, kind));
            }
            self.refresh_p2p_prompt();
            return true;
        }
        self.p2p.watch(session, kind, Instant::now());
        true
    }

    /// Stop watching (through the bridge) streams that are gone: neither
    /// shared per Mumble nor published in the room. A republish (new
    /// settings) keeps the share flag, so such a stream stays watched and is
    /// re-subscribed when it is back in the room.
    fn prune_sfu_wanted(&mut self) {
        let sharing = |(s, k): &StreamKey| {
            self.users.iter().any(|u| {
                u.session == *s
                    && match k {
                        StreamKind::Screen => u.screen,
                        StreamKind::Camera => u.camera,
                    }
            })
        };
        let gone: Vec<StreamKey> = self
            .sfu_wanted
            .iter()
            .filter(|w| !sharing(w) && !self.vm.sfu_available.contains(w))
            .copied()
            .collect();
        for (session, kind) in gone {
            tracing::info!(session, kind = kind.as_str(), "watched stream ended");
            self.sfu_wanted.remove(&(session, kind));
            if let Some(s) = &self.sfu {
                s.send(SfuCommand::Unsubscribe { session, kind });
            }
        }
    }

    /// Receive `session`'s `kind` from the SFU room.
    fn sfu_subscribe(&mut self, session: u32, kind: StreamKind) {
        tracing::info!(session, kind = kind.as_str(), "watching through the bridge");
        self.sfu_wanted.insert((session, kind));
        if let Some(s) = &self.sfu {
            s.send(SfuCommand::Subscribe { session, kind });
        }
    }

    /// Whether the SFU room had time to deliver its tracks (or failed), so a
    /// stream missing from it is really not published there.
    fn sfu_settled(&self, now: Instant) -> bool {
        match &self.vm.sfu {
            SfuStatus::Connected { .. } => self.sfu_settle_at.is_none_or(|t| now >= t),
            SfuStatus::Failed(_) | SfuStatus::Idle => true,
            SfuStatus::RequestingToken | SfuStatus::Connecting => false,
        }
    }

    fn try_pending_watch(&mut self) {
        if !self.ipc_up || self.pending_watches.is_empty() {
            return;
        }
        // Wait until the plugin's roster shows the stream as published: a
        // `--watch` launch can race the sharer's first frame (its app only
        // announces sharing once the source is live), and a Watch sent
        // before that is answered with NotSharing and not retried.
        let published = |users: &[PeerInfo], (session, kind): (u32, StreamKind)| {
            users.iter().any(|u| {
                u.session == session
                    && match kind {
                        StreamKind::Screen => u.screen,
                        StreamKind::Camera => u.camera,
                    }
            })
        };
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_watches)
            .into_iter()
            .partition(|w| published(&self.users, *w));
        self.pending_watches = waiting;
        for (session, kind) in ready {
            if !self.watch(session, kind) {
                self.queue_watch(session, kind);
            }
        }
    }

    /// Show the next queued trust prompt that still matters.
    fn next_tofu(&mut self) {
        if self.vm.tofu.is_some() {
            return;
        }
        let trusted = self.bridge.bridge().is_some_and(|b| b.trusted.is_some());
        let server = self.bridge.server_hash().map(str::to_string);
        while let Some(p) = self.tofu_queue.pop_front() {
            if !trusted && server.as_deref() == Some(p.server_hash.as_str()) {
                self.vm.tofu = Some(p);
                return;
            }
        }
    }

    fn drain_p2p(&mut self) {
        while let Some(o) = self.p2p.poll_output() {
            match o {
                P2pOutput::Send { to, signal } => self.send_signal(to, signal),
                P2pOutput::Reply { to, signal } => self.send_reply(to, signal),
                P2pOutput::Unreliable { to, signal } => self.send_signal_with(to, signal, false),
                P2pOutput::RelayReply { to, signal } => {
                    if self.relay_replies.allow(to, Instant::now()) {
                        self.send_signal_with(to, signal, false);
                    } else {
                        tracing::debug!(to, "relay reply rate-limited; dropped");
                    }
                }
                // Bounded by the manager; must not be dropped by the limiter.
                P2pOutput::HeldReply { to, signal } => self.send_signal_with(to, signal, false),
                P2pOutput::Event(P2pEvent::Relaying { origin, kind, to }) => {
                    if to.is_empty() {
                        self.vm.relaying.remove(&(origin, kind));
                    } else {
                        self.vm.relaying.insert((origin, kind), to);
                    }
                }
                P2pOutput::Event(P2pEvent::RelayedViewers { count }) => {
                    self.vm.relayed_viewers = count;
                }
                P2pOutput::Event(P2pEvent::Watch {
                    peer,
                    kind,
                    state,
                    via,
                }) => {
                    match via {
                        Some(v) if !state.is_terminal() => {
                            self.vm.watch_via.insert((peer, kind), v);
                        }
                        // Connected directly, re-routing (the old relay is
                        // gone) or over.
                        _ if matches!(state, WatchState::Connected | WatchState::Rerouting)
                            || state.is_terminal() =>
                        {
                            self.vm.watch_via.remove(&(peer, kind));
                        }
                        _ => {}
                    }
                    match &state {
                        WatchState::Rejected(r) => {
                            let who = self.vm.user_name(peer);
                            self.message(format!("{who}: {}", reject_text(*r)));
                        }
                        WatchState::Failed(e) => {
                            let who = self.vm.user_name(peer);
                            self.message(format!("Watching {who} failed: {e}"));
                        }
                        _ => {}
                    }
                    if state.is_terminal() {
                        self.vm.watches.remove(&(peer, kind));
                    } else {
                        self.vm.watches.insert((peer, kind), state);
                    }
                }
                P2pOutput::Event(P2pEvent::Viewers { count }) => self.vm.viewers = count,
                P2pOutput::Event(P2pEvent::ConsentRequests { requests }) => {
                    self.held_viewers = requests;
                    self.refresh_p2p_prompt();
                }
            }
        }
    }

    fn send_signal(&mut self, to: u32, signal: Signal) {
        let reliable = signal.default_reliable();
        self.send_signal_with(to, signal, reliable);
    }

    /// Send an unsolicited reply: unreliably (a sender that never ACKs must
    /// not cost us retransmissions) and rate-limited per sender and overall.
    fn send_reply(&mut self, to: u32, signal: Signal) {
        if !self.replies.allow(to, Instant::now()) {
            tracing::debug!(to, ?signal, "reply rate-limited; dropped");
            return;
        }
        self.send_signal_with(to, signal, false);
    }

    fn send_signal_with(&mut self, to: u32, signal: Signal, reliable: bool) {
        let Some(ipc) = &self.ipc else {
            tracing::debug!(to, "no plugin connection; signal dropped");
            return;
        };
        if !self.ipc_up {
            tracing::debug!(to, "plugin not connected; signal dropped");
            return;
        }
        self.req += 1;
        let what = SentWhat::of(&signal);
        ipc.send(AppToPlugin::Send {
            req: self.req,
            to: vec![to],
            signal,
            reliable,
        });
        self.pending_sends
            .insert(self.req, PendingSend { to: vec![to], what });
        while self.pending_sends.len() > MAX_PENDING_SENDS {
            self.pending_sends.pop_first();
        }
    }

    // ----------------------------------------------------------------- IPC

    fn on_ipc(&mut self, ev: IpcEvent) {
        match ev {
            IpcEvent::Connected => {
                self.vm.plugin = PluginStatus::Connecting;
            }
            IpcEvent::Disconnected { reason } => {
                let was_up = self.ipc_up;
                self.ipc_up = false;
                self.pending_sends.clear();
                // Mumble may be restarting under a new PID: pause whole-screen
                // audio until its Welcome says which process to exclude.
                self.set_mumble_pid(None);
                if was_up {
                    self.reset_server();
                }
                if self.ipc_from_discovery && self.discovery.is_some() {
                    self.discovered_endpoint_lost(was_up, &reason);
                    return;
                }
                if was_up || !matches!(self.vm.plugin, PluginStatus::Shutdown) {
                    self.vm.plugin = PluginStatus::Disconnected { reason };
                }
            }
            IpcEvent::Message(m) => self.on_plugin(m),
        }
    }

    /// Start an IPC client for `t` (replacing any previous one).
    fn start_ipc(&mut self, t: LaunchTarget, from_discovery: bool) {
        self.stop_ipc();
        self.vm.plugin = PluginStatus::Connecting;
        self.launch = Some(t.clone());
        self.ipc_from_discovery = from_discovery;
        if let Some(d) = &mut self.discovery {
            d.next_scan = None;
        }
        self.ipc = Some(IpcClient::spawn(
            t,
            local_caps(),
            Backoff::default(),
            self.ipc_tx.clone(),
        ));
    }

    /// Stop the IPC client (no more reconnects) and drop whatever it still
    /// had queued for us.
    fn stop_ipc(&mut self) {
        self.ipc = None;
        let (tx, rx) = mpsc::unbounded_channel();
        self.ipc_tx = tx;
        self.ipc_rx = rx;
        if self.ipc_up {
            self.ipc_up = false;
            self.reset_server();
        }
        self.pending_sends.clear();
    }

    /// The connection to an endpoint found by discovery ended (or never got
    /// a `Welcome`): forget it and look at the directory again. One that
    /// never answered is skipped for a while, so a stale file does not
    /// block the others.
    fn discovered_endpoint_lost(&mut self, was_up: bool, reason: &str) {
        let now = Instant::now();
        let target = self.launch.take();
        self.stop_ipc();
        self.ipc_from_discovery = false;
        if let (false, Some(t), Some(d)) = (was_up, target, self.discovery.as_mut()) {
            tracing::info!(ipc = %t.ipc, %reason, "discovered plugin endpoint did not answer");
            d.failed.insert(target_key(&t), now + DISCOVERY_SKIP);
        } else {
            tracing::info!(%reason, "connection to the discovered plugin ended");
        }
        self.vm.plugin = PluginStatus::Waiting;
        self.discovery_scan(now);
    }

    /// Look for discovery files; connect to the newest usable one, or keep
    /// polling.
    fn discovery_scan(&mut self, now: Instant) {
        let Some(d) = self.discovery.as_mut() else {
            return;
        };
        if self.ipc.is_some() {
            d.next_scan = None;
            return;
        }
        d.next_scan = Some(now + DISCOVERY_POLL);
        let (scan, note) = match discovery::scan(&d.dir) {
            Ok(s) => {
                let note = s
                    .rejected
                    .iter()
                    .map(|(p, e)| format!("{}: {e}", p.display()))
                    .collect::<Vec<_>>()
                    .join("; ");
                (s, note)
            }
            Err(e) => (discovery::Scan::default(), e),
        };
        if note != d.last_note {
            if !note.is_empty() {
                tracing::warn!(problem = %note, "discovery files refused");
            }
            d.last_note = note;
        }
        let present: HashSet<(String, String)> = scan
            .candidates
            .iter()
            .map(|c| target_key(&c.target))
            .collect();
        d.failed
            .retain(|k, until| present.contains(k) && *until > now);
        let failed = &d.failed;
        let pick = scan.candidates.iter().find(|c| {
            let k = target_key(&c.target);
            !failed.contains_key(&k) && !self.ipc_mismatch.contains_key(&k)
        });
        if let Some(c) = pick {
            tracing::info!(path = %c.path.display(), ipc = %c.target.ipc, "found plugin discovery file; connecting");
            let t = c.target.clone();
            self.start_ipc(t, true);
            return;
        }
        // Nothing to try: keep showing a version mismatch while that
        // plugin is still running, else wait.
        self.vm.plugin = scan
            .candidates
            .iter()
            .find_map(|c| self.ipc_mismatch.get(&target_key(&c.target)))
            .map(|v| PluginStatus::VersionMismatch {
                plugin: *v,
                app: IPC_VERSION,
            })
            .unwrap_or(PluginStatus::Waiting);
    }

    fn reset_server(&mut self) {
        self.cert_required = None;
        self.p2p.reset();
        self.leave_sfu();
        self.sfu_key = None;
        self.sfu_failures = 0;
        self.sfu_retry_at = None;
        self.bridge.set_server(None);
        self.server_hash = None;
        self.channel = None;
        self.users.clear();
        self.vm.server_connected = false;
        self.vm.local_session = None;
        self.vm.watches.clear();
        self.vm.watch_via.clear();
        self.vm.relaying.clear();
        self.vm.relayed_viewers = 0;
        self.vm.sfu_streams.clear();
        self.vm.sfu_available.clear();
        self.sfu_wanted.clear();
        self.vm.tag_status = None;
        self.vm.tofu = None;
        self.tofu_queue.clear();
        self.vm.sfu = SfuStatus::Idle;
        self.server_since = None;
        self.consent_watches.clear();
        self.prompt_sharing = false;
        self.share_prompt_at = None;
        self.sharing_declined = false;
        self.mode_was_sfu = false;
        // "Connect this time" was for that server: back to asking (all
        // sessions are gone after p2p.reset above).
        self.sync_policy();
        self.refresh_p2p_prompt();
    }

    fn on_plugin(&mut self, m: PluginToApp) {
        match m {
            PluginToApp::Welcome {
                ipc_version,
                plugin_version,
                mumble_pid,
            } => {
                if ipc_version != IPC_VERSION {
                    self.ipc_version_mismatch(ipc_version);
                    return;
                }
                if mumble_pid.is_none() {
                    tracing::info!(
                        "the plugin does not report Mumble's process; whole-screen shares \
                         get no computer audio until it is updated"
                    );
                }
                self.set_mumble_pid(mumble_pid);
                self.ipc_up = true;
                self.vm.plugin = PluginStatus::Connected {
                    version: plugin_version,
                };
                self.send_state();
                self.try_pending_watch();
            }
            PluginToApp::Server {
                connected,
                server_hash,
                local_session,
                ..
            } => {
                if !connected {
                    self.reset_server();
                    return;
                }
                if self.server_hash != server_hash {
                    self.reset_server();
                    self.server_hash = server_hash.clone();
                }
                self.bridge.set_server(server_hash);
                if !self.vm.server_connected {
                    self.server_since = Some(Instant::now());
                }
                self.vm.server_connected = true;
                self.vm.local_session = local_session;
                self.p2p.set_local_session(local_session);
                // Consent given earlier on this server applies again.
                self.sync_policy();
                self.ensure_mode();
            }
            PluginToApp::Channel {
                channel_id,
                channel_name,
                users,
            } => {
                let changed = self.channel.as_ref().map(|c| c.0) != Some(channel_id);
                self.channel = Some((channel_id, channel_name));
                let present: HashSet<u32> = users
                    .iter()
                    .filter(|u| !u.is_local)
                    .map(|u| u.session)
                    .collect();
                if let Some(me) = users.iter().find(|u| u.is_local) {
                    self.vm.local_session = Some(me.session);
                }
                self.users = users;
                self.p2p.set_local_session(self.vm.local_session);
                self.p2p.set_roster(
                    self.users
                        .iter()
                        .filter(|u| !u.is_local)
                        .map(|u| RosterPeer {
                            session: u.session,
                            hash: u.hash.clone(),
                            app: u.app,
                            screen: u.screen,
                            camera: u.camera,
                        })
                        .collect(),
                );
                self.vm.sfu_streams.retain(|(s, _)| present.contains(s));
                self.vm.sfu_available.retain(|(s, _)| present.contains(s));
                self.prune_sfu_wanted();
                self.consent_watches.retain(|(s, _)| present.contains(s));
                self.refresh_p2p_prompt();
                if changed {
                    tracing::info!(channel_id, "channel changed");
                    self.ensure_mode();
                }
                self.try_pending_watch();
            }
            PluginToApp::RootTag {
                bridge_hash,
                status,
            } => {
                self.vm.tag_status = Some(status);
                if self.bridge.set_root_tag(bridge_hash, &self.cfg) {
                    self.ensure_mode();
                }
            }
            PluginToApp::Signal {
                from,
                from_hash,
                from_name,
                signal,
            } => self.on_signal(from, from_hash, from_name, signal),
            PluginToApp::SendFailed { msg_id, to } => {
                tracing::warn!(msg_id, ?to, "plugin gave up sending");
                self.p2p.on_send_failed(&to);
                let names: Vec<String> = to.iter().map(|s| self.vm.user_name(*s)).collect();
                self.message(format!("Could not reach {}", names.join(", ")));
            }
            PluginToApp::Queued { req, msg_id } => {
                tracing::trace!(req, msg_id, "queued");
                self.pending_sends.remove(&req);
            }
            PluginToApp::SendRejected { req, reason } => self.on_send_rejected(req, reason),
            PluginToApp::Shutdown => {
                // Mumble is exiting (or the plugin was disabled): stop
                // capturing and quit; the next Mumble start launches us
                // again with a new token.
                tracing::info!("plugin shutting down; quitting");
                self.ipc_up = false;
                self.vm.plugin = PluginStatus::Shutdown;
                self.reset_server();
                let kinds: Vec<StreamKind> = self.local.keys().copied().collect();
                for k in kinds {
                    self.stop_local(k);
                }
                self.quit_requested = true;
            }
        }
    }

    /// The plugin speaks another IPC version: stop talking to (and
    /// reconnecting to) this endpoint until a different target arrives.
    fn ipc_version_mismatch(&mut self, ipc_version: u16) {
        tracing::warn!(
            ipc_version,
            ours = IPC_VERSION,
            "IPC version mismatch; disconnecting"
        );
        if let Some(t) = &self.launch {
            self.ipc_mismatch.insert(target_key(t), ipc_version);
        }
        self.message(format!(
            "The mvid plugin speaks IPC v{ipc_version}, this app v{IPC_VERSION}: \
             update both to the same release"
        ));
        self.stop_ipc();
        self.vm.plugin = PluginStatus::VersionMismatch {
            plugin: ipc_version,
            app: IPC_VERSION,
        };
        if self.ipc_from_discovery {
            self.ipc_from_discovery = false;
            self.launch = None;
            // Other discovery files (another Mumble instance) may still work.
            if let Some(d) = &mut self.discovery {
                d.next_scan = Some(Instant::now() + DISCOVERY_POLL);
            }
        }
    }

    /// The plugin refused an `AppToPlugin::Send` (not connected yet, no valid
    /// receiver, ...): fail the session or token request it belonged to now
    /// instead of letting it run into its timeout.
    fn on_send_rejected(&mut self, req: u64, reason: String) {
        let Some(p) = self.pending_sends.remove(&req) else {
            tracing::warn!(req, %reason, "plugin refused an unknown send");
            return;
        };
        tracing::warn!(req, %reason, to = ?p.to, what = ?p.what, "plugin refused to send");
        match p.what {
            SentWhat::P2p { sid } => {
                // Ends the session; drain_p2p shows "Watching X failed: ...".
                for to in &p.to {
                    self.p2p.on_send_rejected(*to, sid, &reason);
                }
            }
            SentWhat::TokenRequest { req: treq } => {
                if self.token.as_ref().is_some_and(|t| t.req == treq) {
                    self.token = None;
                    self.message(format!(
                        "Could not ask the video bridge for access: {reason}"
                    ));
                    self.vm.sfu = SfuStatus::Failed(reason);
                    self.sfu_failed_attempt();
                }
            }
            SentWhat::Other => {}
        }
    }

    fn is_member(&self, session: u32) -> bool {
        self.users
            .iter()
            .any(|u| u.session == session && !u.is_local)
    }

    fn on_signal(&mut self, from: u32, from_hash: String, from_name: String, signal: Signal) {
        let now = Instant::now();
        match signal {
            Signal::Watch { sid, .. } if !self.is_member(from) => {
                tracing::info!(from, %from_name, "watch from outside our channel rejected");
                self.send_reply(
                    from,
                    Signal::Reject {
                        sid,
                        reason: RejectReason::WrongChannel,
                    },
                );
            }
            Signal::Unwatch { .. }
            | Signal::Offer { .. }
            | Signal::Answer { .. }
            | Signal::Reject { .. }
            | Signal::Bye { .. }
                if !self.is_member(from) =>
            {
                // No session with non-members can exist (they are dropped
                // when they leave), and answering would let anyone make us
                // send replies.
                tracing::debug!(from, %from_name, "p2p signal from outside our channel ignored");
            }
            s @ (Signal::Watch { .. }
            | Signal::Unwatch { .. }
            | Signal::Offer { .. }
            | Signal::Answer { .. }
            | Signal::Reject { .. }
            | Signal::Bye { .. }) => self.p2p.on_signal(from, &s, now),
            Signal::BridgeHello { v, url } => {
                if v != mvid_proto::PROTOCOL_VERSION {
                    tracing::debug!(v, "bridge protocol version differs");
                }
                let update = self
                    .bridge
                    .on_bridge_hello(from, &from_hash, &from_name, &url, &self.cfg, now);
                // A hello makes the bridge reachable again; one that wants a
                // certificate we do not have stays off until we reconnect.
                let cert_blocked = self.cert_required.as_ref().is_some_and(|h| {
                    self.bridge
                        .bridge()
                        .is_some_and(|b| b.trusted.is_some() && hash_eq(&b.hash, h))
                });
                if cert_blocked {
                    self.bridge.mark_unreachable();
                }
                match update {
                    BridgeUpdate::Unchanged => {}
                    BridgeUpdate::ModeChanged if cert_blocked => {}
                    BridgeUpdate::ModeChanged => self.ensure_mode(),
                    BridgeUpdate::AskUser(p) => {
                        // Queue, never drop: anyone can announce a bridge, so
                        // an impostor must not be able to hide the real one.
                        if self.vm.tofu.is_none() {
                            self.vm.tofu = Some(p);
                        } else if !self
                            .tofu_queue
                            .iter()
                            .any(|q| q.bridge_hash == p.bridge_hash)
                        {
                            self.tofu_queue.push_back(p);
                        }
                    }
                }
            }
            Signal::Token {
                req,
                url,
                room,
                identity,
                sealed,
                exp,
            } => self.on_token(from, &from_hash, req, url, room, identity, sealed, exp),
            Signal::TokenError { req, reason } => {
                if !self.bridge.is_trusted_sender(from, &from_hash) {
                    return;
                }
                if let Some(flow) = self.token.take_if(|t| t.req == req) {
                    self.on_token_error(flow.bridge_session, &from_hash, reason);
                }
            }
            Signal::Hello { .. }
            | Signal::State { .. }
            | Signal::Ack { .. }
            | Signal::TokenRequest { .. } => {}
        }
    }

    /// The bridge refused our token request (`reason` from
    /// `mvid_bridge::request::Denial::reason`).
    fn on_token_error(&mut self, bridge_session: u32, bridge_hash: &str, reason: String) {
        match reason.as_str() {
            // Temporary: ask again later, staying in SFU mode.
            "rate_limited" | "busy" => self.token_busy_retry(bridge_session, &reason),
            "cert_required" => {
                self.message(
                    "The video bridge requires a Mumble certificate. Create one in Mumble \
                     (Configure > Certificate Wizard) and reconnect to the server; using \
                     direct (P2P) connections until then",
                );
                self.vm.sfu = SfuStatus::Failed("Mumble certificate required".into());
                // Asking again cannot help before we reconnect with a
                // certificate (reset_server clears this).
                self.cert_required = Some(bridge_hash.to_ascii_lowercase());
                self.bridge.mark_unreachable();
                self.ensure_mode();
            }
            _ => {
                self.message(format!("Video bridge refused: {reason}"));
                self.vm.sfu = SfuStatus::Failed(reason);
                self.bridge.mark_unreachable();
                self.ensure_mode();
            }
        }
    }

    /// `rate_limited` / `busy`: retry after the next [`TOKEN_BUSY_BACKOFF`]
    /// delay; when they are used up, fall back to P2P.
    fn token_busy_retry(&mut self, bridge_session: u32, reason: &str) {
        let Some(delay) = TOKEN_BUSY_BACKOFF.get(self.token_busy as usize).copied() else {
            self.token_busy = 0;
            self.message(format!(
                "Video bridge still refuses ({reason}); using direct (P2P) connections"
            ));
            self.vm.sfu = SfuStatus::Failed(reason.to_string());
            self.bridge.mark_unreachable();
            self.ensure_mode();
            return;
        };
        if self.token_busy == 0 {
            self.message(format!(
                "Video bridge is busy ({reason}); asking again in {} s",
                delay.as_secs()
            ));
        }
        tracing::info!(%reason, delay_s = delay.as_secs(), "token request deferred");
        self.token_busy += 1;
        self.token_wait = Some((Instant::now() + delay, bridge_session));
        self.vm.sfu = SfuStatus::Connecting;
    }

    // ----------------------------------------------------------------- SFU

    /// Start or stop the SFU session to match the current mode/channel.
    fn ensure_mode(&mut self) {
        let sfu_mode = matches!(self.bridge.mode(), Mode::Sfu { .. });
        if self.mode_was_sfu && !sfu_mode {
            self.fell_back_to_p2p();
        }
        self.mode_was_sfu = sfu_mode;
        // Back on the bridge: update_sharing_prompt closes a sharing prompt.
        let desired = match (self.bridge.mode(), &self.channel) {
            (
                Mode::Sfu {
                    bridge_session,
                    url,
                },
                Some((channel_id, _)),
            ) if self.vm.server_connected && self.ipc_up => Some(SfuKey {
                bridge_session,
                url,
                channel_id: *channel_id,
            }),
            _ => None,
        };
        if desired == self.sfu_key {
            return;
        }
        if let Some(t) = self.sfu_retry_at
            && Instant::now() < t
            && desired.is_some()
        {
            return; // backing off; on_timeout retries
        }
        self.leave_sfu();
        self.sfu_key = desired.clone();
        match desired {
            Some(k) => {
                tracing::info!(
                    bridge = k.bridge_session,
                    channel = k.channel_id,
                    "entering SFU mode"
                );
                // P2P watches are kept until the same stream shows up in the
                // room (see on_sfu): peers that use P2P only stay watchable.
                self.start_token(k.bridge_session);
            }
            None => {
                self.vm.sfu = SfuStatus::Idle;
                self.sfu_failures = 0;
                // No bridge any more: what was watched through it is
                // watched directly instead (asking first, see watch()).
                let wanted: Vec<StreamKey> = self.sfu_wanted.drain().collect();
                for (session, kind) in wanted {
                    self.queue_watch(session, kind);
                }
            }
        }
    }

    /// The bridge became unusable (lost, refused, certificate required,
    /// busy): P2P is never started silently; if we share, ask right away
    /// (update_sharing_prompt shows the prompt).
    fn fell_back_to_p2p(&mut self) {
        if !self.sharing_needs_consent() {
            return;
        }
        tracing::info!(
            "fell back to P2P mode while sharing, without consent for direct connections"
        );
        if !self.headless {
            self.message(
                "Without the video bridge viewers would connect directly to you; nothing \
                 is sent directly until you allow it",
            );
        }
        if !self.prompt_sharing {
            self.sharing_declined = false;
            self.share_prompt_at = Some(Instant::now());
        }
    }

    fn leave_sfu(&mut self) {
        self.token = None;
        self.token_wait = None;
        self.token_busy = 0;
        self.sfu_settle_at = None;
        if let Some(s) = self.sfu.take() {
            tracing::info!("leaving SFU room");
            s.leave();
        }
        self.vm.sfu_streams.clear();
        self.vm.sfu_available.clear();
    }

    fn start_token(&mut self, bridge_session: u32) {
        let req = (self.next_rand() & 0xFFFF_FFFF) as u32;
        let key = EphemeralKey::generate();
        let pk = key.public_bytes();
        self.token = Some(TokenFlow {
            req,
            key,
            bridge_session,
            attempts: 1,
            next_retry: Instant::now() + TOKEN_RETRY,
        });
        self.vm.sfu = SfuStatus::RequestingToken;
        self.send_signal_with(bridge_session, Signal::TokenRequest { req, pk }, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn on_token(
        &mut self,
        from: u32,
        from_hash: &str,
        req: u32,
        url: String,
        room: String,
        identity: String,
        sealed: Vec<u8>,
        exp: u64,
    ) {
        if !self.bridge.is_trusted_sender(from, from_hash) {
            tracing::warn!(from, "token from untrusted sender ignored");
            return;
        }
        let Some(flow) = self
            .token
            .take_if(|t| t.req == req && t.bridge_session == from)
        else {
            tracing::debug!(req, "unexpected token ignored");
            return;
        };
        let jwt = match flow.key.open(&sealed).map(String::from_utf8) {
            Ok(Ok(j)) => j,
            Ok(Err(_)) | Err(_) => {
                self.message("Video bridge sent an unreadable token");
                self.vm.sfu = SfuStatus::Failed("bad token".into());
                self.sfu_failed_attempt();
                return;
            }
        };
        let url = if url.starts_with("wss://") || url.starts_with("ws://") {
            url
        } else {
            self.sfu_key
                .as_ref()
                .map(|k| k.url.clone())
                .unwrap_or_default()
        };
        tracing::info!(%room, %identity, exp, "got LiveKit token");
        self.token_busy = 0;
        self.sfu_id += 1;
        let session = SfuSession::spawn(
            SfuParams {
                url,
                token: jwt,
                local_session: self.vm.local_session,
            },
            self.shared.frames.clone(),
            Some(self.shared.audio.clone()),
            self.sfu_tx.clone(),
            self.sfu_id,
        );
        for l in self.local.values().filter(|l| l.live) {
            let kind = l.video.kind();
            session.send(SfuCommand::Publish {
                kind,
                source: l.video.source(),
                params: self.publish_params(kind),
                audio: self.audio_source(kind),
            });
        }
        // Still watched from the last session (reconnect).
        for &(session_id, kind) in &self.sfu_wanted {
            session.send(SfuCommand::Subscribe {
                session: session_id,
                kind,
            });
        }
        session.send(SfuCommand::SetReceiveBuffer {
            seconds: crate::settings::watch_buffer_seconds(self.cfg.video.watch_buffer_ms),
        });
        self.republish.clear();
        self.republish_at = None;
        self.sfu = Some(session);
        self.vm.sfu = SfuStatus::Connecting;
    }

    fn on_sfu(&mut self, id: u64, ev: SfuEvent) {
        if id != self.sfu_id {
            return; // from a session we already replaced
        }
        match ev {
            SfuEvent::Connected { room } => {
                self.sfu_failures = 0;
                self.vm.sfu = SfuStatus::Connected { room };
                self.sfu_settle_at = Some(Instant::now() + SFU_SETTLE);
            }
            SfuEvent::Ended { error } => {
                let was_active = self.sfu.take().is_some();
                self.vm.sfu_streams.clear();
                self.vm.sfu_available.clear();
                if was_active && self.sfu_key.is_some() {
                    let e = error.unwrap_or_else(|| "room closed".into());
                    self.message(format!("Video bridge connection lost: {e}"));
                    self.vm.sfu = SfuStatus::Failed(e);
                    self.sfu_failed_attempt();
                }
            }
            SfuEvent::Available { session, kind, on } => {
                if !on {
                    self.vm.sfu_available.remove(&(session, kind));
                    self.prune_sfu_wanted();
                    return;
                }
                self.vm.sfu_available.insert((session, kind));
                // Watched directly (or about to be) because it was not in
                // the room yet: take it from the room instead; the direct
                // copy ends once the room's picture arrives (RemoteStream).
                let direct = self.p2p.is_watching(session, kind)
                    || self.consent_watches.contains(&(session, kind))
                    || self.pending_watches.contains(&(session, kind));
                if direct && !self.sfu_wanted.contains(&(session, kind)) {
                    self.sfu_subscribe(session, kind);
                }
                self.pending_watches.retain(|w| *w != (session, kind));
                if self.consent_watches.contains(&(session, kind)) {
                    self.consent_watches.retain(|w| *w != (session, kind));
                    self.refresh_p2p_prompt();
                }
            }
            SfuEvent::RemoteStream {
                session,
                kind,
                active,
            } => {
                if active {
                    self.vm.sfu_streams.insert((session, kind));
                    // The room now carries it: drop a direct copy.
                    if self.p2p.is_watching(session, kind) {
                        self.p2p.unwatch(session, kind);
                    }
                    self.pending_watches.retain(|w| *w != (session, kind));
                    if self.consent_watches.contains(&(session, kind)) {
                        self.consent_watches.retain(|w| *w != (session, kind));
                        self.refresh_p2p_prompt();
                    }
                } else {
                    self.vm.sfu_streams.remove(&(session, kind));
                }
            }
            SfuEvent::PublishFailed { kind, error } => {
                self.message(format!("Publishing {} failed: {error}", kind.as_str()));
            }
            SfuEvent::AudioPublishFailed { error } => {
                tracing::warn!(%error, "screen audio rejected by the video bridge");
                if !self.audio_notified {
                    self.audio_notified = true;
                    self.message(
                        "Your screen is shared without computer audio: the video bridge does \
                         not allow it (the server's mvid-bridge needs an update).",
                    );
                }
            }
        }
    }

    /// Count a failed SFU attempt; back off, or fall back to P2P.
    fn sfu_failed_attempt(&mut self) {
        self.sfu_failures += 1;
        self.sfu_key = None;
        if self.sfu_failures >= SFU_MAX_FAILURES {
            self.message("Video bridge unavailable; using direct (P2P) connections");
            self.bridge.mark_unreachable();
            self.sfu_failures = 0;
            self.sfu_retry_at = None;
        } else {
            self.sfu_retry_at =
                Some(Instant::now() + Duration::from_secs(5 * u64::from(self.sfu_failures)));
        }
        self.ensure_mode();
    }

    fn on_timeout(&mut self, now: Instant) {
        self.updater.poll(self.cfg.auto_update);
        self.p2p.handle_timeout(now);
        if self.republish_at.is_some_and(|t| t <= now) {
            self.republish_now();
        }
        if self.sfu_settle_at.is_some_and(|t| t <= now) {
            // Settled; try_pending_watch runs after this.
            self.sfu_settle_at = None;
        }
        if let Some(t) = self.sfu_retry_at
            && t <= now
        {
            self.sfu_retry_at = None;
            self.ensure_mode();
        }
        if self
            .discovery
            .as_ref()
            .and_then(|d| d.next_scan)
            .is_some_and(|t| t <= now)
        {
            self.discovery_scan(now);
        }
        if let Some((t, bridge_session)) = self.token_wait
            && t <= now
        {
            self.token_wait = None;
            if self
                .sfu_key
                .as_ref()
                .is_some_and(|k| k.bridge_session == bridge_session)
            {
                tracing::debug!("asking the bridge for a token again");
                self.start_token(bridge_session);
            }
        }
        let resend = match &mut self.token {
            Some(t) if t.next_retry <= now => {
                if t.attempts > TOKEN_RETRIES {
                    None
                } else {
                    t.attempts += 1;
                    t.next_retry = now + TOKEN_RETRY;
                    Some((t.bridge_session, t.req, t.key.public_bytes()))
                }
            }
            _ => return,
        };
        match resend {
            Some((to, req, pk)) => {
                tracing::debug!(req, "retrying token request");
                self.send_signal_with(to, Signal::TokenRequest { req, pk }, false);
            }
            None => {
                self.token = None;
                self.vm.sfu = SfuStatus::Failed("bridge did not answer".into());
                self.message("Video bridge did not answer; using direct (P2P) connections");
                self.bridge.mark_unreachable();
                self.sfu_key = None;
                self.ensure_mode();
            }
        }
    }
}

/// Start the real screen capture. Frames are scaled to the height cap; the
/// declared size (which LiveKit sizes layers from) is 16:9 at the cap.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn start_screen_capture(
    params: &StreamParams,
    choice: Option<&crate::media::capture_source::ScreenChoice>,
    is_screencast: bool,
    gpu_encode: Option<GpuEncode>,
    limits: Arc<CaptureLimits>,
    preview: Arc<dyn FrameSink>,
    on_live: LiveFn,
    on_error: ErrorFn,
) -> std::io::Result<LocalVideo> {
    use crate::media::screen::ScreenCapture;
    let cap = ScreenCapture {
        fps: params.max_fps,
        include_cursor: true,
        source: choice.map(|c| c.source),
    };
    let (width, height) = declared_size(params.max_height, 1080);
    LocalVideo::start_with(
        SourceOptions {
            kind: StreamKind::Screen,
            label: choice.map_or("Screen", |c| c.title.as_str()),
            resolution: VideoResolution { width, height },
            is_screencast,
            limits: Some(limits),
            gpu_encode,
        },
        Some(preview),
        Some(on_live),
        move |out, stop| cap.run(out, stop, on_error),
    )
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
#[allow(clippy::too_many_arguments)]
fn start_screen_capture(
    _params: &StreamParams,
    _choice: Option<&crate::media::capture_source::ScreenChoice>,
    _is_screencast: bool,
    _gpu_encode: Option<GpuEncode>,
    _limits: Arc<CaptureLimits>,
    _preview: Arc<dyn FrameSink>,
    _on_live: LiveFn,
    _on_error: ErrorFn,
) -> std::io::Result<LocalVideo> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "screen capture is not supported on this platform",
    ))
}

/// Host names of the configured ICE servers (STUN, TURN): they learn our
/// public IP address when a direct connection is set up.
fn ice_hosts(cfg: &Config) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for url in cfg.ice_servers().iter().flat_map(|s| s.urls.iter()) {
        let rest = url.split_once(':').map_or(url.as_str(), |(_, r)| r);
        let rest = rest.trim_start_matches("//");
        let rest = rest.split(['?', '/']).next().unwrap_or(rest);
        let host = match rest.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or(v6),
            None => rest.rsplit_once(':').map_or(rest, |(h, _)| h),
        };
        if !host.is_empty() && !hosts.iter().any(|h| h == host) {
            hosts.push(host.to_string());
        }
    }
    hosts
}

/// The P2P manager's policy for the user's consent state.
fn direct_policy(allowed: bool, headless: bool) -> DirectPolicy {
    match (allowed, headless) {
        (true, _) => DirectPolicy::Allowed,
        (false, false) => DirectPolicy::Ask,
        (false, true) => DirectPolicy::Refuse,
    }
}

/// Stats label of a received P2P stream: "P2P" or "P2P via bob", plus
/// " · relaying to carol, dave" while we pass it on.
fn relayed_label(vm: &ViewModel, origin: u32, kind: StreamKind) -> String {
    let mut s = match vm.watch_via.get(&(origin, kind)) {
        Some(v) => format!("P2P via {}", vm.user_name(*v)),
        None => "P2P".into(),
    };
    if let Some(to) = vm.relaying.get(&(origin, kind))
        && !to.is_empty()
    {
        let names: Vec<String> = to.iter().map(|p| vm.user_name(*p)).collect();
        s.push_str(&format!(" · relaying to {}", names.join(", ")));
    }
    s
}

fn reject_text(r: RejectReason) -> &'static str {
    match r {
        RejectReason::NotSharing => "is not sharing that stream",
        RejectReason::TooManyViewers => "has too many direct viewers (ask for a video bridge)",
        RejectReason::NoApp => "does not have the mvid app running",
        RejectReason::WrongChannel => "is in a different channel",
        RejectReason::Other => "refused the request",
    }
}

/// First 8 hex characters of a hash, for display.
pub fn short_hash(h: &str) -> &str {
    h.get(..8).unwrap_or(h)
}

fn seed() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    t ^ (u64::from(std::process::id()) << 32) ^ 0xA076_1D64_78BD_642F
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_limiter_per_peer_and_global() {
        let t0 = Instant::now();
        let mut l = ReplyLimiter::new(t0);
        assert!(l.allow(1, t0));
        // Same sender again within the interval: dropped.
        assert!(!l.allow(1, t0 + Duration::from_millis(500)));
        // Other senders share the global burst (4 in total).
        assert!(l.allow(2, t0));
        assert!(l.allow(3, t0));
        assert!(l.allow(4, t0));
        assert!(!l.allow(5, t0), "global burst exhausted");
        // Refill: one per second.
        assert!(l.allow(5, t0 + Duration::from_secs(1)));
        assert!(!l.allow(6, t0 + Duration::from_secs(1)));
        // Sender 1 may reply again after the per-peer interval.
        assert!(l.allow(1, t0 + Duration::from_secs(3)));
    }

    #[test]
    fn direct_policy_follows_consent() {
        assert_eq!(direct_policy(true, false), DirectPolicy::Allowed);
        assert_eq!(direct_policy(true, true), DirectPolicy::Allowed);
        assert_eq!(direct_policy(false, false), DirectPolicy::Ask);
        assert_eq!(direct_policy(false, true), DirectPolicy::Refuse);
    }

    #[test]
    fn p2p_prompt_emptiness() {
        assert!(P2pPrompt::default().is_empty());
        assert!(
            !P2pPrompt {
                sharing: true,
                ..Default::default()
            }
            .is_empty()
        );
        assert!(
            !P2pPrompt {
                viewers: vec![(1, StreamKind::Screen)],
                ..Default::default()
            }
            .is_empty()
        );
    }

    // ------------------------------------------- consent, driven directly

    const ME: u32 = 5;
    const PEER: u32 = 6;
    const PEER2: u32 = 7;
    const BRIDGE: u32 = 99;
    const BRIDGE_HASH: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";

    /// A controller without a plugin connection: plugin messages are fed
    /// to it directly, and what it would send is read from the P2P
    /// manager's outputs ([`pump`]).
    fn test_core(trust_bridge: bool, headless: bool) -> Core {
        let store = Arc::new(FrameStore::new(4, 64));
        let shared = Arc::new(Shared {
            vm: Mutex::new(ViewModel {
                mode: "P2P",
                ..Default::default()
            }),
            frames: store.clone(),
            frame_store: Some(store),
            stats: Mutex::new(HashMap::new()),
            stats_idle: Mutex::new(HashMap::new()),
            quit: AtomicBool::new(false),
            keep_awake: tokio::sync::watch::Sender::new(true),
            audio: AudioPlayback::new(),
            screen_audio_meter: Mutex::new(None),
            post_exit: Mutex::new(None),
        });
        let config = Config {
            ice_servers: Vec::new(),
            trusted_bridges: if trust_bridge {
                vec![BRIDGE_HASH.into()]
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        Core::new(
            CoreOptions {
                launch: None,
                forwarded: None,
                config,
                config_path: None,
                discovery_dir: None,
                test_pattern: true,
                test_tone: false,
                share_on_start: false,
                log_stats: false,
                headless,
                updates: None,
            },
            HostOptions::default(),
            shared,
        )
    }

    fn peer(session: u32, name: &str) -> PeerInfo {
        PeerInfo {
            session,
            name: name.into(),
            hash: "a".repeat(40),
            capable: true,
            app: true,
            screen: true,
            ..Default::default()
        }
    }

    /// Welcome, server `hash`, a channel with two other members.
    fn connect(c: &mut Core, hash: &str) {
        c.on_plugin(PluginToApp::Welcome {
            ipc_version: IPC_VERSION,
            plugin_version: "test".into(),
            mumble_pid: Some(4242),
        });
        c.on_plugin(PluginToApp::Server {
            connected: true,
            server_hash: Some(hash.into()),
            local_session: Some(ME),
            local_name: Some("me".into()),
            local_hash: None,
        });
        c.on_plugin(PluginToApp::Channel {
            channel_id: 1,
            channel_name: "Lobby".into(),
            users: vec![
                PeerInfo {
                    session: ME,
                    name: "me".into(),
                    is_local: true,
                    ..Default::default()
                },
                peer(PEER, "alice"),
                peer(PEER2, "bob"),
            ],
        });
    }

    /// The trusted bridge announces itself: SFU mode (the token request
    /// goes nowhere without a plugin connection).
    fn bridge_hello(c: &mut Core) {
        c.on_plugin(PluginToApp::RootTag {
            bridge_hash: Some(BRIDGE_HASH.into()),
            status: TagStatus::Read,
        });
        c.on_plugin(PluginToApp::Signal {
            from: BRIDGE,
            from_hash: BRIDGE_HASH.into(),
            from_name: "bridge".into(),
            signal: Signal::BridgeHello {
                v: 1,
                url: "ws://127.0.0.1:9".into(),
            },
        });
        assert!(matches!(c.bridge.mode(), Mode::Sfu { .. }));
    }

    /// Start the test pattern and treat it as live.
    fn share(c: &mut Core) {
        c.start_screen();
        let id = c.local_id;
        c.local_live(StreamKind::Screen, id);
        assert!(c.is_live(StreamKind::Screen));
    }

    fn watch_from(c: &mut Core, from: u32, sid: u64) {
        c.on_plugin(PluginToApp::Signal {
            from,
            from_hash: "a".repeat(40),
            from_name: "x".into(),
            signal: Signal::Watch {
                sid,
                kind: StreamKind::Screen,
            },
        });
    }

    /// Take the P2P manager's outputs (what would be sent), applying the
    /// consent-request events like `drain_p2p` does.
    fn pump(c: &mut Core) -> Vec<P2pOutput> {
        let mut v = Vec::new();
        while let Some(o) = c.p2p.poll_output() {
            if let P2pOutput::Event(P2pEvent::ConsentRequests { requests }) = &o {
                c.held_viewers = requests.clone();
                c.refresh_p2p_prompt();
            }
            v.push(o);
        }
        v
    }

    /// Signals among `outs` that carry our addresses or start a
    /// negotiation (Offer, Answer) or ask for one (Watch).
    fn negotiation(outs: &[P2pOutput]) -> Vec<Signal> {
        outs.iter()
            .filter_map(|o| match o {
                P2pOutput::Send { signal, .. }
                | P2pOutput::Unreliable { signal, .. }
                | P2pOutput::Reply { signal, .. }
                | P2pOutput::RelayReply { signal, .. }
                | P2pOutput::HeldReply { signal, .. } => Some(signal.clone()),
                P2pOutput::Event(_) => None,
            })
            .filter(|s| {
                matches!(
                    s,
                    Signal::Offer { .. } | Signal::Answer { .. } | Signal::Watch { .. }
                )
            })
            .collect()
    }

    fn prompt(c: &Core) -> Option<&P2pPrompt> {
        c.vm.p2p_prompt.as_ref()
    }

    /// Every way of losing the bridge while sharing (bridge connection
    /// lost for good, certificate required, refused, rate-limited until
    /// the retries run out, no answer) asks at once and holds viewers; no
    /// direct connection starts by itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_fallbacks_while_sharing_ask_first() {
        type Trigger = fn(&mut Core);
        let triggers: [(&str, Trigger); 5] = [
            ("bridge lost", |c| {
                // What SfuEvent::Ended leads to, until the attempts run out.
                for _ in 0..SFU_MAX_FAILURES {
                    c.sfu_retry_at = None;
                    c.sfu_failed_attempt();
                }
            }),
            ("cert_required", |c| {
                c.on_token_error(BRIDGE, BRIDGE_HASH, "cert_required".into())
            }),
            ("refused", |c| {
                c.on_token_error(BRIDGE, BRIDGE_HASH, "denied".into())
            }),
            ("rate_limited", |c| {
                for _ in 0..=TOKEN_BUSY_BACKOFF.len() {
                    c.on_token_error(BRIDGE, BRIDGE_HASH, "rate_limited".into());
                }
            }),
            ("no answer", |c| {
                let now = Instant::now();
                let t = c.token.as_mut().expect("token flow");
                t.attempts = TOKEN_RETRIES + 1;
                t.next_retry = now;
                c.on_timeout(now);
            }),
        ];
        for (what, trigger) in triggers {
            let mut c = test_core(true, false);
            connect(&mut c, "srv");
            bridge_hello(&mut c);
            share(&mut c);
            c.update_sharing_prompt(Instant::now() + SHARE_PROMPT_DELAY);
            assert_eq!(
                prompt(&c),
                None,
                "{what}: asked although the bridge is used"
            );

            trigger(&mut c);
            assert_eq!(c.bridge.mode(), Mode::P2p, "{what}: no fallback");
            c.update_sharing_prompt(Instant::now());
            assert!(
                prompt(&c).is_some_and(|p| p.sharing),
                "{what}: no prompt right after the fallback"
            );
            assert_eq!(c.p2p.policy(), DirectPolicy::Ask, "{what}");
            watch_from(&mut c, PEER, 41);
            let outs = pump(&mut c);
            assert!(negotiation(&outs).is_empty(), "{what}: {outs:?}");
            assert_eq!(
                prompt(&c).map(|p| p.viewers.clone()),
                Some(vec![(PEER, StreamKind::Screen)]),
                "{what}"
            );
            assert_eq!(c.p2p.viewer_count(), 0, "{what}");
        }
    }

    /// An update that finishes installing while something is shared or
    /// watched (started after the click on Update) does not restart mvid
    /// until a new click; when idle it restarts at once.
    #[cfg(feature = "updater")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn installed_update_waits_for_streams() {
        let relaunch = || PostExit::Relaunch {
            path: "/nonexistent/mvid-test.app".into(),
            macos_open: true,
        };
        let mut c = test_core(true, true);
        c.vm.relaying
            .insert((PEER, StreamKind::Screen), vec![PEER2]);
        assert!(c.streaming());
        c.on_update(UpdateEvent::Staged(Ok(relaunch())));
        assert!(!c.quit_requested, "streams are not stopped by themselves");
        assert!(c.shared.post_exit.lock().is_none());
        assert!(c.updater.ready_to_restart());
        // "Restart now" while still streaming asks again ...
        c.install_update(false);
        assert!(!c.quit_requested);
        // ... and restarts once confirmed.
        c.install_update(true);
        assert!(c.quit_requested);
        assert_eq!(*c.shared.post_exit.lock(), Some(relaunch()));

        let mut c = test_core(true, true);
        assert!(!c.streaming());
        c.on_update(UpdateEvent::Staged(Ok(relaunch())));
        assert!(c.quit_requested);
        assert_eq!(*c.shared.post_exit.lock(), Some(relaunch()));

        // "Update anyway" during a share: restarts when installed.
        let mut c = test_core(true, true);
        c.vm.relaying
            .insert((PEER, StreamKind::Screen), vec![PEER2]);
        c.update_confirmed = true;
        c.on_update(UpdateEvent::Staged(Ok(relaunch())));
        assert!(c.quit_requested);
    }

    /// Quitting normally with an installed Windows update that was not
    /// restarted for still runs the installer, without starting mvid again.
    #[cfg(feature = "updater")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unrestarted_update_finishes_quietly_at_exit() {
        let mut c = test_core(true, true);
        c.vm.relaying
            .insert((PEER, StreamKind::Screen), vec![PEER2]);
        let args = crate::update::windows::installer_args(std::path::Path::new("C:\\mvid"), false);
        c.on_update(UpdateEvent::Staged(Ok(PostExit::RunInstaller {
            exe: "setup.exe".into(),
            args,
        })));
        assert!(!c.quit_requested);
        c.shutdown().await;
        match c.shared.post_exit.lock().take() {
            Some(PostExit::RunInstaller { args, .. }) => {
                assert!(args.contains(&"/SILENT".to_string()));
                assert!(
                    !args
                        .iter()
                        .any(|a| a == crate::update::windows::RELAUNCH_ARG)
                );
            }
            p => panic!("{p:?}"),
        }
    }

    /// Headless: the fallback refuses direct viewers instead of asking.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn headless_fallback_refuses() {
        let mut c = test_core(true, true);
        connect(&mut c, "srv");
        bridge_hello(&mut c);
        share(&mut c);
        c.on_token_error(BRIDGE, BRIDGE_HASH, "denied".into());
        c.update_sharing_prompt(Instant::now() + SHARE_PROMPT_DELAY);
        assert_eq!(prompt(&c), None);
        assert_eq!(c.p2p.policy(), DirectPolicy::Refuse);
        watch_from(&mut c, PEER, 41);
        let outs = pump(&mut c);
        assert!(negotiation(&outs).is_empty());
        assert!(
            outs.iter().any(|o| matches!(
                o,
                P2pOutput::Reply {
                    to: PEER,
                    signal: Signal::Reject { sid: 41, .. }
                }
            )),
            "{outs:?}"
        );
    }

    /// SFU mode, but the stream is not in the room (its owner uses direct
    /// connections only): watching it asks first, sends no Watch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watch_outside_the_sfu_room_asks_first() {
        let mut c = test_core(true, false);
        connect(&mut c, "srv");
        bridge_hello(&mut c);
        // Room not settled yet: retried later, nothing asked or sent.
        assert!(!c.watch(PEER, StreamKind::Screen));
        assert_eq!(prompt(&c), None);
        c.vm.sfu = SfuStatus::Failed("x".into());
        assert!(c.watch(PEER, StreamKind::Screen));
        assert!(negotiation(&pump(&mut c)).is_empty());
        assert!(!c.p2p.is_watching(PEER, StreamKind::Screen));
        assert_eq!(
            prompt(&c).map(|p| p.watch.clone()),
            Some(vec![(PEER, StreamKind::Screen)])
        );
        // The stream shows up in the room after all: not asked any more.
        let id = c.sfu_id;
        c.on_sfu(
            id,
            SfuEvent::RemoteStream {
                session: PEER,
                kind: StreamKind::Screen,
                active: true,
            },
        );
        assert_eq!(prompt(&c), None);
        // Another one, allowed: the Watch goes out now.
        assert!(c.watch(PEER2, StreamKind::Screen));
        c.answer_p2p(P2pAnswer::Once);
        assert!(c.p2p.is_watching(PEER2, StreamKind::Screen));
        assert!(matches!(
            negotiation(&pump(&mut c))[..],
            [Signal::Watch { .. }]
        ));
    }

    /// Several queued watches that cannot start yet when the user agrees
    /// (bridge room not settled again) are all kept for retrying.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_watches_are_all_kept_for_retry() {
        let mut c = test_core(true, false);
        connect(&mut c, "srv");
        bridge_hello(&mut c);
        c.vm.sfu = SfuStatus::Failed("x".into());
        assert!(c.watch(PEER, StreamKind::Screen));
        assert!(c.watch(PEER2, StreamKind::Screen));
        assert_eq!(prompt(&c).map(|p| p.watch.len()), Some(2));
        c.vm.sfu = SfuStatus::RequestingToken;
        c.answer_p2p(P2pAnswer::Once);
        assert_eq!(
            c.pending_watches,
            vec![(PEER, StreamKind::Screen), (PEER2, StreamKind::Screen)]
        );
        c.vm.sfu = SfuStatus::Failed("x".into());
        c.try_pending_watch();
        assert!(c.pending_watches.is_empty());
        assert!(c.p2p.is_watching(PEER, StreamKind::Screen));
        assert!(c.p2p.is_watching(PEER2, StreamKind::Screen));
    }

    /// Sharing that started before the plugin and server connected (or
    /// goes on through a reconnect) is asked about once connected in P2P
    /// mode; a bridge hello within the delay means no prompt at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn share_before_connecting_is_asked_about() {
        let mut c = test_core(true, false);
        share(&mut c);
        c.update_sharing_prompt(Instant::now());
        assert_eq!(prompt(&c), None, "nobody to share with yet");
        connect(&mut c, "srv");
        let t0 = Instant::now();
        c.update_sharing_prompt(t0);
        assert_eq!(prompt(&c), None, "the bridge hello may still come");
        let at = c.share_prompt_at.expect("scheduled");
        assert!(at > t0 && at <= t0 + SHARE_PROMPT_DELAY);
        c.update_sharing_prompt(at);
        assert!(prompt(&c).is_some_and(|p| p.sharing));

        // Reconnect: asked again on the new connection.
        c.on_ipc(IpcEvent::Disconnected { reason: "x".into() });
        c.update_sharing_prompt(Instant::now());
        assert_eq!(prompt(&c), None);
        connect(&mut c, "srv");
        c.update_sharing_prompt(Instant::now() + SHARE_PROMPT_DELAY);
        assert!(prompt(&c).is_some_and(|p| p.sharing));

        // Server change with a bridge announced quickly: never asked.
        connect(&mut c, "srv2");
        assert_eq!(prompt(&c), None);
        c.update_sharing_prompt(Instant::now());
        bridge_hello(&mut c);
        c.update_sharing_prompt(Instant::now() + SHARE_PROMPT_DELAY);
        assert_eq!(prompt(&c), None);
    }

    /// The sharing prompt closes when sharing stops, and a cancelled one
    /// stays closed until a new share goes live.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sharing_prompt_follows_sharing() {
        let mut c = test_core(false, false);
        connect(&mut c, "srv");
        share(&mut c);
        let later = Instant::now() + SHARE_PROMPT_DELAY;
        c.update_sharing_prompt(later);
        assert!(prompt(&c).is_some_and(|p| p.sharing));
        c.stop_local(StreamKind::Screen);
        c.update_sharing_prompt(later);
        assert_eq!(prompt(&c), None, "prompt left up after sharing stopped");

        share(&mut c);
        c.update_sharing_prompt(later);
        assert!(prompt(&c).is_some_and(|p| p.sharing));
        c.answer_p2p(P2pAnswer::Cancel);
        c.update_sharing_prompt(later + SHARE_PROMPT_DELAY);
        assert_eq!(prompt(&c), None, "asked again right after Cancel");
        // A viewer is still asked about (and named).
        watch_from(&mut c, PEER, 9);
        pump(&mut c);
        assert_eq!(
            prompt(&c).map(|p| (p.viewers.clone(), p.sharing)),
            Some((vec![(PEER, StreamKind::Screen)], false))
        );
        c.answer_p2p(P2pAnswer::Cancel);
        pump(&mut c);
        // A new share asks again.
        c.stop_local(StreamKind::Screen);
        share(&mut c);
        c.update_sharing_prompt(later);
        assert!(prompt(&c).is_some_and(|p| p.sharing));
    }

    /// "Connect this time" applies to the server it was given on: another
    /// server asks again; back on the first one it applies again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_consent_is_per_server() {
        let mut c = test_core(false, false);
        connect(&mut c, "srv-a");
        c.answer_p2p(P2pAnswer::Once);
        assert!(c.p2p_allowed());
        assert_eq!(c.p2p.policy(), DirectPolicy::Allowed);

        connect(&mut c, "srv-b");
        assert!(!c.p2p_allowed());
        assert_eq!(c.p2p.policy(), DirectPolicy::Ask);
        share(&mut c);
        watch_from(&mut c, PEER, 3);
        assert!(negotiation(&pump(&mut c)).is_empty());
        assert_eq!(c.p2p.held_requests(), vec![(PEER, StreamKind::Screen)]);
        assert!(c.watch(PEER2, StreamKind::Screen));
        assert!(!c.p2p.is_watching(PEER2, StreamKind::Screen));

        connect(&mut c, "srv-a");
        assert!(c.p2p_allowed());
        assert_eq!(c.p2p.policy(), DirectPolicy::Allowed);
        assert!(!c.cfg.p2p_consent, "Once is not saved");
    }

    /// Commands the controller sent to a detached SFU session.
    fn sfu_cmds(rx: &mut mpsc::UnboundedReceiver<SfuCommand>) -> Vec<String> {
        let mut v = Vec::new();
        while let Ok(c) = rx.try_recv() {
            v.push(match c {
                SfuCommand::Publish {
                    kind,
                    params,
                    audio,
                    ..
                } => format!(
                    "publish {} {} {}{}",
                    kind.as_str(),
                    params.max_bitrate_bps / 1000,
                    params.max_fps,
                    if audio.is_some() { " +audio" } else { "" }
                ),
                SfuCommand::Unpublish { kind } => format!("unpublish {}", kind.as_str()),
                SfuCommand::UnpublishAudio => "unpublish audio".into(),
                SfuCommand::PublishAudio { .. } => "publish audio".into(),
                SfuCommand::Subscribe { session, kind } => {
                    format!("subscribe {session} {}", kind.as_str())
                }
                SfuCommand::Unsubscribe { session, kind } => {
                    format!("unsubscribe {session} {}", kind.as_str())
                }
                SfuCommand::Stats { tile, .. } => format!("stats {tile:?}"),
                // Sent with every new session; not what these tests check.
                SfuCommand::SetReceiveBuffer { .. } => continue,
                SfuCommand::Leave => "leave".into(),
            });
        }
        v
    }

    /// In the room with a detached SFU session (commands go to the receiver).
    fn in_room(c: &mut Core) -> mpsc::UnboundedReceiver<SfuCommand> {
        connect(c, "srv");
        bridge_hello(c);
        let (s, rx) = SfuSession::detached();
        c.sfu = Some(s);
        c.vm.sfu = SfuStatus::Connected { room: "r".into() };
        c.sfu_settle_at = None;
        rx
    }

    fn channel_with(c: &mut Core, alice_screen: bool) {
        let mut alice = peer(PEER, "alice");
        alice.screen = alice_screen;
        c.on_plugin(PluginToApp::Channel {
            channel_id: 1,
            channel_name: "Lobby".into(),
            users: vec![
                PeerInfo {
                    session: ME,
                    name: "me".into(),
                    is_local: true,
                    ..Default::default()
                },
                alice,
                peer(PEER2, "bob"),
            ],
        });
    }

    /// SFU subscribe on watch: a stream in the room is not received until
    /// watched, is unsubscribed on unwatch, and is dropped from the watched
    /// set when its owner stops sharing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sfu_streams_are_received_only_while_watched() {
        let mut c = test_core(true, false);
        let mut rx = in_room(&mut c);
        let id = c.sfu_id;
        let avail = |on| SfuEvent::Available {
            session: PEER,
            kind: StreamKind::Screen,
            on,
        };
        c.on_sfu(id, avail(true));
        assert!(c.vm.sfu_available.contains(&(PEER, StreamKind::Screen)));
        assert!(sfu_cmds(&mut rx).is_empty(), "nothing subscribed unwatched");

        c.on_ui(UiCommand::Watch {
            session: PEER,
            kind: StreamKind::Screen,
        });
        assert_eq!(sfu_cmds(&mut rx), ["subscribe 6 screen"]);
        assert!(
            !c.p2p.is_watching(PEER, StreamKind::Screen),
            "no direct copy"
        );
        assert_eq!(prompt(&c), None, "the bridge needs no consent");
        c.publish();
        assert!(c.vm.sfu_watching.contains(&(PEER, StreamKind::Screen)));
        // Watching again changes nothing.
        assert!(c.watch(PEER, StreamKind::Screen));
        assert!(sfu_cmds(&mut rx).is_empty());

        c.on_ui(UiCommand::Unwatch {
            session: PEER,
            kind: StreamKind::Screen,
        });
        assert_eq!(sfu_cmds(&mut rx), ["unsubscribe 6 screen"]);
        assert!(c.sfu_wanted.is_empty());

        // Republish (new settings): the stream leaves and comes back while
        // watched; the session re-subscribes by itself, the controller
        // keeps it watched.
        c.on_ui(UiCommand::Watch {
            session: PEER,
            kind: StreamKind::Screen,
        });
        sfu_cmds(&mut rx);
        c.on_sfu(id, avail(false));
        c.on_sfu(id, avail(true));
        assert!(c.sfu_wanted.contains(&(PEER, StreamKind::Screen)));
        assert!(sfu_cmds(&mut rx).is_empty());

        // Alice stops sharing: Mumble's flag and the room may tell in
        // either order; once both say so it is not watched any more.
        channel_with(&mut c, false);
        assert!(sfu_cmds(&mut rx).is_empty(), "still in the room");
        c.on_sfu(id, avail(false));
        assert_eq!(sfu_cmds(&mut rx), ["unsubscribe 6 screen"]);
        assert!(c.sfu_wanted.is_empty());
        // The other order.
        channel_with(&mut c, true);
        c.on_sfu(id, avail(true));
        c.on_ui(UiCommand::Watch {
            session: PEER,
            kind: StreamKind::Screen,
        });
        sfu_cmds(&mut rx);
        c.on_sfu(id, avail(false));
        assert!(
            c.sfu_wanted.contains(&(PEER, StreamKind::Screen)),
            "republish?"
        );
        channel_with(&mut c, false);
        assert_eq!(sfu_cmds(&mut rx), ["unsubscribe 6 screen"]);
        assert!(c.sfu_wanted.is_empty());
    }

    /// A stream watched directly because it was not in the room (yet) is
    /// taken from the room once it shows up there; the consent prompt for
    /// it goes away.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_appearing_in_the_room_moves_to_the_bridge() {
        let mut c = test_core(true, false);
        let mut rx = in_room(&mut c);
        assert!(c.watch(PEER, StreamKind::Screen));
        assert_eq!(
            prompt(&c).map(|p| p.watch.clone()),
            Some(vec![(PEER, StreamKind::Screen)])
        );
        let id = c.sfu_id;
        c.on_sfu(
            id,
            SfuEvent::Available {
                session: PEER,
                kind: StreamKind::Screen,
                on: true,
            },
        );
        assert_eq!(sfu_cmds(&mut rx), ["subscribe 6 screen"]);
        assert_eq!(prompt(&c), None);
        assert!(negotiation(&pump(&mut c)).is_empty());
    }

    /// Losing the bridge: what was watched through it is watched directly
    /// instead, which asks for consent first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_watches_fall_back_to_direct_with_consent() {
        let mut c = test_core(true, false);
        let _rx = in_room(&mut c);
        let id = c.sfu_id;
        c.on_sfu(
            id,
            SfuEvent::Available {
                session: PEER,
                kind: StreamKind::Screen,
                on: true,
            },
        );
        assert!(c.watch(PEER, StreamKind::Screen));
        c.on_token_error(BRIDGE, BRIDGE_HASH, "denied".into());
        assert_eq!(c.bridge.mode(), Mode::P2p);
        assert!(c.sfu_wanted.is_empty());
        c.try_pending_watch();
        assert!(negotiation(&pump(&mut c)).is_empty());
        assert_eq!(
            prompt(&c).map(|p| p.watch.clone()),
            Some(vec![(PEER, StreamKind::Screen)])
        );
    }

    /// New settings: capture caps change at once; the SFU publication is
    /// replaced (debounced) only for encoder changes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_apply_live() {
        use crate::settings::Quality;
        let mut c = test_core(true, false);
        let mut rx = in_room(&mut c);
        share(&mut c);
        assert_eq!(sfu_cmds(&mut rx), ["publish screen 2500 15"]);
        let limits = c.limits[&StreamKind::Screen].clone();
        assert_eq!((limits.max_height(), limits.max_fps()), (1080, 15));

        // Only the size cap: applied at capture, no republish.
        let mut v = c.cfg.video.clone();
        let mut p = v.effective(StreamKind::Screen);
        p.max_height = 720;
        v.set_params(StreamKind::Screen, p);
        c.on_ui(UiCommand::SetVideoSettings(v.clone()));
        assert_eq!(c.cfg.video.screen.quality, Quality::Custom);
        assert_eq!(limits.max_height(), 720);
        assert_eq!(c.republish_at, None);

        // A preset: new bitrate/fps -> republished after the delay.
        v.set_quality(StreamKind::Screen, Quality::DataSaver);
        c.on_ui(UiCommand::SetVideoSettings(v.clone()));
        assert_eq!((limits.max_height(), limits.max_fps()), (720, 10));
        let at = c.republish_at.expect("republish scheduled");
        assert!(sfu_cmds(&mut rx).is_empty(), "debounced");
        c.on_timeout(at);
        assert_eq!(sfu_cmds(&mut rx), ["publish screen 800 10"]);
        // The camera is not running: nothing to republish for it.
        v.set_quality(StreamKind::Camera, Quality::Best);
        c.on_ui(UiCommand::SetVideoSettings(v));
        assert_eq!(c.republish_at, None);
        assert_eq!(c.limits[&StreamKind::Camera].max_fps(), 30);
    }

    /// Screen-share audio: published next to the video, announced once it
    /// flows, and switched off live by the setting (the video goes on).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_audio_published_announced_and_switched_off() {
        let mut c = test_core(true, false);
        let mut rx = in_room(&mut c);
        assert_eq!(c.mumble_pid, Some(4242), "Mumble's PID from Welcome");
        c.test_tone = true;
        share(&mut c);
        let mut cmds = sfu_cmds(&mut rx);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !c.screen_audio_live() {
            let (id, st) = tokio::time::timeout_at(deadline, c.audio_rx.recv())
                .await
                .expect("audio status in time")
                .unwrap();
            c.on_audio_status(id, st);
        }
        cmds.extend(sfu_cmds(&mut rx));
        // Audio is published only once it captures: with the video if it
        // already did, else added right after.
        assert!(
            cmds == ["publish screen 2500 15 +audio"]
                || cmds == ["publish screen 2500 15", "publish audio"],
            "{cmds:?}"
        );
        c.publish();
        assert!(c.vm.screen_audio);
        assert!(c.shared.screen_audio_meter.lock().is_some());

        // Behave like a real share for the setting (the tone ignores it).
        c.test_tone = false;
        let mut v = c.cfg.video.clone();
        v.share_audio = false;
        c.on_ui(UiCommand::SetVideoSettings(v));
        assert_eq!(sfu_cmds(&mut rx), ["unpublish audio"]);
        assert!(c.screen_audio.is_none());
        assert!(c.is_live(StreamKind::Screen), "video goes on");
        c.publish();
        assert!(!c.vm.screen_audio);
        assert!(
            c.vm.messages
                .iter()
                .any(|m| m == "Computer audio is no longer shared")
        );
        // On again: from the next share (not the running one).
        let mut v = c.cfg.video.clone();
        v.share_audio = true;
        c.on_ui(UiCommand::SetVideoSettings(v));
        assert!(c.screen_audio.is_none());
        assert!(c.vm.messages.iter().any(|m| m.contains("next time")));
        c.stop_local(StreamKind::Screen);
        assert_eq!(sfu_cmds(&mut rx), ["unpublish screen"]);
    }

    /// Mumble's PID follows the plugin: lost on disconnect (whole-screen
    /// audio pauses, viewers stop getting the track), back with Welcome.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mumble_pid_follows_the_plugin_and_unavailable_unpublishes() {
        use crate::media::audio_capture::{AudioScope, CaptureError};
        let mut c = test_core(true, false);
        let mut rx = in_room(&mut c);
        assert_eq!(c.mumble_pid, Some(4242));
        c.test_tone = true;
        share(&mut c);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !c.screen_audio_live() {
            let (id, st) = tokio::time::timeout_at(deadline, c.audio_rx.recv())
                .await
                .expect("audio status in time")
                .unwrap();
            c.on_audio_status(id, st);
        }
        sfu_cmds(&mut rx);
        c.set_mumble_pid(None);
        assert_eq!(c.mumble_pid, None);
        // A failure of the capture: SFU audio is withdrawn, state says so,
        // the user is told once, the ScreenAudio stays for a recovery.
        let id = c.screen_audio.as_ref().unwrap().id;
        c.on_audio_status(
            id,
            AudioStatus::Unavailable(CaptureError::Unsupported("nope".into())),
        );
        assert_eq!(sfu_cmds(&mut rx), ["unpublish audio"]);
        assert!(c.screen_audio.is_some());
        assert!(c.vm.messages.iter().any(|m| m == "nope"));
        c.on_audio_status(
            id,
            AudioStatus::Warning(CaptureError::Other("again".into())),
        );
        assert!(
            !c.vm.messages.iter().any(|m| m == "again"),
            "once per share"
        );
        // Capturing again: published again.
        c.on_audio_status(
            id,
            AudioStatus::Capturing {
                scope: AudioScope::TestTone,
                self_excluded: true,
            },
        );
        assert_eq!(sfu_cmds(&mut rx), ["publish audio"]);
        c.stop_local(StreamKind::Screen);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn consent_reset_asks_again() {
        let mut c = test_core(false, false);
        c.cfg.p2p_consent = true;
        connect(&mut c, "srv");
        c.sync_policy();
        c.publish();
        assert_eq!(c.vm.consent, ConsentState::Always);
        c.on_ui(UiCommand::ResetP2pConsent);
        assert!(!c.cfg.p2p_consent);
        assert_eq!(c.p2p.policy(), DirectPolicy::Ask);
        c.publish();
        assert_eq!(c.vm.consent, ConsentState::Ask);
        c.answer_p2p(P2pAnswer::Once);
        c.publish();
        assert_eq!(c.vm.consent, ConsentState::ThisServer);
        c.on_ui(UiCommand::ResetP2pConsent);
        c.publish();
        assert_eq!(c.vm.consent, ConsentState::Ask);
        assert!(c.watch(PEER, StreamKind::Screen));
        assert!(prompt(&c).is_some(), "asked again");
    }

    #[cfg(feature = "gui")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn autostart_marker_from_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = test_core(false, false);
        assert_eq!(c.vm.autostart, None, "no config file, nothing saved");
        c.on_ui(UiCommand::SetAutostart(true));
        assert_eq!(c.vm.autostart, None);
        let path = dir.path().join("mvid").join(autostart::FILE_NAME);
        c.autostart_path = Some(path.clone());
        c.on_ui(UiCommand::SetAutostart(true));
        assert!(path.is_file());
        assert_eq!(c.vm.autostart, Some(true));
        c.on_ui(UiCommand::SetAutostart(false));
        assert!(!path.exists());
        assert_eq!(c.vm.autostart, Some(false));
    }

    #[test]
    fn camera_opens_with_headroom_for_live_changes() {
        use crate::settings::{Quality, ScreenContent, preset};
        let p = |q| preset(StreamKind::Camera, q, ScreenContent::Text);
        assert_eq!(camera_request(&p(Quality::DataSaver)), (720, 30));
        assert_eq!(camera_request(&p(Quality::Balanced)), (720, 30));
        let mut big = p(Quality::Best);
        big.max_height = 1080;
        big.max_fps = 60;
        assert_eq!(camera_request(&big), (1080, 60));
        big.max_height = 0;
        assert_eq!(camera_request(&big), (720, 60));
        // Layer sizes only matter with simulcast.
        let (auto, bal) = (p(Quality::Auto), p(Quality::Balanced));
        assert!(size_change_needs_restart(&auto, &bal));
        let screen = preset(StreamKind::Screen, Quality::Auto, ScreenContent::Text);
        let mut smaller = screen.clone();
        smaller.max_height = 720;
        assert!(!size_change_needs_restart(&screen, &smaller));
        assert!(!size_change_needs_restart(&auto, &auto));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stats_reports_reach_the_overlay_only_when_wanted() {
        let mut c = test_core(false, false);
        connect(&mut c, "srv");
        let tile = TileKey::local(StreamKind::Screen);
        let report = || StatsReport {
            tile,
            via: Via::P2p { peer: PEER },
            stats: Vec::new(),
        };
        c.on_stats(report());
        assert!(c.shared.stats.lock().is_empty(), "no overlay open");
        c.on_ui(UiCommand::SetStatsWanted(vec![tile]));
        assert!(c.stats_active());
        c.on_stats(report());
        let labels: Vec<String> = c.shared.stats.lock()[&tile]
            .iter()
            .map(|s| s.label.clone())
            .collect();
        assert_eq!(labels, ["P2P → alice"]);
        // A local share no connection carries says so instead of
        // "collecting stats…" forever.
        c.poll_stats();
        assert_eq!(c.shared.stats_idle.lock().get(&tile), Some(&"starting…"));
        assert_eq!(
            stats_idle_reason(tile, true),
            Some("not sent to anyone yet\n(nobody is watching)")
        );
        assert_eq!(
            stats_idle_reason(TileKey::remote(PEER, StreamKind::Screen), true),
            None
        );
        c.on_ui(UiCommand::SetStatsWanted(Vec::new()));
        assert!(c.shared.stats_idle.lock().is_empty());
        assert!(c.shared.stats.lock().is_empty());
        // "Show on all videos" polls without a per-tile wish.
        let mut v = c.cfg.video.clone();
        v.show_stats_all = true;
        c.on_ui(UiCommand::SetVideoSettings(v));
        assert!(c.stats_active());
    }

    #[test]
    fn ice_hosts_from_config() {
        let cfg = Config {
            ice_servers: vec![
                "stun:stun.l.google.com:19302".into(),
                "stun:[2001:db8::1]:3478".into(),
                "stun:stun.l.google.com:3478".into(),
            ],
            turn: Some(crate::config::TurnConfig {
                urls: vec!["turns:turn.example.org:5349?transport=tcp".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            ice_hosts(&cfg),
            vec!["stun.l.google.com", "2001:db8::1", "turn.example.org"]
        );
        assert!(
            ice_hosts(&Config {
                ice_servers: Vec::new(),
                ..Default::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn sent_what_classification() {
        assert_eq!(
            SentWhat::of(&Signal::Watch {
                sid: 3,
                kind: StreamKind::Screen
            }),
            SentWhat::P2p { sid: 3 }
        );
        assert_eq!(
            SentWhat::of(&Signal::Answer {
                sid: 4,
                sdp: String::new()
            }),
            SentWhat::P2p { sid: 4 }
        );
        assert_eq!(
            SentWhat::of(&Signal::TokenRequest {
                req: 9,
                pk: vec![0; 32]
            }),
            SentWhat::TokenRequest { req: 9 }
        );
        assert_eq!(SentWhat::of(&Signal::Bye { sid: 1 }), SentWhat::Other);
    }
}
