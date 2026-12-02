//! Video quality settings.
//!
//! Two levels:
//!
//! * **Simple**: one [`Quality`] choice per stream (screen, camera) plus
//!   what the screen share mostly shows ([`ScreenContent`]). Each choice is a
//!   preset ([`preset`]) of the advanced values below.
//! * **Advanced**: per stream the picture size, frame rate and bitrate caps,
//!   codec preference, what to give up first when the network or CPU is
//!   short ([`Degradation`]) and SFU simulcast ([`StreamParams`]). Editing
//!   any of them makes the stream [`Quality::Custom`] (unless the values
//!   equal a preset, see [`VideoSettings::set_params`]).
//!
//! These are *ceilings and priorities*: libwebrtc's congestion control
//! already adapts the bitrate continuously to the available bandwidth
//! ("variable bitrate"), below these caps.

use mvid_proto::StreamKind;
use serde::{Deserialize, Serialize};

/// The simple quality choice of one stream.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    /// Recommended: adapts to the network within sensible limits.
    #[default]
    Auto,
    DataSaver,
    Balanced,
    Best,
    /// Advanced values set by hand ([`StreamSettings::custom`]).
    Custom,
}

impl Quality {
    /// The presets offered in the simple view (Custom is not chosen there).
    pub const PRESETS: [Quality; 4] = [
        Quality::Auto,
        Quality::DataSaver,
        Quality::Balanced,
        Quality::Best,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Quality::Auto => "Auto (recommended)",
            Quality::DataSaver => "Data saver",
            Quality::Balanced => "Balanced",
            Quality::Best => "Best quality",
            Quality::Custom => "Custom",
        }
    }

    /// One plain line under the choice.
    pub fn explain(self) -> &'static str {
        match self {
            Quality::Auto => "Adjusts to your connection automatically. Good for most people.",
            Quality::DataSaver => "Uses the least internet data. The picture is smaller.",
            Quality::Balanced => "A good picture without using too much data.",
            Quality::Best => "The sharpest picture. Needs a fast connection.",
            Quality::Custom => "Set by hand in Advanced.",
        }
    }
}

/// What a screen share mostly shows.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScreenContent {
    /// Documents, code, slides: keep text sharp, fewer frames are fine.
    #[default]
    Text,
    /// Videos, games: keep it smooth, the picture may get softer.
    Motion,
}

impl ScreenContent {
    pub const ALL: [ScreenContent; 2] = [ScreenContent::Text, ScreenContent::Motion];

    pub fn label(self) -> &'static str {
        match self {
            ScreenContent::Text => "Text & slides (sharp)",
            ScreenContent::Motion => "Video & motion (smooth)",
        }
    }

    pub fn explain(self) -> &'static str {
        match self {
            ScreenContent::Text => "Keeps writing readable; moving things may stutter.",
            ScreenContent::Motion => "Keeps movement smooth; small text may get blurry.",
        }
    }
}

/// What the encoder gives up first when bandwidth or CPU is short.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum Degradation {
    /// Lower the frame rate, keep the picture size (text stays sharp).
    KeepResolution,
    /// Lower the picture size, keep the frame rate (motion stays smooth).
    KeepFramerate,
    /// A bit of both.
    #[default]
    Balanced,
}

impl Degradation {
    pub const ALL: [Degradation; 3] = [
        Degradation::KeepResolution,
        Degradation::KeepFramerate,
        Degradation::Balanced,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Degradation::KeepResolution => "Keep resolution",
            Degradation::KeepFramerate => "Keep frame rate",
            Degradation::Balanced => "Balanced",
        }
    }

    /// The libwebrtc value. Note WebRTC's naming: `MaintainResolution`
    /// lowers the frame rate, `MaintainFramerate` lowers the resolution.
    pub fn to_webrtc(self) -> livekit::webrtc::rtp_parameters::DegradationPreference {
        use livekit::webrtc::rtp_parameters::DegradationPreference as D;
        match self {
            Degradation::KeepResolution => D::MaintainResolution,
            Degradation::KeepFramerate => D::MaintainFramerate,
            Degradation::Balanced => D::Balanced,
        }
    }
}

/// The codec of GPU encoding (Windows hardware encoders).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum GpuCodec {
    /// Every GPU encoder has it; cheapest to decode.
    #[default]
    H264,
    /// Better picture at the same bitrate; needs an AV1 encoder (NVIDIA RTX
    /// 40+, AMD RX 7000+, Intel Arc). Viewers decode it in software.
    Av1,
}

/// Which codec GPU encoding tries first for the codec list `prefs` (the
/// other one is the fallback): AV1, unless H.264 is placed above it.
///
/// The list also drives libwebrtc's CPU encoding, whose AV1 (libaom) is far
/// too slow for screen sharing, so the defaults keep VP9 first and AV1 is
/// preferred here instead.
pub fn gpu_codec(prefs: &[Codec]) -> GpuCodec {
    let pos = |c: Codec| prefs.iter().position(|x| *x == c);
    match (pos(Codec::Av1), pos(Codec::H264)) {
        (Some(a), Some(h)) if h < a => GpuCodec::H264,
        (None, Some(_)) => GpuCodec::H264,
        _ => GpuCodec::Av1,
    }
}

impl GpuCodec {
    /// Whether `c` can be encoded on the GPU.
    pub fn from_codec(c: Codec) -> Option<GpuCodec> {
        match c {
            Codec::H264 => Some(GpuCodec::H264),
            Codec::Av1 => Some(GpuCodec::Av1),
            _ => None,
        }
    }

    /// The RTP codec it is sent as.
    pub fn codec(self) -> Codec {
        match self {
            GpuCodec::H264 => Codec::H264,
            GpuCodec::Av1 => Codec::Av1,
        }
    }
}

/// Video codecs the settings can prefer.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Vp8,
    Vp9,
    Av1,
    H264,
}

impl Codec {
    pub const ALL: [Codec; 4] = [Codec::Vp8, Codec::Vp9, Codec::Av1, Codec::H264];

    /// Lowercase SDP name (`vp8`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::Vp8 => "vp8",
            Codec::Vp9 => "vp9",
            Codec::Av1 => "av1",
            Codec::H264 => "h264",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Codec::Vp8 => "VP8",
            Codec::Vp9 => "VP9",
            Codec::Av1 => "AV1",
            Codec::H264 => "H.264",
        }
    }

    pub fn from_name(name: &str) -> Option<Codec> {
        Codec::ALL
            .into_iter()
            .find(|c| c.as_str().eq_ignore_ascii_case(name.trim()))
    }

    /// The codec of an RTP mime type (`video/VP9`).
    pub fn from_mime(mime: &str) -> Option<Codec> {
        Codec::from_name(mime.rsplit('/').next().unwrap_or(""))
    }

    pub fn to_livekit(self) -> livekit::options::VideoCodec {
        use livekit::options::VideoCodec as V;
        match self {
            Codec::Vp8 => V::VP8,
            Codec::Vp9 => V::VP9,
            Codec::Av1 => V::AV1,
            Codec::H264 => V::H264,
        }
    }

    pub fn from_webrtc(c: livekit::webrtc::video_codec::VideoCodec) -> Option<Codec> {
        Codec::from_name(c.as_str())
    }
}

/// The first preferred codec this machine can encode (VP8 otherwise: every
/// libwebrtc build has it).
pub fn pick_codec(prefs: &[Codec], encodable: &[Codec]) -> Codec {
    prefs
        .iter()
        .copied()
        .find(|c| encodable.contains(c))
        .unwrap_or(Codec::Vp8)
}

/// Encodable codecs in preference order: the preferred ones first, then
/// the rest (offered as fallbacks so negotiation never fails for lack of a
/// common codec).
pub fn order_codecs(prefs: &[Codec], encodable: &[Codec]) -> Vec<Codec> {
    let mut out: Vec<Codec> = prefs
        .iter()
        .copied()
        .filter(|c| encodable.contains(c))
        .collect();
    for c in encodable {
        if !out.contains(c) {
            out.push(*c);
        }
    }
    out
}

/// Advanced per-stream values (also what each preset expands to).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct StreamParams {
    /// Highest picture height sent, in pixels; 0 = as captured.
    pub max_height: u32,
    /// Highest frame rate captured and sent.
    pub max_fps: u32,
    /// Bitrate ceiling in kbit/s (the encoder adapts below it).
    pub max_bitrate_kbps: u32,
    /// Codec preference, best first.
    pub codecs: Vec<Codec>,
    pub degradation: Degradation,
    /// Send several sizes at once so a video bridge (SFU) can give each
    /// viewer what their connection handles. Ignored for direct (P2P).
    pub simulcast: bool,
}

impl Default for StreamParams {
    fn default() -> Self {
        preset(StreamKind::Camera, Quality::Auto, ScreenContent::Text)
    }
}

/// Limits of the advanced values.
pub const MIN_HEIGHT: u32 = 144;
pub const MAX_HEIGHT: u32 = 2160;
pub const MIN_KBPS: u32 = 100;
pub const MAX_KBPS: u32 = 20_000;
/// Choices of [`VideoSettings::watch_buffer_ms`].
pub const WATCH_BUFFERS_MS: [u32; 5] = [0, 100, 250, 500, 1000];
/// Upper bound of [`VideoSettings::watch_buffer_ms`] (WebRTC allows 4 s).
pub const MAX_WATCH_BUFFER_MS: u32 = 2000;

/// [`VideoSettings::watch_buffer_ms`] as WebRTC's minimum jitter-buffer
/// delay (`None`: its own adaptive minimum).
pub fn watch_buffer_seconds(ms: u32) -> Option<f64> {
    (ms > 0).then(|| f64::from(ms.min(MAX_WATCH_BUFFER_MS)) / 1000.0)
}

/// Highest frame rate a stream can be set to (high-refresh monitors).
pub const MAX_FPS: u32 = 360;

impl StreamParams {
    /// Clamp into sane ranges; drop duplicate codecs; never no codec.
    pub fn sanitized(mut self) -> Self {
        if self.max_height != 0 {
            self.max_height = self.max_height.clamp(MIN_HEIGHT, MAX_HEIGHT) & !1;
        }
        self.max_fps = self.max_fps.clamp(1, MAX_FPS);
        self.max_bitrate_kbps = self.max_bitrate_kbps.clamp(MIN_KBPS, MAX_KBPS);
        let mut seen = Vec::new();
        self.codecs.retain(|c| {
            let new = !seen.contains(c);
            seen.push(*c);
            new
        });
        if self.codecs.is_empty() {
            self.codecs.push(Codec::Vp8);
        }
        self
    }

    pub fn max_bitrate_bps(&self) -> u64 {
        u64::from(self.max_bitrate_kbps) * 1000
    }

    /// Whether going from `self` to `other` needs a new SFU publication
    /// (the SFU encoder cannot be changed in place; the picture-size cap
    /// is applied at capture and needs nothing).
    pub fn needs_republish(&self, other: &StreamParams) -> bool {
        self.max_fps != other.max_fps
            || self.max_bitrate_kbps != other.max_bitrate_kbps
            || self.codecs.first() != other.codecs.first()
            || self.degradation != other.degradation
            || self.simulcast != other.simulcast
    }
}

/// Simple choice plus the hand-set values of one stream.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(default)]
pub struct StreamSettings {
    pub quality: Quality,
    /// Used when `quality` is [`Quality::Custom`].
    pub custom: StreamParams,
}

/// All video settings (the `[video]` table of the config file).
///
/// Read through [`RawVideoSettings`], so a missing (or partial) `custom`
/// table is filled from that stream's own Auto preset, not another
/// stream's values.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(from = "RawVideoSettings")]
pub struct VideoSettings {
    pub screen: StreamSettings,
    pub camera: StreamSettings,
    pub screen_content: ScreenContent,
    /// Show the statistics overlay on every video.
    pub show_stats_all: bool,
    /// Keep the display from sleeping, dimming or locking for inactivity
    /// while somebody else's video is on screen (see [`crate::keep_awake`]).
    pub keep_screen_awake: bool,
    /// Share computer audio with screen shares (whole display: everything
    /// except Mumble and mvid; one app/window: only that app). Camera
    /// shares never carry computer audio. Applies from the next share.
    pub share_audio: bool,
    /// Encode screen shares with the GPU's encoder where mvid has one
    /// (Windows: Media Foundation; codec: [`gpu_codec`] of the screen's
    /// codec list). Applies from the next share.
    pub gpu_encode: bool,
    /// Extra receive buffering while watching, in ms (0: WebRTC's adaptive
    /// minimum, the lowest delay). Smooths network hiccups at the cost of
    /// that much more delay; applies at once.
    pub watch_buffer_ms: u32,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            screen: StreamSettings {
                quality: Quality::Auto,
                custom: preset(StreamKind::Screen, Quality::Auto, ScreenContent::Text),
            },
            camera: StreamSettings {
                quality: Quality::Auto,
                custom: preset(StreamKind::Camera, Quality::Auto, ScreenContent::Text),
            },
            screen_content: ScreenContent::Text,
            show_stats_all: false,
            keep_screen_awake: true,
            share_audio: true,
            gpu_encode: true,
            watch_buffer_ms: 0,
        }
    }
}

/// One stream's advanced values as written in the file (any may be left
/// out).
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawParams {
    max_height: Option<u32>,
    max_fps: Option<u32>,
    max_bitrate_kbps: Option<u32>,
    codecs: Option<Vec<Codec>>,
    degradation: Option<Degradation>,
    simulcast: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawStream {
    quality: Quality,
    custom: RawParams,
}

/// [`VideoSettings`] as written in the file.
#[derive(Deserialize)]
#[serde(default)]
struct RawVideoSettings {
    screen: RawStream,
    camera: RawStream,
    screen_content: ScreenContent,
    show_stats_all: bool,
    keep_screen_awake: bool,
    share_audio: bool,
    gpu_encode: bool,
    watch_buffer_ms: u32,
}

impl Default for RawVideoSettings {
    fn default() -> Self {
        let d = VideoSettings::default();
        Self {
            screen: RawStream::default(),
            camera: RawStream::default(),
            screen_content: d.screen_content,
            show_stats_all: d.show_stats_all,
            keep_screen_awake: d.keep_screen_awake,
            share_audio: d.share_audio,
            gpu_encode: d.gpu_encode,
            watch_buffer_ms: d.watch_buffer_ms,
        }
    }
}

impl From<RawVideoSettings> for VideoSettings {
    fn from(r: RawVideoSettings) -> Self {
        let content = r.screen_content;
        let stream = |kind: StreamKind, s: RawStream| {
            let base = preset(kind, Quality::Auto, content);
            let c = s.custom;
            StreamSettings {
                quality: s.quality,
                custom: StreamParams {
                    max_height: c.max_height.unwrap_or(base.max_height),
                    max_fps: c.max_fps.unwrap_or(base.max_fps),
                    max_bitrate_kbps: c.max_bitrate_kbps.unwrap_or(base.max_bitrate_kbps),
                    codecs: c.codecs.unwrap_or(base.codecs),
                    degradation: c.degradation.unwrap_or(base.degradation),
                    simulcast: c.simulcast.unwrap_or(base.simulcast),
                },
            }
        };
        Self {
            screen: stream(StreamKind::Screen, r.screen),
            camera: stream(StreamKind::Camera, r.camera),
            screen_content: content,
            show_stats_all: r.show_stats_all,
            keep_screen_awake: r.keep_screen_awake,
            share_audio: r.share_audio,
            gpu_encode: r.gpu_encode,
            watch_buffer_ms: r.watch_buffer_ms.min(MAX_WATCH_BUFFER_MS),
        }
    }
}

impl VideoSettings {
    pub fn stream(&self, kind: StreamKind) -> &StreamSettings {
        match kind {
            StreamKind::Screen => &self.screen,
            StreamKind::Camera => &self.camera,
        }
    }

    pub fn stream_mut(&mut self, kind: StreamKind) -> &mut StreamSettings {
        match kind {
            StreamKind::Screen => &mut self.screen,
            StreamKind::Camera => &mut self.camera,
        }
    }

    /// The values in effect for `kind`.
    pub fn effective(&self, kind: StreamKind) -> StreamParams {
        let s = self.stream(kind);
        match s.quality {
            Quality::Custom => s.custom.clone(),
            q => preset(kind, q, self.screen_content),
        }
    }

    /// Choose a preset in the simple view.
    pub fn set_quality(&mut self, kind: StreamKind, q: Quality) {
        let content = self.screen_content;
        let s = self.stream_mut(kind);
        if q == Quality::Custom {
            // Keep what is in effect as the starting point.
            if s.quality != Quality::Custom {
                s.custom = preset(kind, s.quality, content);
            }
        }
        s.quality = q;
    }

    /// An advanced value was edited: store `params`; the stream becomes the
    /// preset they equal, or Custom.
    pub fn set_params(&mut self, kind: StreamKind, params: StreamParams) {
        self.set_params_for(kind, params, None);
    }

    /// [`Self::set_params`] on a machine that encodes `encodable`: codec
    /// lists that come out in the same order there count as equal (the
    /// settings window stores the whole reordered list).
    pub fn set_params_for(
        &mut self,
        kind: StreamKind,
        params: StreamParams,
        encodable: Option<&[Codec]>,
    ) {
        let params = params.sanitized();
        let content = self.screen_content;
        let s = self.stream_mut(kind);
        s.quality = detect_quality_for(kind, content, &params, encodable);
        s.custom = params;
    }

    /// "Reset to defaults": every stream back to Auto. The screen content
    /// choice, "share computer audio" and GPU encoding, the stats
    /// overlay switch and "keep the screen awake" (display preferences) are
    /// kept.
    pub fn reset_quality(&mut self) {
        *self = VideoSettings {
            screen_content: self.screen_content,
            show_stats_all: self.show_stats_all,
            keep_screen_awake: self.keep_screen_awake,
            share_audio: self.share_audio,
            gpu_encode: self.gpu_encode,
            watch_buffer_ms: self.watch_buffer_ms,
            ..VideoSettings::default()
        };
        // Custom values start from Auto for the kept content.
        self.screen.custom = preset(StreamKind::Screen, Quality::Auto, self.screen_content);
    }

    pub fn sanitized(mut self) -> Self {
        self.screen.custom = self.screen.custom.sanitized();
        self.camera.custom = self.camera.custom.sanitized();
        self.watch_buffer_ms = self.watch_buffer_ms.min(MAX_WATCH_BUFFER_MS);
        self
    }
}

/// The preset `params` equal, else [`Quality::Custom`].
pub fn detect_quality(kind: StreamKind, content: ScreenContent, params: &StreamParams) -> Quality {
    detect_quality_for(kind, content, params, None)
}

/// [`detect_quality`]; with `encodable`, codec lists are compared by the
/// order they give on this machine ([`order_codecs`]), which is all that
/// takes effect.
pub fn detect_quality_for(
    kind: StreamKind,
    content: ScreenContent,
    params: &StreamParams,
    encodable: Option<&[Codec]>,
) -> Quality {
    let same = |p: &StreamParams| match encodable {
        None => p == params,
        Some(enc) => {
            let strip = |x: &StreamParams| StreamParams {
                codecs: Vec::new(),
                ..x.clone()
            };
            strip(p) == strip(params)
                && order_codecs(&p.codecs, enc) == order_codecs(&params.codecs, enc)
        }
    };
    Quality::PRESETS
        .into_iter()
        .find(|q| same(&preset(kind, *q, content)))
        .unwrap_or(Quality::Custom)
}

/// What each simple choice means. `content` only matters for the screen.
///
/// | stream | preset     | max height | fps (text/motion) | kbps | codecs   |
/// |--------|------------|-----------:|------------------:|-----:|----------|
/// | screen | Auto       | 1080       | 15 / 30           | 2500 | VP9, VP8 |
/// | screen | Data saver | 720        | 10 / 15           |  800 | VP9, VP8 |
/// | screen | Balanced   | 1080       | 15 / 24           | 1500 | VP9, VP8 |
/// | screen | Best       | 1440       | 30 / 30           | 5000 | VP9, VP8 |
/// | camera | Auto       | 720        | 30                | 1500 | VP8      |
/// | camera | Data saver | 360        | 15                |  350 | VP8      |
/// | camera | Balanced   | 540        | 24                |  800 | VP8      |
/// | camera | Best       | 720        | 30                | 2500 | VP8      |
///
/// Screen: keep resolution for text, balanced for motion, no simulcast.
/// Camera: keep frame rate, simulcast in the SFU (except Data saver, where
/// the extra layers would cost more than they save).
pub fn preset(kind: StreamKind, q: Quality, content: ScreenContent) -> StreamParams {
    // Custom has no preset of its own: it starts from Auto.
    let q = if q == Quality::Custom {
        Quality::Auto
    } else {
        q
    };
    match kind {
        StreamKind::Screen => {
            let motion = content == ScreenContent::Motion;
            let (max_height, fps_text, fps_motion, kbps) = match q {
                Quality::DataSaver => (720, 10, 15, 800),
                Quality::Balanced => (1080, 15, 24, 1500),
                Quality::Best => (1440, 30, 30, 5000),
                Quality::Auto | Quality::Custom => (1080, 15, 30, 2500),
            };
            StreamParams {
                max_height,
                max_fps: if motion { fps_motion } else { fps_text },
                max_bitrate_kbps: kbps,
                codecs: vec![Codec::Vp9, Codec::Vp8],
                degradation: if motion {
                    Degradation::Balanced
                } else {
                    Degradation::KeepResolution
                },
                simulcast: false,
            }
        }
        StreamKind::Camera => {
            let (max_height, fps, kbps, simulcast) = match q {
                Quality::DataSaver => (360, 15, 350, false),
                Quality::Balanced => (540, 24, 800, true),
                Quality::Best => (720, 30, 2500, true),
                Quality::Auto | Quality::Custom => (720, 30, 1500, true),
            };
            StreamParams {
                max_height,
                max_fps: fps,
                max_bitrate_kbps: kbps,
                codecs: vec![Codec::Vp8],
                degradation: Degradation::KeepFramerate,
                simulcast,
            }
        }
    }
}

/// Size of a `w`x`h` picture capped to `max_height` (0 = no cap), keeping
/// the aspect ratio and even dimensions.
pub fn capped_size(w: u32, h: u32, max_height: u32) -> (u32, u32) {
    if max_height == 0 || h <= max_height || w == 0 || h == 0 {
        return (w, h);
    }
    let nw = (u64::from(w) * u64::from(max_height) / u64::from(h)) as u32;
    ((nw.max(2)) & !1, max_height.max(2) & !1)
}

/// The resolution a source declares to libwebrtc / LiveKit (which sizes
/// SFU layers from it): 16:9 at the height cap, or `fallback_h` without one.
pub fn declared_size(max_height: u32, fallback_h: u32) -> (u32, u32) {
    let h = if max_height == 0 {
        fallback_h
    } else {
        max_height
    };
    ((h * 16 / 9) & !1, h & !1)
}

/// A camera as listed by the OS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraEntry {
    /// Index for opening it (OS enumeration order).
    pub index: u32,
    /// Stable id (macOS unique id, Windows symbolic link), may be empty.
    pub id: String,
    /// Friendly name.
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_buffer_maps_to_webrtc_seconds() {
        assert_eq!(watch_buffer_seconds(0), None);
        assert_eq!(watch_buffer_seconds(250), Some(0.25));
        assert_eq!(watch_buffer_seconds(60_000), Some(2.0));
        let v = VideoSettings {
            watch_buffer_ms: 9999,
            ..VideoSettings::default()
        }
        .sanitized();
        assert_eq!(v.watch_buffer_ms, MAX_WATCH_BUFFER_MS);
    }

    #[test]
    fn gpu_codec_prefers_av1_unless_h264_is_above() {
        use Codec::*;
        assert_eq!(gpu_codec(&[Vp9, Vp8]), GpuCodec::Av1);
        assert_eq!(gpu_codec(&[Av1, Vp9, Vp8, H264]), GpuCodec::Av1);
        assert_eq!(gpu_codec(&[Vp9, Av1, H264]), GpuCodec::Av1);
        assert_eq!(gpu_codec(&[Vp9, H264, Vp8, Av1]), GpuCodec::H264);
        assert_eq!(gpu_codec(&[H264]), GpuCodec::H264);
        assert_eq!(GpuCodec::from_codec(Vp9), None);
        assert_eq!(GpuCodec::from_codec(Av1), Some(GpuCodec::Av1));
    }

    #[test]
    fn presets_match_the_documented_table() {
        let s = |q, c| preset(StreamKind::Screen, q, c);
        let auto = s(Quality::Auto, ScreenContent::Text);
        assert_eq!(
            (auto.max_height, auto.max_fps, auto.max_bitrate_kbps),
            (1080, 15, 2500)
        );
        assert_eq!(auto.degradation, Degradation::KeepResolution);
        assert_eq!(auto.codecs, vec![Codec::Vp9, Codec::Vp8]);
        assert!(!auto.simulcast);
        let motion = s(Quality::Auto, ScreenContent::Motion);
        assert_eq!(motion.max_fps, 30);
        assert_eq!(motion.degradation, Degradation::Balanced);
        let ds = s(Quality::DataSaver, ScreenContent::Text);
        assert_eq!(
            (ds.max_height, ds.max_fps, ds.max_bitrate_kbps),
            (720, 10, 800)
        );
        let bal = s(Quality::Balanced, ScreenContent::Text);
        assert_eq!(
            (bal.max_height, bal.max_fps, bal.max_bitrate_kbps),
            (1080, 15, 1500)
        );
        let best = s(Quality::Best, ScreenContent::Text);
        assert_eq!(
            (best.max_height, best.max_fps, best.max_bitrate_kbps),
            (1440, 30, 5000)
        );

        let c = |q| preset(StreamKind::Camera, q, ScreenContent::Text);
        let auto = c(Quality::Auto);
        assert_eq!(
            (auto.max_height, auto.max_fps, auto.max_bitrate_kbps),
            (720, 30, 1500)
        );
        assert_eq!(auto.degradation, Degradation::KeepFramerate);
        assert!(auto.simulcast);
        let ds = c(Quality::DataSaver);
        assert_eq!(
            (ds.max_height, ds.max_fps, ds.max_bitrate_kbps),
            (360, 15, 350)
        );
        assert!(!ds.simulcast);
        let bal = c(Quality::Balanced);
        assert_eq!(
            (bal.max_height, bal.max_fps, bal.max_bitrate_kbps),
            (540, 24, 800)
        );
        let best = c(Quality::Best);
        assert_eq!(
            (best.max_height, best.max_fps, best.max_bitrate_kbps),
            (720, 30, 2500)
        );
        // The camera ignores the screen content choice.
        assert_eq!(
            preset(StreamKind::Camera, Quality::Auto, ScreenContent::Motion),
            auto
        );
        // Every preset is distinct, so detection is unambiguous.
        for kind in [StreamKind::Screen, StreamKind::Camera] {
            for content in ScreenContent::ALL {
                for (i, a) in Quality::PRESETS.iter().enumerate() {
                    for b in &Quality::PRESETS[i + 1..] {
                        assert_ne!(preset(kind, *a, content), preset(kind, *b, content));
                    }
                }
            }
        }
    }

    #[test]
    fn effective_follows_quality_and_content() {
        let mut v = VideoSettings::default();
        assert_eq!(v.screen.quality, Quality::Auto);
        assert_eq!(v.effective(StreamKind::Screen).max_fps, 15);
        v.screen_content = ScreenContent::Motion;
        assert_eq!(v.effective(StreamKind::Screen).max_fps, 30);
        v.set_quality(StreamKind::Camera, Quality::DataSaver);
        assert_eq!(v.effective(StreamKind::Camera).max_height, 360);
        // Custom starts from what was in effect.
        v.set_quality(StreamKind::Camera, Quality::Custom);
        assert_eq!(v.effective(StreamKind::Camera).max_height, 360);
    }

    #[test]
    fn editing_advanced_values_detects_custom() {
        let mut v = VideoSettings::default();
        let mut p = v.effective(StreamKind::Screen);
        p.max_bitrate_kbps = 1234;
        v.set_params(StreamKind::Screen, p.clone());
        assert_eq!(v.screen.quality, Quality::Custom);
        assert_eq!(v.effective(StreamKind::Screen).max_bitrate_kbps, 1234);
        // Back to exactly a preset's values: shown as that preset.
        let bal = preset(StreamKind::Screen, Quality::Balanced, ScreenContent::Text);
        v.set_params(StreamKind::Screen, bal.clone());
        assert_eq!(v.screen.quality, Quality::Balanced);
        assert_eq!(v.effective(StreamKind::Screen), bal);
        // The camera is untouched.
        assert_eq!(v.camera.quality, Quality::Auto);
        // Out-of-range values are clamped before detection.
        p.max_fps = 500;
        p.codecs.clear();
        v.set_params(StreamKind::Screen, p);
        let e = v.effective(StreamKind::Screen);
        assert_eq!(e.max_fps, MAX_FPS);
        assert_eq!(e.codecs, vec![Codec::Vp8]);
    }

    #[test]
    fn reordering_codecs_back_is_not_custom() {
        let enc = [Codec::Vp8, Codec::Vp9, Codec::Av1, Codec::H264];
        let mut v = VideoSettings::default();
        // The settings window stores the whole encodable list after a
        // move: VP8 down, then up again.
        let mut p = v.effective(StreamKind::Camera);
        p.codecs = vec![Codec::Vp9, Codec::Vp8, Codec::Av1, Codec::H264];
        v.set_params_for(StreamKind::Camera, p.clone(), Some(&enc));
        assert_eq!(v.camera.quality, Quality::Custom);
        p.codecs = order_codecs(&[Codec::Vp8], &enc);
        assert_eq!(p.codecs, enc);
        v.set_params_for(StreamKind::Camera, p.clone(), Some(&enc));
        assert_eq!(v.camera.quality, Quality::Auto);
        // Screen preset VP9, VP8 against a factory listing VP8 first.
        let mut s = v.effective(StreamKind::Screen);
        s.codecs = order_codecs(&[Codec::Vp9], &enc);
        v.set_params_for(StreamKind::Screen, s, Some(&enc));
        assert_eq!(v.screen.quality, Quality::Auto);
        // Other values still decide.
        p.max_fps = 29;
        v.set_params_for(StreamKind::Camera, p, Some(&enc));
        assert_eq!(v.camera.quality, Quality::Custom);
    }

    #[test]
    fn reset_keeps_display_choices() {
        let mut v = VideoSettings {
            show_stats_all: true,
            screen_content: ScreenContent::Motion,
            keep_screen_awake: false,
            share_audio: false,
            gpu_encode: false,
            ..VideoSettings::default()
        };
        v.set_quality(StreamKind::Screen, Quality::Best);
        let mut p = v.effective(StreamKind::Camera);
        p.max_bitrate_kbps = 999;
        v.set_params(StreamKind::Camera, p);
        v.reset_quality();
        assert!(v.show_stats_all);
        assert!(!v.keep_screen_awake);
        assert!(!v.share_audio);
        assert!(!v.gpu_encode);
        assert_eq!(v.screen_content, ScreenContent::Motion);
        assert_eq!(v.screen.quality, Quality::Auto);
        assert_eq!(v.camera.quality, Quality::Auto);
        assert_eq!(
            v.camera.custom,
            preset(StreamKind::Camera, Quality::Auto, ScreenContent::Text)
        );
        assert_eq!(v.effective(StreamKind::Screen).max_fps, 30);
    }

    #[test]
    fn missing_custom_values_come_from_the_streams_own_preset() {
        let v: VideoSettings = toml::from_str(
            "[screen]\nquality = \"custom\"\n[camera]\nquality = \"custom\"\n\
             [camera.custom]\nmax_fps = 20\n",
        )
        .unwrap();
        let screen = v.effective(StreamKind::Screen);
        assert_eq!(
            screen,
            preset(StreamKind::Screen, Quality::Auto, ScreenContent::Text)
        );
        assert!(!screen.simulcast);
        let cam = v.effective(StreamKind::Camera);
        assert_eq!(cam.max_fps, 20);
        assert_eq!(cam.max_height, 720);
        assert_eq!(cam.codecs, vec![Codec::Vp8]);
        // A partial screen table keeps the screen's own codecs.
        let v: VideoSettings =
            toml::from_str("[screen]\nquality = \"custom\"\n[screen.custom]\nmax_fps = 5\n")
                .unwrap();
        let screen = v.effective(StreamKind::Screen);
        assert_eq!(screen.max_fps, 5);
        assert_eq!(screen.codecs, vec![Codec::Vp9, Codec::Vp8]);
        // Round trip.
        let back: VideoSettings = toml::from_str(&toml::to_string(&v).unwrap()).unwrap();
        assert_eq!(back, v);
        let empty: VideoSettings = toml::from_str("").unwrap();
        assert_eq!(empty, VideoSettings::default());
    }

    #[test]
    fn republish_only_for_encoder_changes() {
        let a = preset(StreamKind::Screen, Quality::Auto, ScreenContent::Text);
        let mut b = a.clone();
        b.max_height = 720;
        assert!(!a.needs_republish(&b), "size is capped at capture");
        b.max_bitrate_kbps = 900;
        assert!(a.needs_republish(&b));
        let mut c = a.clone();
        c.codecs = vec![Codec::Vp9, Codec::H264];
        assert!(!a.needs_republish(&c), "same first codec");
        c.codecs = vec![Codec::Vp8];
        assert!(a.needs_republish(&c));
    }

    #[test]
    fn codec_choice_respects_what_can_be_encoded() {
        let enc = [Codec::Vp8, Codec::H264];
        assert_eq!(pick_codec(&[Codec::Vp9, Codec::H264], &enc), Codec::H264);
        assert_eq!(pick_codec(&[Codec::Av1], &enc), Codec::Vp8);
        assert_eq!(
            order_codecs(&[Codec::Vp9, Codec::H264], &enc),
            vec![Codec::H264, Codec::Vp8]
        );
        assert_eq!(Codec::from_mime("video/VP9"), Some(Codec::Vp9));
        assert_eq!(Codec::from_name("H264"), Some(Codec::H264));
        assert_eq!(Codec::from_name("x"), None);
    }

    #[test]
    fn size_caps() {
        assert_eq!(capped_size(2880, 1800, 1080), (1728, 1080));
        assert_eq!(capped_size(1280, 720, 1080), (1280, 720));
        assert_eq!(capped_size(1920, 1080, 0), (1920, 1080));
        assert_eq!(capped_size(1921, 1081, 721), (1280, 720));
        assert_eq!(declared_size(720, 1080), (1280, 720));
        assert_eq!(declared_size(0, 1080), (1920, 1080));
    }

    #[test]
    fn degradation_maps_to_webrtc_meaning() {
        use livekit::webrtc::rtp_parameters::DegradationPreference as D;
        assert_eq!(
            Degradation::KeepResolution.to_webrtc(),
            D::MaintainResolution
        );
        assert_eq!(Degradation::KeepFramerate.to_webrtc(), D::MaintainFramerate);
        assert_eq!(Degradation::Balanced.to_webrtc(), D::Balanced);
    }
}
