//! Real libwebrtc implementation of [`PeerBackend`] for P2P sessions.
//!
//! Uses the peer connection factory of LiveKit's shared runtime so P2P and
//! SFU share one libwebrtc instance (and local tracks can be used by both).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use livekit::rtc_engine::lk_runtime::LkRuntime;
use livekit::webrtc::peer_connection::TrackEvent;
use livekit::webrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use livekit::webrtc::prelude::*;
use livekit::webrtc::rtp_parameters::{DegradationPreference, RtpCodecCapability};
use livekit::webrtc::rtp_sender::{RtpSender, VideoEncoderBackend};
use mvid_proto::StreamKind;
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use crate::config::IceServerConfig;
use crate::media::audio::OPUS_MAX_BITRATE;
use crate::media::audio_playback::AudioPlayback;
use crate::media::relay::{self, HubTracks, RelayTap};
use crate::media::{FrameSink, Owner, TileKey, read_track_tapped};
use crate::p2p::{BackendEvent, PeerBackend, Role, SessionKey, StreamRef};
use crate::sdp::{Candidate, OPUS_SCREEN_FMTP, embed_candidates, munge_opus_fmtp};
use crate::settings::{Codec, ScreenContent, StreamParams, order_codecs, preset};

/// Default cap on ICE gathering before we send the SDP anyway.
pub const DEFAULT_GATHER_TIMEOUT: Duration = Duration::from_millis(1500);

/// Settings for [`RtcBackend`].
#[derive(Clone, Debug)]
pub struct RtcSettings {
    pub ice_servers: Vec<IceServerConfig>,
    pub gather_timeout: Duration,
}

impl Default for RtcSettings {
    fn default() -> Self {
        Self {
            ice_servers: Vec::new(),
            gather_timeout: DEFAULT_GATHER_TIMEOUT,
        }
    }
}

type Tasks = Arc<Mutex<Vec<JoinHandle<()>>>>;

struct Peer {
    pc: PeerConnection,
    kind: StreamKind,
    tasks: Vec<JoinHandle<()>>,
    /// Remote track readers (viewer side), spawned from libwebrtc callbacks.
    readers: Tasks,
    tile: Option<TileKey>,
    /// Our sender (sharer side), for live encoder changes.
    sender: Option<RtpSender>,
    /// Our screen-audio sender (sharer side, screen shares with audio).
    audio_sender: Option<RtpSender>,
    /// Playback id of the received screen audio (viewer side).
    audio_id: Arc<Mutex<AudioSlot>>,
    /// Sharer side: the tile we relay (`None`: our own stream).
    relay_of: Option<TileKey>,
}

/// Playback entry of a viewer session. `on_track` runs on the signalling
/// thread and may race with [`RtcBackend::close`]: both hold the lock while
/// they add/remove, and `closed` keeps a late track from being added.
#[derive(Default)]
struct AudioSlot {
    id: Option<u64>,
    closed: bool,
}

/// Keep libwebrtc's audio path alive for the whole run (call before any
/// peer connection is made; later calls do nothing).
///
/// The bundled libwebrtc reference-counts its media engine per peer
/// connection: the last connection closing calls `WebRtcVoiceEngine::
/// Terminate`, which shuts down livekit's synthetic audio device (the thread
/// that pulls received audio out of the jitter buffers every 10 ms). The
/// next connection's `Init` does not bring it back (livekit's `AdmProxy::Init`
/// is a no-op), so every stream after the first decoded nothing until the app
/// restarted (stats: "silent"; libwebrtc: "Packet buffer flushed").
///
/// Holding one idle, never-negotiated peer connection keeps the engine
/// referenced, so it is never terminated. Holding the `LkRuntime` here also
/// makes every `LkRuntime::instance()` (P2P, SFU rooms, tracks) share this
/// one factory instead of creating short-lived ones.
pub fn keep_media_engine() {
    struct Keep {
        _runtime: Arc<LkRuntime>,
        _idle: Option<PeerConnection>,
    }
    // SAFETY: libwebrtc objects are thread-safe ref-counted handles; these
    // are only held, never used.
    unsafe impl Send for Keep {}
    unsafe impl Sync for Keep {}
    static KEEP: std::sync::OnceLock<Keep> = std::sync::OnceLock::new();
    KEEP.get_or_init(|| {
        let runtime = LkRuntime::instance();
        let idle = match runtime
            .pc_factory()
            .create_peer_connection(RtcConfiguration::default())
        {
            Ok(pc) => Some(pc),
            Err(e) => {
                tracing::warn!(error = %e, "could not keep libwebrtc's audio engine alive");
                None
            }
        };
        Keep {
            _runtime: runtime,
            _idle: idle,
        }
    });
}

/// Codecs the local libwebrtc factory can encode.
pub fn encodable_codecs() -> Vec<Codec> {
    let mut v: Vec<Codec> = LkRuntime::instance()
        .pc_factory()
        .video_encoder_codecs(VideoEncoderBackend::Auto)
        .into_iter()
        .filter_map(Codec::from_webrtc)
        .collect();
    v.dedup();
    if !v.contains(&Codec::Vp8) {
        v.insert(0, Codec::Vp8);
    }
    v
}

/// Reorder `caps` so the codecs of `order` come first, in that order; the
/// rest (other codecs, rtx/red/fec) keep their relative order after them.
pub fn codec_preferences(
    mut caps: Vec<RtpCodecCapability>,
    order: &[Codec],
) -> Vec<RtpCodecCapability> {
    caps.sort_by_key(|c| {
        Codec::from_mime(&c.mime_type)
            .and_then(|codec| order.iter().position(|o| *o == codec))
            .unwrap_or(order.len())
    });
    caps
}

/// The stored encoder settings of `kind` (Auto if none were set).
fn current_send_params(
    send: &Mutex<HashMap<StreamKind, StreamParams>>,
    kind: StreamKind,
) -> StreamParams {
    send.lock()
        .get(&kind)
        .cloned()
        .unwrap_or_else(|| preset(kind, crate::settings::Quality::Auto, ScreenContent::Text))
}

/// Apply `p`'s ceilings and degradation preference to a sender (live).
/// The encodings are only modified, never added or removed.
fn apply_encoding(sender: &RtpSender, p: &StreamParams) -> Result<(), String> {
    let mut params = sender.parameters();
    if params.encodings.is_empty() {
        return Err("sender has no encodings yet".into());
    }
    for e in &mut params.encodings {
        e.max_bitrate = Some(p.max_bitrate_bps());
        e.max_framerate = Some(f64::from(p.max_fps));
    }
    params.set_degradation_preference(p.degradation.to_webrtc());
    sender.set_parameters(params).map_err(|e| e.to_string())
}

/// Whole-connection bitrate limits matching `p` (the congestion controller
/// starts at 1 Mbit/s or the cap, whichever is lower).
fn bitrate_settings(p: &StreamParams) -> BitrateSettings {
    let max = p.max_bitrate_bps();
    BitrateSettings {
        min_bitrate_bps: None,
        start_bitrate_bps: Some(max.min(1_000_000)),
        max_bitrate_bps: Some(max),
    }
}

/// Screen-audio sender ceiling (Opus 128 kbps).
fn apply_audio_encoding(sender: &RtpSender) -> Result<(), String> {
    let mut params = sender.parameters();
    if params.encodings.is_empty() {
        return Err("audio sender has no encodings yet".into());
    }
    for e in &mut params.encodings {
        e.max_bitrate = Some(OPUS_MAX_BITRATE);
    }
    sender.set_parameters(params).map_err(|e| e.to_string())
}

/// `desc` with the screen-audio Opus parameters on its Opus payload types
/// (unchanged when it has none or the result does not parse).
fn stereo_opus(desc: SessionDescription, ty: SdpType) -> SessionDescription {
    let sdp = desc.to_string();
    let munged = munge_opus_fmtp(&sdp, OPUS_SCREEN_FMTP);
    if munged == sdp {
        return desc;
    }
    match SessionDescription::parse(&munged, ty) {
        Ok(d) => d,
        Err(e) => {
            tracing::debug!(error = %e, "opus fmtp not applied");
            desc
        }
    }
}

/// Shared ICE gathering state for one peer connection.
#[derive(Default)]
struct Gathering {
    candidates: Mutex<Vec<Candidate>>,
    complete: AtomicBool,
    notify: Notify,
}

impl Gathering {
    async fn wait(&self, timeout: Duration) {
        let fut = async {
            loop {
                let notified = self.notify.notified();
                if self.complete.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        };
        if tokio::time::timeout(timeout, fut).await.is_err() {
            tracing::debug!("ice gathering capped by timeout");
        }
    }
}

/// libwebrtc-backed [`PeerBackend`]. Async work runs on the given tokio
/// runtime; results are reported on `events`.
pub struct RtcBackend {
    factory: PeerConnectionFactory,
    settings: RtcSettings,
    handle: tokio::runtime::Handle,
    events: mpsc::UnboundedSender<BackendEvent>,
    sink: Arc<dyn FrameSink>,
    tracks: HashMap<StreamKind, RtcVideoTrack>,
    /// Local kinds whose track carries mvid's own encoding (GPU), with its
    /// codec: their senders use the pass-through encoder and negotiate it.
    pre_encoded: HashMap<StreamKind, Codec>,
    /// Extra receive buffering ([`RtcBackend::set_receive_buffer`]).
    recv_buffer: Option<f64>,
    /// Computer audio sent with screen shares (added to every new screen
    /// session while set).
    audio_track: Option<RtcAudioTrack>,
    /// Where received screen audio is played (`None`: not played).
    playback: Option<Arc<AudioPlayback>>,
    peers: HashMap<SessionKey, Peer>,
    /// Encoder settings per kind (sharer side).
    ///
    /// Shared with the offer tasks, which apply the values current when
    /// the encodings exist (not the ones captured when the offer started:
    /// a change in between would otherwise be overwritten).
    send: Arc<Mutex<HashMap<StreamKind, StreamParams>>>,
    /// Codecs the factory can encode.
    encodable: Vec<Codec>,
    /// Relay taps of the remote tiles we watch over P2P.
    taps: HashMap<TileKey, Arc<RelayTap>>,
    /// Tracks of the relay hubs (tiles we re-publish).
    hubs: HashMap<TileKey, HubTracks>,
}

impl RtcBackend {
    pub fn new(
        settings: RtcSettings,
        handle: tokio::runtime::Handle,
        events: mpsc::UnboundedSender<BackendEvent>,
        sink: Arc<dyn FrameSink>,
    ) -> Self {
        keep_media_engine();
        Self {
            factory: LkRuntime::instance().pc_factory().clone(),
            settings,
            handle,
            events,
            sink,
            tracks: HashMap::new(),
            pre_encoded: Default::default(),
            recv_buffer: None,
            audio_track: None,
            playback: None,
            peers: HashMap::new(),
            send: Arc::new(Mutex::new(
                [StreamKind::Screen, StreamKind::Camera]
                    .into_iter()
                    .map(|k| {
                        (
                            k,
                            preset(k, crate::settings::Quality::Auto, ScreenContent::Text),
                        )
                    })
                    .collect(),
            )),
            encodable: encodable_codecs(),
            taps: HashMap::new(),
            hubs: HashMap::new(),
        }
    }

    /// Set the encoder settings for `kind`: applied live to the running
    /// sharer connections (bitrate, frame rate, degradation) and to new
    /// ones (also the codec preference, which needs a new negotiation).
    pub fn set_send_params(&mut self, kind: StreamKind, params: StreamParams) {
        // Stored first: an offer task still waiting for its encodings then
        // applies these values, not older ones.
        self.send.lock().insert(kind, params.clone());
        for (key, peer) in &self.peers {
            // Relay sessions keep their own settings.
            if key.role != Role::Sharer || peer.kind != kind || peer.relay_of.is_some() {
                continue;
            }
            if let Some(sender) = &peer.sender
                && let Err(e) = apply_encoding(sender, &params)
            {
                tracing::debug!(?key, error = %e, "live encoder change failed");
            }
            // No start value: that would reset the running bandwidth
            // estimate to it.
            let live = BitrateSettings {
                start_bitrate_bps: None,
                ..bitrate_settings(&params)
            };
            if let Err(e) = peer.pc.set_bitrate(live) {
                tracing::debug!(?key, error = %e, "set_bitrate failed");
            }
        }
    }

    /// The encoder settings new sharer connections of `kind` get.
    pub fn send_params(&self, kind: StreamKind) -> StreamParams {
        current_send_params(&self.send, kind)
    }

    /// Current encoder limits of the sharer connections of `kind`
    /// (max bitrate, max frame rate, degradation), for diagnostics/tests.
    pub fn sender_limits(
        &self,
        kind: StreamKind,
    ) -> Vec<(Option<u64>, Option<f64>, Option<DegradationPreference>)> {
        self.peers
            .iter()
            .filter(|(k, p)| k.role == Role::Sharer && p.kind == kind && p.relay_of.is_none())
            .filter_map(|(_, p)| p.sender.as_ref())
            .map(|s| {
                let params = s.parameters();
                let e = params.encodings.first();
                (
                    e.and_then(|e| e.max_bitrate),
                    e.and_then(|e| e.max_framerate),
                    params.degradation_preference(),
                )
            })
            .collect()
    }

    /// Connections whose stats belong to `tile`: the viewer connection of a
    /// remote tile, or every sharer connection of a local tile's kind; with
    /// the other side's session.
    pub fn stats_sources(&self, tile: TileKey) -> Vec<(u32, PeerConnection)> {
        let mut v: Vec<(u32, PeerConnection)> = self
            .peers
            .iter()
            .filter(|(k, p)| match tile.owner {
                Owner::Local => {
                    k.role == Role::Sharer && p.kind == tile.kind && p.relay_of.is_none()
                }
                Owner::Remote(_) => p.tile == Some(tile),
            })
            .map(|(k, p)| (k.peer, p.pc.clone()))
            .collect();
        v.sort_by_key(|(peer, _)| *peer);
        v
    }

    /// Replace the ICE server list (applies to new sessions).
    pub fn set_ice_servers(&mut self, servers: Vec<IceServerConfig>) {
        self.settings.ice_servers = servers;
    }

    /// Set (or clear) the local track sent for `kind`.
    pub fn set_local_track(&mut self, kind: StreamKind, track: Option<RtcVideoTrack>) {
        match track {
            Some(t) => {
                self.tracks.insert(kind, t);
            }
            None => {
                self.tracks.remove(&kind);
            }
        }
    }

    /// The codec the local track of `kind` is pre-encoded in, `None` when
    /// libwebrtc encodes it (applies to new sessions; set together with
    /// [`RtcBackend::set_local_track`]).
    pub fn set_local_pre_encoded(&mut self, kind: StreamKind, codec: Option<Codec>) {
        match codec {
            Some(c) => {
                self.pre_encoded.insert(kind, c);
            }
            None => {
                self.pre_encoded.remove(&kind);
            }
        }
    }

    /// Extra receive buffering of watched streams (seconds; `None`: WebRTC's
    /// adaptive minimum): running viewer connections now, new ones when they
    /// start.
    pub fn set_receive_buffer(&mut self, seconds: Option<f64>) {
        self.recv_buffer = seconds;
        for (key, peer) in &self.peers {
            if key.role == Role::Viewer {
                for r in peer.pc.receivers() {
                    r.set_jitter_buffer_minimum_delay(seconds);
                }
            }
        }
    }

    /// Set (or clear) the computer-audio track sent with screen shares.
    /// Applies to new sessions; running ones keep what they negotiated.
    pub fn set_local_audio(&mut self, track: Option<RtcAudioTrack>) {
        self.audio_track = track;
    }

    /// Play received screen audio through `playback`.
    pub fn set_audio_playback(&mut self, playback: Arc<AudioPlayback>) {
        self.playback = Some(playback);
    }

    /// Max bitrate of the screen-audio senders (diagnostics/tests).
    pub fn audio_sender_bitrates(&self) -> Vec<Option<u64>> {
        self.peers
            .values()
            .filter_map(|p| p.audio_sender.as_ref())
            .map(|s| s.parameters().encodings.first().and_then(|e| e.max_bitrate))
            .collect()
    }

    /// Number of live peer connections.
    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    /// Relay connections (we re-publish someone's stream) of `tile`, with
    /// the receiving session (diagnostics/tests).
    pub fn relay_peers(&self, tile: TileKey) -> Vec<u32> {
        let mut v: Vec<u32> = self
            .peers
            .iter()
            .filter(|(_, p)| p.relay_of == Some(tile))
            .map(|(k, _)| k.peer)
            .collect();
        v.sort_unstable();
        v
    }

    /// Whether a relay hub re-publishes `tile` (diagnostics/tests).
    pub fn has_relay_hub(&self, tile: TileKey) -> bool {
        self.hubs.contains_key(&tile)
    }

    /// Forget the tap and hub of `tile` (hub handles are dropped later).
    fn retire_hub(&mut self, tile: TileKey) {
        let tracks = self.hubs.remove(&tile);
        let sources = self.taps.remove(&tile).and_then(|t| t.clear_hub());
        relay::retire(tracks, sources);
    }

    /// Encoder settings of relay sessions: the Auto preset of `kind`.
    fn relay_params(kind: StreamKind) -> StreamParams {
        preset(kind, crate::settings::Quality::Auto, ScreenContent::Text)
    }

    /// The tracks re-publishing `tile`, created once frames flow.
    fn relay_tracks(&mut self, tile: TileKey) -> Option<HubTracks> {
        if let Some(h) = self.hubs.get(&tile) {
            return Some(h.clone());
        }
        let tap = self.taps.get(&tile)?.clone();
        let label = format!("mvid-relay-{}", tile.kind.as_str());
        let (video, audio) = tap.ensure_hub(
            &label,
            tile.kind == StreamKind::Screen,
            tile.kind == StreamKind::Screen,
            &self.handle,
        )?;
        let factory = LkRuntime::instance();
        let video = factory.pc_factory().create_video_track(&label, video);
        let audio = audio.map(|a| {
            factory
                .pc_factory()
                .create_audio_track(&format!("{label}-audio"), a)
        });
        let h = HubTracks { video, audio };
        self.hubs.insert(tile, h.clone());
        Some(h)
    }

    /// Prefer `order` on the video transceiver of `pc`. Failure only logs:
    /// negotiation then uses libwebrtc's default order.
    fn set_codec_preferences(&self, pc: &PeerConnection, order: &[Codec]) {
        let transceivers = pc.transceivers();
        let Some(t) = transceivers
            .iter()
            .find(|t| matches!(t.sender().track(), Some(MediaStreamTrack::Video(_))))
            .or(transceivers.first())
        else {
            return;
        };
        let send = self.factory.get_rtp_sender_capabilities(MediaType::Video);
        let res = t.set_codec_preferences(codec_preferences(send.codecs, order));
        if let Err(e) = res {
            // Newer libwebrtc checks the list against what it can receive.
            let recv = self.factory.get_rtp_receiver_capabilities(MediaType::Video);
            if let Err(e2) = t.set_codec_preferences(codec_preferences(recv.codecs, order)) {
                tracing::debug!(error = %e, error2 = %e2, "codec preferences not applied");
                return;
            }
        }
        tracing::debug!(
            order = ?order.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
            "codec preference"
        );
    }

    fn rtc_config(&self) -> RtcConfiguration {
        let mut cfg = RtcConfiguration::default();
        cfg.ice_servers = self
            .settings
            .ice_servers
            .iter()
            .map(|s| IceServer {
                urls: s.urls.clone(),
                username: s.username.clone(),
                password: s.credential.clone(),
            })
            .collect();
        cfg.continual_gathering_policy = ContinualGatheringPolicy::GatherOnce;
        cfg.ice_transport_type = IceTransportsType::All;
        cfg
    }

    fn fail(&self, key: SessionKey, error: impl Into<String>) {
        let _ = self.events.send(BackendEvent::Failed {
            key,
            error: error.into(),
        });
    }

    /// Create a peer connection with state and ICE observers installed.
    fn new_pc(&self, key: SessionKey) -> Result<(PeerConnection, Arc<Gathering>), String> {
        let pc = self
            .factory
            .create_peer_connection(self.rtc_config())
            .map_err(|e| format!("create peer connection: {e}"))?;
        let gathering = Arc::new(Gathering::default());
        {
            let g = gathering.clone();
            pc.on_ice_candidate(Some(Box::new(move |c: IceCandidate| {
                let idx = c.sdp_mline_index();
                if idx >= 0 {
                    g.candidates.lock().push(Candidate {
                        mline_index: idx as usize,
                        candidate: c.candidate(),
                    });
                }
            })));
        }
        {
            let g = gathering.clone();
            pc.on_ice_gathering_state_change(Some(Box::new(move |s: IceGatheringState| {
                if s == IceGatheringState::Complete {
                    g.complete.store(true, Ordering::SeqCst);
                    g.notify.notify_waiters();
                }
            })));
        }
        {
            let tx = self.events.clone();
            pc.on_connection_state_change(Some(Box::new(move |s: PeerConnectionState| {
                tracing::debug!(?key, state = ?s, "peer connection state");
                let ev = match s {
                    PeerConnectionState::Connected => Some(BackendEvent::Connected { key }),
                    PeerConnectionState::Failed => Some(BackendEvent::Failed {
                        key,
                        error: "connection failed (ICE/DTLS)".into(),
                    }),
                    _ => None,
                };
                if let Some(ev) = ev {
                    let _ = tx.send(ev);
                }
            })));
        }
        Ok((pc, gathering))
    }
}

/// Wait for gathering and return the local SDP with candidates embedded.
async fn finish_local_sdp(
    desc: &SessionDescription,
    gathering: &Gathering,
    timeout: Duration,
) -> String {
    gathering.wait(timeout).await;
    let cands = gathering.candidates.lock().clone();
    tracing::debug!(candidates = cands.len(), "embedding ice candidates");
    embed_candidates(&desc.to_string(), &cands)
}

impl PeerBackend for RtcBackend {
    fn create_offer(&mut self, key: SessionKey, stream: StreamRef) {
        debug_assert_eq!(key.role, Role::Sharer);
        let kind = stream.kind;
        // Our own track and computer audio, or a relay hub's.
        let pre_encoded = match stream.origin {
            Owner::Local => self.pre_encoded.get(&kind).copied(),
            Owner::Remote(_) => None,
        };
        let (track, audio_track, relay_of, fixed) = match stream.origin {
            Owner::Local => {
                let Some(track) = self.tracks.get(&kind).cloned() else {
                    self.fail(key, format!("not publishing {}", kind.as_str()));
                    return;
                };
                (track, self.audio_track.clone(), None, None)
            }
            Owner::Remote(o) => {
                let tile = TileKey::remote(o, kind);
                let Some(h) = self.relay_tracks(tile) else {
                    self.fail(key, "not receiving that stream yet");
                    return;
                };
                (h.video, h.audio, Some(tile), Some(Self::relay_params(kind)))
            }
        };
        let (pc, gathering) = match self.new_pc(key) {
            Ok(v) => v,
            Err(e) => return self.fail(key, e),
        };
        let sender = match pc.add_track(MediaStreamTrack::Video(track), &["mvid"]) {
            Ok(s) => s,
            Err(e) => {
                pc.close();
                return self.fail(key, format!("add track: {e}"));
            }
        };
        // Computer audio after the video (its m-line comes second; old
        // viewers answer it recvonly and decode it without playing it).
        let audio_sender = match (&audio_track, kind) {
            (Some(a), StreamKind::Screen) => {
                match pc.add_track(MediaStreamTrack::Audio(a.clone()), &["mvid"]) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        tracing::warn!(?key, error = %e, "screen audio not added");
                        None
                    }
                }
            }
            _ => None,
        };
        let params = fixed.clone().unwrap_or_else(|| self.send_params(kind));
        // Codec preference: the viewer's answer picks the first one it can
        // decode, so "VP9, else VP8" happens per viewer by itself.
        let order = if let Some(codec) = pre_encoded {
            // Our GPU encoder makes one codec; libwebrtc forwards it.
            sender.set_video_encoder_backend(VideoEncoderBackend::PreEncoded);
            vec![codec]
        } else {
            order_codecs(&params.codecs, &self.encodable)
        };
        self.set_codec_preferences(&pc, &order);
        if let Err(e) = pc.set_bitrate(bitrate_settings(&params)) {
            tracing::debug!(error = %e, "set_bitrate failed");
        }
        let tx = self.events.clone();
        let timeout = self.settings.gather_timeout;
        let pc2 = pc.clone();
        let sender2 = sender.clone();
        let audio_sender2 = audio_sender.clone();
        let send = self.send.clone();
        let task = self.handle.spawn(async move {
            let opts = OfferOptions {
                ice_restart: false,
                offer_to_receive_audio: Some(false),
                offer_to_receive_video: Some(false),
            };
            let res: Result<String, String> = async {
                let offer = pc2
                    .create_offer(opts)
                    .await
                    .map_err(|e| format!("create offer: {e}"))?;
                pc2.set_local_description(offer.clone())
                    .await
                    .map_err(|e| format!("set local offer: {e}"))?;
                // The encodings exist now: apply the ceilings before any
                // media flows (ICE has not even started). Read them now:
                // they may have changed since the offer started.
                let params = fixed.unwrap_or_else(|| current_send_params(&send, kind));
                if let Err(e) = apply_encoding(&sender2, &params) {
                    tracing::debug!(?key, error = %e, "initial encoder settings failed");
                }
                if let Some(a) = &audio_sender2
                    && let Err(e) = apply_audio_encoding(a)
                {
                    tracing::debug!(?key, error = %e, "audio encoder settings failed");
                }
                Ok(finish_local_sdp(&offer, &gathering, timeout).await)
            }
            .await;
            let _ = tx.send(match res {
                Ok(sdp) => BackendEvent::LocalSdp { key, sdp },
                Err(error) => BackendEvent::Failed { key, error },
            });
        });
        self.peers.insert(
            key,
            Peer {
                pc,
                kind,
                tasks: vec![task],
                readers: Tasks::default(),
                tile: None,
                sender: Some(sender),
                audio_sender,
                audio_id: Arc::default(),
                relay_of,
            },
        );
    }

    fn create_answer(&mut self, key: SessionKey, origin: u32, kind: StreamKind, offer_sdp: &str) {
        debug_assert_eq!(key.role, Role::Viewer);
        let offer = match SessionDescription::parse(offer_sdp, SdpType::Offer) {
            Ok(o) => o,
            Err(e) => return self.fail(key, format!("bad offer sdp: {e}")),
        };
        let (pc, gathering) = match self.new_pc(key) {
            Ok(v) => v,
            Err(e) => return self.fail(key, e),
        };
        // A relayed stream shows on its origin's tile.
        let tile = TileKey::remote(origin, kind);
        let tap = self.taps.entry(tile).or_default().clone();
        let readers: Tasks = Arc::default();
        let audio_id: Arc<Mutex<AudioSlot>> = Arc::default();
        {
            let sink = self.sink.clone();
            let handle = self.handle.clone();
            let readers = readers.clone();
            let playback = self.playback.clone();
            let audio_id = audio_id.clone();
            let recv_buffer = self.recv_buffer;
            pc.on_track(Some(Box::new(move |ev: TrackEvent| {
                // Extra receive buffering (smoother, more delay).
                ev.receiver.set_jitter_buffer_minimum_delay(recv_buffer);
                match ev.track {
                    MediaStreamTrack::Video(track) => {
                        tracing::info!(?key, "remote video track");
                        let t = handle.spawn(read_track_tapped(
                            track,
                            tile,
                            sink.clone(),
                            Some(tap.clone()),
                        ));
                        readers.lock().push(t);
                    }
                    MediaStreamTrack::Audio(track) => {
                        if kind != StreamKind::Screen {
                            return;
                        }
                        tracing::info!(?key, "remote screen audio track");
                        // Relayed on (if we relay this stream).
                        tap.set_audio_track(track.clone(), &handle);
                        let Some(p) = &playback else { return };
                        let mut slot = audio_id.lock();
                        if slot.closed {
                            return;
                        }
                        // `add` spawns the reader on the runtime.
                        let _guard = handle.enter();
                        let id = p.add(tile, track);
                        if let Some(old) = slot.id.replace(id) {
                            p.remove_if(tile, old);
                        }
                    }
                }
            })));
        }
        let tx = self.events.clone();
        let timeout = self.settings.gather_timeout;
        let pc2 = pc.clone();
        let task = self.handle.spawn(async move {
            let res: Result<String, String> = async {
                pc2.set_remote_description(offer)
                    .await
                    .map_err(|e| format!("set remote offer: {e}"))?;
                let answer = pc2
                    .create_answer(AnswerOptions::default())
                    .await
                    .map_err(|e| format!("create answer: {e}"))?;
                // Ask for (and decode) stereo music-quality Opus for screen
                // audio; a no-op without an audio m-line.
                let answer = stereo_opus(answer, SdpType::Answer);
                pc2.set_local_description(answer.clone())
                    .await
                    .map_err(|e| format!("set local answer: {e}"))?;
                Ok(finish_local_sdp(&answer, &gathering, timeout).await)
            }
            .await;
            let _ = tx.send(match res {
                Ok(sdp) => BackendEvent::LocalSdp { key, sdp },
                Err(error) => BackendEvent::Failed { key, error },
            });
        });
        self.peers.insert(
            key,
            Peer {
                pc,
                kind,
                tasks: vec![task],
                readers,
                tile: Some(tile),
                sender: None,
                audio_sender: None,
                audio_id,
                relay_of: None,
            },
        );
    }

    fn set_answer(&mut self, key: SessionKey, answer_sdp: &str) {
        let Some(peer) = self.peers.get_mut(&key) else {
            return self.fail(key, "no peer connection for answer");
        };
        // Stereo, 128 kbps, no DTX for our screen audio even when an older
        // viewer did not ask for it.
        let answer_sdp = if peer.audio_sender.is_some() {
            munge_opus_fmtp(answer_sdp, OPUS_SCREEN_FMTP)
        } else {
            answer_sdp.to_string()
        };
        let answer = match SessionDescription::parse(&answer_sdp, SdpType::Answer) {
            Ok(a) => a,
            Err(e) => return self.fail(key, format!("bad answer sdp: {e}")),
        };
        let pc = peer.pc.clone();
        let tx = self.events.clone();
        let task = self.handle.spawn(async move {
            if let Err(e) = pc.set_remote_description(answer).await {
                let _ = tx.send(BackendEvent::Failed {
                    key,
                    error: format!("set remote answer: {e}"),
                });
            }
        });
        peer.tasks.push(task);
    }

    fn close(&mut self, key: SessionKey) {
        let Some(peer) = self.peers.remove(&key) else {
            return;
        };
        peer.pc.on_connection_state_change(None);
        peer.pc.on_ice_candidate(None);
        peer.pc.on_ice_gathering_state_change(None);
        peer.pc.on_track(None);
        for t in &peer.tasks {
            t.abort();
        }
        for t in peer.readers.lock().drain(..) {
            t.abort();
        }
        peer.pc.close();
        if let Some(tile) = peer.relay_of
            && !self.peers.values().any(|p| p.relay_of == Some(tile))
        {
            // Nobody to relay to any more: stop re-encoding.
            let tracks = self.hubs.remove(&tile);
            let sources = self.taps.get(&tile).and_then(|t| t.clear_hub());
            relay::retire(tracks, sources);
        }
        if let Some(tile) = peer.tile {
            self.sink.on_end(tile);
            let mut slot = peer.audio_id.lock();
            slot.closed = true;
            if let (Some(p), Some(id)) = (&self.playback, slot.id.take()) {
                p.remove_if(tile, id);
            }
        }
        tracing::debug!(?key, "peer connection closed");
    }

    fn last_frame(&self, origin: u32, kind: StreamKind) -> Option<Instant> {
        self.taps
            .get(&TileKey::remote(origin, kind))
            .and_then(|t| t.last_frame())
    }

    fn drop_relay_hub(&mut self, origin: u32, kind: StreamKind) {
        self.retire_hub(TileKey::remote(origin, kind));
    }
}

impl Drop for RtcBackend {
    fn drop(&mut self) {
        let keys: Vec<SessionKey> = self.peers.keys().copied().collect();
        for k in keys {
            self.close(k);
        }
        let tiles: Vec<TileKey> = self.taps.keys().copied().collect();
        for t in tiles {
            self.retire_hub(t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(mime: &str) -> RtpCodecCapability {
        RtpCodecCapability {
            channels: None,
            clock_rate: Some(90_000),
            mime_type: mime.into(),
            sdp_fmtp_line: None,
        }
    }

    #[test]
    fn codec_preferences_put_preferred_first() {
        let caps = vec![
            cap("video/VP8"),
            cap("video/rtx"),
            cap("video/VP9"),
            cap("video/H264"),
            cap("video/H264"),
            cap("video/red"),
        ];
        let out = codec_preferences(caps, &[Codec::Vp9, Codec::H264, Codec::Vp8]);
        let mimes: Vec<&str> = out.iter().map(|c| c.mime_type.as_str()).collect();
        assert_eq!(
            mimes,
            [
                "video/VP9",
                "video/H264",
                "video/H264",
                "video/VP8",
                "video/rtx",
                "video/red"
            ]
        );
    }

    #[test]
    fn local_factory_encodes_vp8() {
        let enc = encodable_codecs();
        assert!(enc.contains(&Codec::Vp8), "{enc:?}");
    }
}
