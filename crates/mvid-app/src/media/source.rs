//! Local video sources: a capture thread feeding a libwebrtc
//! [`NativeVideoSource`], plus a low-rate local preview.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use livekit::rtc_engine::lk_runtime::LkRuntime;
use livekit::webrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use livekit::webrtc::prelude::*;
use livekit::webrtc::video_source::native::NativeVideoSource;
use mvid_proto::StreamKind;

use super::{FrameSink, TileKey};
use crate::settings::{Codec, GpuCodec, MAX_FPS};

/// Live caps on what a source sends: picture height (frames are scaled
/// down to it) and frame rate (capture loops pace themselves by it). Shared
/// with the controller, which changes them when the settings change.
#[derive(Debug)]
pub struct CaptureLimits {
    max_height: AtomicU32,
    max_fps: AtomicU32,
    /// GPU encoding may lower the picture size when short of bitrate (the
    /// "when short of bandwidth" setting is not "keep resolution"; on the
    /// CPU path libwebrtc decides this itself).
    adapt_size: AtomicBool,
    /// The configured bitrate cap (bits/s, saturated); 0 = unknown.
    max_bitrate: AtomicU32,
}

impl CaptureLimits {
    /// `max_height` 0 = no cap.
    pub fn new(max_height: u32, max_fps: u32) -> Arc<Self> {
        Arc::new(Self {
            max_height: AtomicU32::new(max_height),
            max_fps: AtomicU32::new(max_fps.clamp(1, MAX_FPS)),
            adapt_size: AtomicBool::new(false),
            max_bitrate: AtomicU32::new(0),
        })
    }

    pub fn set_adapt_size(&self, yes: bool) {
        self.adapt_size.store(yes, Ordering::Relaxed);
    }

    pub fn set_max_bitrate(&self, bps: u64) {
        self.max_bitrate
            .store(bps.min(u64::from(u32::MAX)) as u32, Ordering::Relaxed);
    }

    pub fn max_bitrate(&self) -> u32 {
        self.max_bitrate.load(Ordering::Relaxed)
    }

    pub fn adapt_size(&self) -> bool {
        self.adapt_size.load(Ordering::Relaxed)
    }

    pub fn set(&self, max_height: u32, max_fps: u32) {
        self.max_height.store(max_height, Ordering::Relaxed);
        self.max_fps
            .store(max_fps.clamp(1, MAX_FPS), Ordering::Relaxed);
    }

    pub fn max_height(&self) -> u32 {
        self.max_height.load(Ordering::Relaxed)
    }

    pub fn max_fps(&self) -> u32 {
        self.max_fps.load(Ordering::Relaxed).clamp(1, MAX_FPS)
    }

    /// Time between captured frames.
    pub fn interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.max_fps()))
    }
}

/// Called once, from the capture thread, when the first frame is pushed.
pub type LiveFn = Arc<dyn Fn() + Send + Sync>;

/// What a capture thread pushes frames into.
#[derive(Clone)]
pub struct FrameOut {
    source: NativeVideoSource,
    preview: Option<Arc<dyn FrameSink>>,
    tile: TileKey,
    preview_interval: Duration,
    last_preview: Arc<parking_lot::Mutex<Option<Instant>>>,
    live: Arc<AtomicBool>,
    on_live: Option<LiveFn>,
    limits: Option<Arc<CaptureLimits>>,
    /// Encode on the GPU and feed `source` (a pre-encoded source) access
    /// units instead of raw frames.
    gpu: Option<GpuEncode>,
    /// GPU encoding's own resolution adaptation ([`next_scale`]).
    adapt: Arc<parking_lot::Mutex<SizeAdapt>>,
}

/// State of GPU encoding's resolution adaptation.
#[derive(Debug)]
struct SizeAdapt {
    /// Fraction of the capped size sent (1.0 = all of it).
    scale: f32,
    changed: Instant,
    /// The capped size before scaling (last [`FrameOut::target_size`]).
    base: (u32, u32),
    /// When the stream started (see [`WARMUP`]).
    started: Instant,
    /// libwebrtc's latest target bitrate (bits/s), 0 before the first.
    target_bps: u32,
}

impl Default for SizeAdapt {
    fn default() -> Self {
        Self {
            scale: 1.0,
            changed: Instant::now(),
            base: (0, 0),
            started: Instant::now(),
            target_bps: 0,
        }
    }
}

/// Smallest fraction of the capped size GPU adaptation goes down to.
const MIN_SCALE: f32 = 0.25;
/// Never adapt below this many lines.
const MIN_ADAPT_HEIGHT: u32 = 360;

/// Frame rate bits per pixel are counted at: beyond it consecutive frames
/// differ so little that more of them cost few extra bits (a 120 fps stream
/// does not need twice the bitrate of a 60 fps one at the same quality).
const BPP_FPS_CAP: u32 = 60;
/// No step down this soon after the stream starts: libwebrtc's bandwidth
/// estimate starts low and ramps up over the first seconds.
const WARMUP: Duration = Duration::from_secs(10);

/// GPU encoding's resolution step (libwebrtc cannot resize pre-encoded
/// frames, so mvid does what it does on the CPU path).
///
/// `bpp` is the target bitrate per pixel per frame at the current size
/// (frame rate capped at [`BPP_FPS_CAP`]); `share` is the target as a share
/// of the configured maximum bitrate. Only a network that holds the target
/// well under the maximum shrinks the picture: at the maximum, the user's
/// own size/rate/bitrate settings are the trade-off, whatever the bpp.
/// Starved: 25 % smaller (at most every 2 s); plenty, or back near the
/// maximum: back up (at most every 6 s). The gap between the thresholds is
/// wider than one step, so it settles.
fn next_scale(scale: f32, bpp: f64, share: f64, codec: GpuCodec, since_change: Duration) -> f32 {
    let (low, high) = match codec {
        GpuCodec::H264 => (0.02, 0.05),
        GpuCodec::Av1 => (0.012, 0.03),
    };
    let short = share < 0.6;
    if short && bpp < low && scale > MIN_SCALE && since_change >= Duration::from_secs(2) {
        (scale * 0.75).max(MIN_SCALE)
    } else if (bpp > high || share >= 0.85) && scale < 1.0 && since_change >= Duration::from_secs(6)
    {
        (scale / 0.75).min(1.0)
    } else {
        scale
    }
}

/// The size GPU encoding sends a `w`x`h` frame at. H.264 crops in the
/// bitstream, so any even size works. AV1 has no such crop: a hardware
/// encoder that rounds the frame up (AMD aligns to 64x16) sends columns the
/// video processor never wrote, which receivers show as a green edge. So AV1
/// sizes are block-aligned: width rounded down to 64, height following the
/// shape, rounded down to 16 (at least one block each, so a source under
/// 64x16 is stretched up).
fn gpu_aligned_size(w: u32, h: u32, codec: GpuCodec) -> (u32, u32) {
    if codec == GpuCodec::H264 {
        return ((w & !1).max(2), (h & !1).max(2));
    }
    let aw = (w / 64 * 64).max(64);
    let shaped = (u64::from(aw) * u64::from(h.max(1)) / u64::from(w.max(1))) as u32;
    let ah = (shaped.min(h) / 16 * 16).max(16);
    (aw, ah)
}

/// Settings of [`FrameOut`]'s GPU encoding.
#[derive(Clone, Copy, Debug)]
pub struct GpuEncode {
    /// Starting bitrate (bits/s) until libwebrtc asks for another.
    pub bitrate_bps: u32,
    /// Wanted codec ([`LocalVideo::start_with`] falls back to H.264 when
    /// the GPU has no encoder for it).
    pub codec: GpuCodec,
}

impl FrameOut {
    /// Create an output for `kind`. Preview frames (if a sink is given) are
    /// delivered at most every `preview_interval`.
    pub fn new(
        source: NativeVideoSource,
        kind: StreamKind,
        preview: Option<Arc<dyn FrameSink>>,
        preview_interval: Duration,
    ) -> Self {
        Self {
            source,
            preview,
            tile: TileKey::local(kind),
            preview_interval,
            last_preview: Arc::new(parking_lot::Mutex::new(None)),
            live: Arc::new(AtomicBool::new(false)),
            on_live: None,
            limits: None,
            gpu: None,
            adapt: Default::default(),
        }
    }

    /// Whether frames are encoded here (pre-encoded source).
    pub fn is_pre_encoded(&self) -> bool {
        self.gpu.is_some()
    }

    /// Apply `limits` to pushed frames (size) and report their rate.
    pub fn with_limits(mut self, limits: Arc<CaptureLimits>) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Frame interval of the limits, or `default_fps` without limits.
    pub fn interval(&self, default_fps: u32) -> Duration {
        match &self.limits {
            Some(l) => l.interval(),
            None => Duration::from_secs_f64(1.0 / f64::from(default_fps.clamp(1, MAX_FPS))),
        }
    }

    /// Call `f` once when the first frame is pushed.
    pub fn with_on_live(mut self, f: LiveFn) -> Self {
        self.on_live = Some(f);
        self
    }

    /// Whether at least one frame was pushed.
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    /// Push one I420 frame to the encoder (and maybe the preview).
    pub fn push(&self, mut buffer: I420Buffer) {
        if self.limits.is_some() {
            let (w, h) = (buffer.width(), buffer.height());
            // Height cap, and GPU encoding's own adaptation.
            let (nw, nh) = self.target_size(w, h);
            if (nw, nh) != (w, h) && nw > 0 && nh > 0 {
                buffer = buffer.scale(nw as i32, nh as i32);
            }
        }
        if let Some(p) = &self.preview
            && p.wants_preview(self.tile)
        {
            let now = Instant::now();
            let mut last = self.last_preview.lock();
            if last.is_none_or(|t| now.duration_since(t) >= self.preview_interval) {
                *last = Some(now);
                drop(last);
                p.on_frame(self.tile, &buffer);
            }
        }
        if let Some(g) = self.gpu {
            self.push_encoded(g, &buffer);
        } else {
            // timestamp_us = 0: libwebrtc stamps the frame with the capture time.
            let frame = VideoFrame::new(VideoRotation::VideoRotation0, buffer);
            self.source.capture_frame(&frame);
        }
        self.mark_live();
    }

    /// First frame out: report the source live (once).
    fn mark_live(&self) {
        if !self.live.swap(true, Ordering::SeqCst)
            && let Some(f) = &self.on_live
        {
            f();
        }
    }

    // ---- For capture paths that encode themselves (GPU pipeline). ----

    /// The size a `w`x`h` capture is sent at: height cap, then GPU
    /// encoding's adaptation and alignment ([`gpu_aligned_size`]; for AV1
    /// that can floor 360 lines to 352), else even sizes.
    pub fn target_size(&self, w: u32, h: u32) -> (u32, u32) {
        let (nw, nh) = match &self.limits {
            Some(l) => crate::settings::capped_size(w, h, l.max_height()),
            None => (w, h),
        };
        let mut a = self.adapt.lock();
        a.base = (nw, nh);
        let (nw, nh) = if self.gpu.is_some() && self.limits.as_ref().is_some_and(|l| l.adapt_size())
        {
            let min_scale = (MIN_ADAPT_HEIGHT as f32 / nh.max(1) as f32).min(1.0);
            let s = a.scale.max(min_scale);
            ((nw as f32 * s) as u32, (nh as f32 * s) as u32)
        } else {
            (nw, nh)
        };
        match self.gpu {
            Some(g) => gpu_aligned_size(nw, nh, g.codec),
            None => ((nw & !1).max(2), (nh & !1).max(2)),
        }
    }

    /// Starting bitrate of GPU encoding (bits/s).
    pub fn gpu_start_bitrate(&self) -> u32 {
        self.gpu.map_or(2_500_000, |g| g.bitrate_bps)
    }

    /// Whether a viewer asked for a keyframe since the last call.
    pub fn take_keyframe_request(&self) -> bool {
        self.source.take_keyframe_request()
    }

    /// The bitrate libwebrtc wants now (bits/s), if it changed.
    /// Also steps GPU encoding's resolution adaptation ([`next_scale`]),
    /// on every call (a steady bitrate still lets the picture grow back).
    pub fn take_target_bitrate(&self) -> Option<u32> {
        let new = self
            .source
            .take_rate_control_request()
            .filter(|r| r.target_bitrate_bps > 0)
            .map(|r| r.target_bitrate_bps.min(u64::from(u32::MAX)) as u32);
        let (Some(g), Some(l)) = (self.gpu, &self.limits) else {
            return new;
        };
        let mut a = self.adapt.lock();
        if let Some(bps) = new {
            a.target_bps = bps;
        }
        if !l.adapt_size() {
            // "Keep resolution" (possibly just switched to): full size.
            a.scale = 1.0;
            return new;
        }
        let (bw, bh) = a.base;
        let bps = a.target_bps;
        if bw == 0 || bh == 0 || bps == 0 {
            return new;
        }
        let pixels = f64::from(bw) * f64::from(bh) * f64::from(a.scale).powi(2);
        let fps = l.max_fps().min(BPP_FPS_CAP);
        let bpp = f64::from(bps) / (pixels * f64::from(fps));
        let max = l.max_bitrate();
        let share = if max > 0 {
            f64::from(bps) / f64::from(max)
        } else {
            1.0
        };
        let next = next_scale(a.scale, bpp, share, g.codec, a.changed.elapsed());
        let warming_up = a.started.elapsed() < WARMUP;
        if next != a.scale && !(next < a.scale && warming_up) {
            tracing::info!(
                from = a.scale,
                to = next,
                kbps = bps / 1000,
                max_kbps = max / 1000,
                bpp = format!("{bpp:.3}"),
                "GPU encoding: picture size adapted to the bitrate"
            );
            a.scale = next;
            a.changed = Instant::now();
        }
        new
    }

    /// The codec GPU encoding uses (`None`: libwebrtc encodes).
    pub fn gpu_codec(&self) -> Option<GpuCodec> {
        self.gpu.map(|g| g.codec)
    }

    /// Send one encoded access unit (H.264 Annex-B or AV1 OBUs, the GPU
    /// codec) to the pre-encoded source.
    ///
    /// `timestamp_us`: the frame's capture time on any steady µs clock
    /// (libwebrtc aligns it to its own), so viewers play frames at the pace
    /// they were captured even when the encoder hands them out unevenly.
    pub fn send_access_unit(
        &self,
        data: &[u8],
        keyframe: bool,
        width: u32,
        height: u32,
        timestamp_us: i64,
    ) {
        use livekit::webrtc::video_frame::{
            EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame,
        };
        let frame = EncodedVideoFrame {
            codec: match self.gpu_codec() {
                Some(GpuCodec::Av1) => EncodedVideoCodec::AV1,
                _ => EncodedVideoCodec::H264,
            },
            payload: data,
            // 0 would mean "now" (the time it left the encoder).
            timestamp_us: timestamp_us.max(1),
            frame_type: if keyframe {
                EncodedFrameType::Key
            } else {
                EncodedFrameType::Delta
            },
            resolution: VideoResolution { width, height },
            frame_metadata: None,
        };
        self.source.capture_encoded_frame(&frame);
        self.mark_live();
    }

    /// Whether the preview wants a picture now ([`FrameOut::preview_nv12`]).
    pub fn preview_due(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|p| p.wants_preview(self.tile))
            && self
                .last_preview
                .lock()
                .is_none_or(|t| t.elapsed() >= self.preview_interval)
    }

    /// Show an NV12 picture (separate Y and interleaved UV planes) in the
    /// local preview.
    pub fn preview_nv12(
        &self,
        w: u32,
        h: u32,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
    ) {
        let Some(p) = &self.preview else { return };
        *self.last_preview.lock() = Some(Instant::now());
        let mut buf = I420Buffer::new(w, h);
        let (sy, su, sv) = buf.strides();
        let (sy, su, sv) = (sy as usize, su as usize, sv as usize);
        let (dy, du, dv) = buf.data_mut();
        let (w, h) = (w as usize, h as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        for r in 0..h {
            if let (Some(src), Some(dst)) = (
                y.get(r * y_stride..r * y_stride + w),
                dy.get_mut(r * sy..r * sy + w),
            ) {
                dst.copy_from_slice(src);
            }
        }
        for r in 0..ch {
            let Some(src) = uv.get(r * uv_stride..r * uv_stride + cw * 2) else {
                break;
            };
            for (i, px) in src.as_chunks::<2>().0.iter().enumerate() {
                if let Some(d) = du.get_mut(r * su + i) {
                    *d = px[0];
                }
                if let Some(d) = dv.get_mut(r * sv + i) {
                    *d = px[1];
                }
            }
        }
        p.on_frame(self.tile, &buf);
    }

    /// Encode `buffer` on the GPU (encoder kept per capture thread) and
    /// hand the access units to the pre-encoded source.
    #[cfg(target_os = "windows")]
    fn push_encoded(&self, g: GpuEncode, buffer: &I420Buffer) {
        use super::hw_encoder_win::{HwEncoder, I420Planes};

        struct State {
            enc: Option<HwEncoder>,
            failed: bool,
            bitrate: u32,
            epoch: Instant,
        }
        thread_local! {
            static STATE: std::cell::RefCell<Option<State>> = const { std::cell::RefCell::new(None) };
        }
        STATE.with(|cell| {
            let mut cell = cell.borrow_mut();
            let st = cell.get_or_insert_with(|| State {
                enc: None,
                failed: false,
                bitrate: g.bitrate_bps,
                epoch: Instant::now(),
            });
            let (w, h) = (buffer.width(), buffer.height());
            if let Some(bps) = self.take_target_bitrate() {
                st.bitrate = bps;
                if let Some(e) = st.enc.as_mut() {
                    e.set_bitrate(st.bitrate);
                }
            }
            if st.enc.as_ref().is_none_or(|e| e.size() != (w, h)) && !st.failed {
                // New or resized picture: a fresh encoder (starts with a
                // keyframe).
                st.enc = None;
                let fps = self.limits.as_ref().map_or(30, |l| l.max_fps());
                match HwEncoder::open(g.codec, w, h, fps, st.bitrate) {
                    Ok(e) => st.enc = Some(e),
                    Err(e) => {
                        tracing::error!(error = %e, w, h, "GPU encoder failed to open");
                        st.failed = true;
                    }
                }
            }
            let Some(enc) = st.enc.as_mut() else { return };
            if self.source.take_keyframe_request() {
                enc.request_keyframe();
            }
            let (sy, su, sv) = buffer.strides();
            let (y, u, v) = buffer.data();
            let planes = I420Planes {
                y,
                u,
                v,
                stride_y: sy as usize,
                stride_u: su as usize,
                stride_v: sv as usize,
            };
            let ts = st.epoch.elapsed().as_micros() as i64;
            match enc.encode(&planes, ts) {
                Ok(units) => {
                    for au in units {
                        self.send_access_unit(
                            &au.data,
                            au.keyframe,
                            au.width,
                            au.height,
                            au.timestamp_us,
                        );
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "GPU encoder stopped");
                    st.enc = None;
                    st.failed = true;
                }
            }
        });
    }

    #[cfg(not(target_os = "windows"))]
    fn push_encoded(&self, _g: GpuEncode, _buffer: &I420Buffer) {}

    /// Remove the preview tile (source stopped).
    pub fn end_preview(&self) {
        if let Some(p) = &self.preview {
            p.on_end(self.tile);
        }
    }
}

/// Options of [`LocalVideo::start_with`].
pub struct SourceOptions<'a> {
    pub kind: StreamKind,
    pub label: &'a str,
    /// Declared to libwebrtc; LiveKit sizes SFU layers from it.
    pub resolution: VideoResolution,
    /// libwebrtc's screencast content type (text-friendly encoding, keeps
    /// resolution by default). Fixed for the life of the source.
    pub is_screencast: bool,
    pub limits: Option<Arc<CaptureLimits>>,
    /// Try to encode on the GPU (Windows hardware H.264); `None` = never.
    /// Used only if a hardware encoder opens; otherwise libwebrtc encodes.
    pub gpu_encode: Option<GpuEncode>,
}

/// Error reporting from a capture thread.
pub type ErrorFn = Arc<dyn Fn(String) + Send + Sync>;

/// A running local source: its libwebrtc source/track and capture thread.
pub struct LocalVideo {
    kind: StreamKind,
    source: NativeVideoSource,
    track: RtcVideoTrack,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    out: FrameOut,
    label: String,
}

impl LocalVideo {
    /// Start a source. `run` is executed on a dedicated thread and must
    /// return soon after `stop` becomes true. Must be called from within a
    /// tokio runtime (libwebrtc's source spawns a keepalive task).
    pub fn start<F>(
        kind: StreamKind,
        label: &str,
        resolution: VideoResolution,
        preview: Option<Arc<dyn FrameSink>>,
        run: F,
    ) -> std::io::Result<Self>
    where
        F: FnOnce(FrameOut, Arc<AtomicBool>) + Send + 'static,
    {
        Self::start_with_live(kind, label, resolution, preview, None, run)
    }

    /// Like [`LocalVideo::start`]; `on_live` is called (from the capture
    /// thread) when the source produces its first frame. Sources such as the
    /// macOS screen picker or a camera permission prompt may take long, or
    /// never get there, so announce the stream only from that point on.
    pub fn start_with_live<F>(
        kind: StreamKind,
        label: &str,
        resolution: VideoResolution,
        preview: Option<Arc<dyn FrameSink>>,
        on_live: Option<LiveFn>,
        run: F,
    ) -> std::io::Result<Self>
    where
        F: FnOnce(FrameOut, Arc<AtomicBool>) + Send + 'static,
    {
        Self::start_with(
            SourceOptions {
                kind,
                label,
                resolution,
                is_screencast: kind == StreamKind::Screen,
                limits: None,
                gpu_encode: None,
            },
            preview,
            on_live,
            run,
        )
    }

    /// Like [`LocalVideo::start_with_live`], with all options.
    pub fn start_with<F>(
        opts: SourceOptions<'_>,
        preview: Option<Arc<dyn FrameSink>>,
        on_live: Option<LiveFn>,
        run: F,
    ) -> std::io::Result<Self>
    where
        F: FnOnce(FrameOut, Arc<AtomicBool>) + Send + 'static,
    {
        let SourceOptions {
            kind,
            label,
            resolution,
            is_screencast,
            limits,
            gpu_encode,
        } = opts;
        // The wanted codec, else H.264, else libwebrtc encodes.
        let gpu = gpu_encode.and_then(|g| {
            [g.codec, GpuCodec::H264]
                .into_iter()
                .find(|&c| gpu_encoder_works(c))
                .map(|codec| GpuEncode { codec, ..g })
        });
        let source = if gpu.is_some() {
            // Screen content: WebRTC then keeps probing the bandwidth while
            // the picture is static (otherwise the estimate stays at what a
            // still screen needs and busy moments come out blurry).
            if kind == StreamKind::Screen {
                NativeVideoSource::new_encoded_screencast(resolution)
            } else {
                NativeVideoSource::new_encoded(resolution)
            }
        } else {
            NativeVideoSource::new(resolution, is_screencast)
        };
        let factory = LkRuntime::instance();
        let track = factory
            .pc_factory()
            .create_video_track(&format!("mvid-{}", kind.as_str()), source.clone());
        let mut out = FrameOut::new(source.clone(), kind, preview, Duration::from_millis(100));
        if let Some(f) = on_live {
            out = out.with_on_live(f);
        }
        if let Some(l) = limits {
            out = out.with_limits(l);
        }
        out.gpu = gpu;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let out = out.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name(format!("mvid-{}-capture", kind.as_str()))
                .spawn(move || run(out, stop))?
        };
        tracing::info!(
            kind = kind.as_str(),
            label,
            gpu_encode = gpu.is_some(),
            "local source started"
        );
        Ok(Self {
            kind,
            source,
            track,
            stop,
            thread: Some(thread),
            out,
            label: label.to_string(),
        })
    }

    pub fn kind(&self) -> StreamKind {
        self.kind
    }

    /// Human-readable description (e.g. "Test pattern").
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The libwebrtc source (for publishing to a LiveKit room).
    pub fn source(&self) -> NativeVideoSource {
        self.source.clone()
    }

    /// Track for raw P2P peer connections.
    pub fn track(&self) -> RtcVideoTrack {
        self.track.clone()
    }

    /// Whether frames are encoded by mvid (on the GPU): senders must use
    /// libwebrtc's pass-through encoder and negotiate
    /// [`LocalVideo::pre_encoded_codec`].
    pub fn is_pre_encoded(&self) -> bool {
        self.out.is_pre_encoded()
    }

    /// The codec of mvid's own encoding, if it encodes.
    pub fn pre_encoded_codec(&self) -> Option<Codec> {
        self.out.gpu_codec().map(GpuCodec::codec)
    }

    /// Whether the source has produced a frame.
    pub fn is_live(&self) -> bool {
        self.out.is_live()
    }

    /// Whether the capture thread has exited (e.g. capture failed).
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Stop the capture thread and wait for it.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take()
            && t.join().is_err()
        {
            tracing::error!(kind = self.kind.as_str(), "capture thread panicked");
        }
        self.out.end_preview();
    }
}

impl Drop for LocalVideo {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Whether a GPU encoder for `codec` opens on this machine (checked once per
/// codec: a short test encoder is opened and closed). `MVID_GPU_ENCODE=0`
/// turns GPU encoding off.
fn gpu_encoder_works(codec: GpuCodec) -> bool {
    #[cfg(target_os = "windows")]
    {
        static WORKS: [std::sync::OnceLock<bool>; 2] =
            [std::sync::OnceLock::new(), std::sync::OnceLock::new()];
        let slot = match codec {
            GpuCodec::H264 => 0,
            GpuCodec::Av1 => 1,
        };
        *WORKS[slot].get_or_init(|| {
            if std::env::var("MVID_GPU_ENCODE").is_ok_and(|v| v == "0") {
                return false;
            }
            // On its own thread: COM/Media Foundation must not touch the
            // caller's (tokio) thread state.
            std::thread::spawn(move || {
                match super::hw_encoder_win::HwEncoder::open(codec, 640, 360, 30, 1_000_000) {
                    Ok(e) => {
                        tracing::info!(encoder = %e.name, ?codec, "GPU encoding available");
                        true
                    }
                    Err(e) => {
                        tracing::info!(error = %e, ?codec, "no GPU encoder for this codec");
                        false
                    }
                }
            })
            .join()
            .unwrap_or(false)
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = codec;
        false
    }
}

/// Sleep in small steps until `deadline` or until `stop` is set. Returns
/// false if stopped.
pub fn sleep_until(deadline: Instant, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn gpu_sizes_are_block_aligned() {
        let sizes = [
            (1920, 1080),
            (1440, 810),
            (1080, 608),
            (1598, 668),
            (2560, 1440),
            (3440, 1440),
            (1366, 768),
            (1000, 1600),
        ];
        for (w, h) in sizes {
            let (aw, ah) = gpu_aligned_size(w, h, GpuCodec::Av1);
            assert!(aw % 64 == 0 && ah % 16 == 0, "{w}x{h} -> {aw}x{ah}");
            assert!(aw <= w && ah <= h, "{w}x{h} -> {aw}x{ah}");
            let shape = (f64::from(aw) / f64::from(ah)) / (f64::from(w) / f64::from(h));
            assert!((shape - 1.0).abs() < 0.05, "{w}x{h} -> {aw}x{ah}");
            assert_eq!(gpu_aligned_size(w, h, GpuCodec::H264), (w & !1, h & !1));
        }
        assert_eq!(gpu_aligned_size(1920, 1080, GpuCodec::Av1), (1920, 1072));
        assert_eq!(gpu_aligned_size(2, 2, GpuCodec::Av1), (64, 16));
        assert_eq!(gpu_aligned_size(1367, 769, GpuCodec::H264), (1366, 768));
    }

    use super::*;

    #[test]
    fn gpu_size_adaptation_steps_with_hysteresis() {
        let long = Duration::from_secs(10);
        let h = GpuCodec::H264;
        // Network-limited and starved: 25 % smaller, not below the floor.
        assert_eq!(next_scale(1.0, 0.01, 0.3, h, long), 0.75);
        assert_eq!(next_scale(0.3, 0.01, 0.3, h, long), MIN_SCALE);
        // At (or near) the configured maximum the settings decide: no
        // shrinking however few bits per pixel that is.
        assert_eq!(next_scale(1.0, 0.005, 1.0, h, long), 1.0);
        assert_eq!(next_scale(1.0, 0.005, 0.7, h, long), 1.0);
        // ... and a shrunk picture grows back once the bitrate recovers.
        assert_eq!(next_scale(0.5, 0.005, 0.9, h, long), 0.6666667);
        // Too soon after a change: wait.
        assert_eq!(next_scale(1.0, 0.01, 0.3, h, Duration::from_secs(1)), 1.0);
        assert_eq!(next_scale(0.75, 0.5, 0.3, h, Duration::from_secs(3)), 0.75);
        // Plenty: back up, never above full size.
        assert_eq!(next_scale(0.75, 0.5, 0.3, h, long), 1.0);
        assert_eq!(next_scale(1.0, 0.5, 0.3, h, long), 1.0);
        // In between: stay (AV1 needs fewer bits).
        assert_eq!(next_scale(0.75, 0.03, 0.3, h, long), 0.75);
        assert_eq!(next_scale(0.75, 0.02, 0.3, GpuCodec::Av1, long), 0.75);
        // One step up lowers bpp by 0.75^2: just over the high threshold
        // stays above the low one (no ping-pong).
        let up = 0.75 * 0.75;
        assert_eq!(next_scale(0.75, 0.0501 * up, 0.3, h, long), 0.75);
        assert_eq!(
            next_scale(0.75, 0.0301 * up, 0.3, GpuCodec::Av1, long),
            0.75
        );
    }

    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Sizes(parking_lot::Mutex<Vec<(u32, u32)>>);
    impl FrameSink for Sizes {
        fn on_frame(&self, _tile: TileKey, b: &dyn VideoBuffer) {
            self.0.lock().push((b.width(), b.height()));
        }
        fn on_end(&self, _tile: TileKey) {}
    }

    /// Frames above the height cap are scaled down (aspect kept); the cap
    /// and rate can change while the source runs.
    #[tokio::test]
    async fn limits_scale_frames_live() {
        let src = NativeVideoSource::new(
            VideoResolution {
                width: 64,
                height: 36,
            },
            false,
        );
        let sink = Arc::new(Sizes::default());
        let limits = CaptureLimits::new(360, 15);
        let out = FrameOut::new(src, StreamKind::Camera, Some(sink.clone()), Duration::ZERO)
            .with_limits(limits.clone());
        assert_eq!(out.interval(30), Duration::from_secs_f64(1.0 / 15.0));
        out.push(I420Buffer::new(1280, 720));
        limits.set(0, 60);
        out.push(I420Buffer::new(1280, 720));
        limits.set(1080, 0);
        out.push(I420Buffer::new(640, 360));
        assert_eq!(limits.max_fps(), 1);
        assert_eq!(*sink.0.lock(), vec![(640, 360), (1280, 720), (640, 360)]);
        let plain = FrameOut::new(
            NativeVideoSource::new(
                VideoResolution {
                    width: 4,
                    height: 4,
                },
                false,
            ),
            StreamKind::Camera,
            None,
            Duration::ZERO,
        );
        assert_eq!(plain.interval(10), Duration::from_millis(100));
    }

    /// `on_live` fires once, only after the first frame (not when the
    /// capture thread starts, e.g. while a system picker is still open).
    #[tokio::test]
    async fn live_only_after_first_frame() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let v = LocalVideo::start_with_live(
            StreamKind::Screen,
            "t",
            VideoResolution {
                width: 16,
                height: 16,
            },
            None,
            Some(Arc::new(move || {
                c2.fetch_add(1, Ordering::SeqCst);
            })),
            move |out, stop| {
                // "Picker open": wait until told to produce frames.
                if go_rx.recv().is_err() {
                    return;
                }
                for _ in 0..3 {
                    out.push(I420Buffer::new(16, 16));
                }
                while !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!v.is_live());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        go_tx.send(()).unwrap();
        let t0 = Instant::now();
        while !v.is_live() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(20));
        assert!(v.is_live());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(v);
    }
}
