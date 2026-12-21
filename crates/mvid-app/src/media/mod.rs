//! Video plumbing shared by P2P and SFU: frame sinks for rendering, local
//! capture sources (test pattern, screen, camera) and pixel conversions.
//!
//! Byte order note: libyuv names formats by 32-bit word order on little-endian
//! machines, so libyuv `ABGR` is `R,G,B,A` in memory (what egui wants) and
//! libyuv `ARGB` is `B,G,R,A` in memory (what desktop capture produces).

pub mod audio;
pub mod audio_capture;
pub mod audio_playback;
pub mod capture_source;
#[cfg(target_os = "windows")]
mod capture_sources_win;
pub mod pixels;
pub mod relay;
pub mod source;
pub mod test_pattern;

#[cfg(target_os = "windows")]
mod gpu_screen_win;
#[cfg(target_os = "windows")]
mod hw_encoder_win;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod screen;
#[cfg(target_os = "windows")]
mod screen_wgc;

#[cfg(feature = "camera")]
pub mod camera;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::webrtc::native::yuv_helper;
use livekit::webrtc::prelude::*;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use mvid_proto::StreamKind;
use parking_lot::{Mutex, RwLock};
use tokio::sync::watch;

pub use pixels::{Color32, ColorImage};

/// Whose stream a tile shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Owner {
    /// Our own local preview.
    Local,
    /// A Mumble session.
    Remote(u32),
}

/// One video tile: owner plus stream kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub owner: Owner,
    pub kind: StreamKind,
}

impl Ord for TileKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let k = |t: &TileKey| (t.owner, t.kind == StreamKind::Camera);
        k(self).cmp(&k(other))
    }
}

impl PartialOrd for TileKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl TileKey {
    pub fn remote(session: u32, kind: StreamKind) -> Self {
        Self {
            owner: Owner::Remote(session),
            kind,
        }
    }

    pub fn local(kind: StreamKind) -> Self {
        Self {
            owner: Owner::Local,
            kind,
        }
    }
}

/// Receives decoded video frames for a tile.
pub trait FrameSink: Send + Sync + 'static {
    /// A new frame for `tile`.
    fn on_frame(&self, tile: TileKey, buffer: &dyn VideoBuffer);
    /// The stream for `tile` ended.
    fn on_end(&self, tile: TileKey);
    /// Whether anybody looks at `tile`. A stream nobody looks at can be
    /// paused at its source (see [`FrameStore::set_pause_hidden`]).
    fn wants(&self, _tile: TileKey) -> bool {
        true
    }
    /// Whether a local preview frame of `tile` would be shown now (the UI
    /// hides your own preview while mvid is in the background). Capture
    /// paths skip preparing preview frames when not.
    fn wants_preview(&self, _tile: TileKey) -> bool {
        true
    }
    /// Changes whenever the answer of [`FrameSink::wants`] may have changed;
    /// `None` when it never does.
    fn demand_changes(&self) -> Option<watch::Receiver<()>> {
        None
    }
    /// Something the UI shows changed (a new view model, the controller
    /// stopped): repaint. The controller calls this after every change;
    /// sinks without a window ignore it.
    fn wake(&self) {}
    /// Tiles that currently have a picture, sorted (for "statistics on all
    /// tiles" and the headless frame log). Empty when the sink does not
    /// keep track.
    fn tiles(&self) -> Vec<TileKey> {
        Vec::new()
    }
    /// The [`FrameStore`] behind this sink, if it is one: the companion
    /// app's window and tests read converted frames from it (`get` on a
    /// `dyn FrameSink`).
    fn frame_store(&self) -> Option<&FrameStore> {
        None
    }
}

impl dyn FrameSink {
    /// Snapshot of the frame of `tile`, when this sink is a [`FrameStore`]
    /// (see [`FrameStore::get`]); `None` for other sinks.
    pub fn get(&self, tile: TileKey) -> Option<RgbaFrame> {
        self.frame_store()?.get(tile)
    }
}

/// Callback used to wake the UI after new frames arrive.
pub type Notifier = Arc<dyn Fn() + Send + Sync>;

/// A frame converted for display: tightly packed RGBA (row stride =
/// width * 4) held as an egui image.
///
/// Decoded video is opaque, so libyuv's `R,G,B,255` bytes are exactly the
/// premultiplied [`Color32`] egui stores: the converter writes straight into
/// the image's pixel buffer (no per-pixel work in Rust), and the UI hands the
/// shared image to its texture as is (`ImageData::Color(Arc<ColorImage>)`,
/// no copy).
///
/// Cloning is cheap: the pixels are shared (`Arc`), so readers can take a
/// snapshot under the store lock and do the expensive work after releasing it.
///
/// When the store hands out YUV ([`FrameStore::set_yuv_output`]), the latest
/// pixels are in [`RgbaFrame::yuv`] instead and `image` is empty: the UI then
/// converts to RGB on the GPU.
#[derive(Clone, Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub image: Arc<ColorImage>,
    /// The pixels as I420 planes, when the store produces YUV.
    pub yuv: Option<Arc<YuvImage>>,
    /// Size of the last decoded frame received for this tile (before any
    /// scaling; set even when the frame was not converted).
    pub source_width: u32,
    pub source_height: u32,
    /// Increases with every update of this tile. Taken from one counter for
    /// the whole store, so a tile that ends and starts again never reuses a
    /// value: a reader that remembers the seq it showed of the old tile
    /// still sees every frame of the new one as newer. 0 = no pixels yet.
    pub seq: u64,
    /// Total frames received for this tile (including skipped conversions).
    pub received: u64,
}

impl RgbaFrame {
    /// The pixels as `R,G,B,A` bytes.
    pub fn bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.image.pixels)
    }
}

/// A frame as tightly packed I420 planes (row stride = plane width), for
/// YUV -> RGB conversion on the GPU. Uploading this is 1.5 bytes per pixel
/// instead of 4, and the CPU does no per-pixel colour conversion at all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct YuvImage {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl YuvImage {
    /// Size of the U and V planes.
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }

    /// Copy `buffer` (scaled to `w`x`h` if needed) into these planes,
    /// reusing their allocations.
    fn fill(&mut self, buffer: &dyn VideoBuffer, w: u32, h: u32) {
        let scaled;
        let converted;
        let src: &I420Buffer = if buffer.width() == w && buffer.height() == h {
            match buffer.as_i420() {
                Some(b) => b,
                None => {
                    converted = buffer.to_i420();
                    &converted
                }
            }
        } else {
            let mut i420 = buffer.to_i420();
            scaled = i420.scale(w as i32, h as i32);
            &scaled
        };
        self.width = w;
        self.height = h;
        let (cw, ch) = self.chroma_size();
        let (sy, su, sv) = src.strides();
        let (y, u, v) = src.data();
        copy_plane(y, sy, w, h, &mut self.y);
        copy_plane(u, su, cw, ch, &mut self.u);
        copy_plane(v, sv, cw, ch, &mut self.v);
    }
}

/// Copy a `w`x`h` plane with row stride `stride` into `out`, tightly packed.
fn copy_plane(src: &[u8], stride: u32, w: u32, h: u32, out: &mut Vec<u8>) {
    let (w, h, stride) = (w as usize, h as usize, stride as usize);
    out.clear();
    if stride == w {
        out.extend_from_slice(&src[..w * h]);
        return;
    }
    out.reserve(w * h);
    for row in src.chunks(stride).take(h) {
        out.extend_from_slice(&row[..w]);
    }
}

/// Recycled pixel buffers of one tile.
enum Spare {
    Rgba(Vec<Color32>),
    Yuv(YuvImage),
}

struct TileSlot {
    frame: RgbaFrame,
    last_convert: Option<Instant>,
    /// Recycled pixel buffers for the next conversion (double buffering).
    spare_rgba: Vec<Color32>,
    spare_yuv: YuvImage,
}

/// Which tiles somebody looks at, and how big they are drawn.
#[derive(Debug)]
enum Demand {
    /// Nobody said: convert every tile (at up to `max_width`). Controllers
    /// without a window that still read pixels, and tests.
    All,
    /// Convert only these tiles, each sized for a box of `[w, h]` physical
    /// pixels. Empty: nothing is visible (window minimized or covered,
    /// headless), so no frame is converted at all.
    Only(HashMap<TileKey, [u32; 2]>),
}

/// Latest RGBA frame per tile, shared between media threads and the UI.
///
/// Conversion to RGBA is throttled per tile to `max_fps` to keep CPU use in
/// check for high-rate streams; every frame still counts in `received`.
/// Once the UI says what it shows ([`FrameStore::set_visible_tiles`]), only
/// visible tiles are converted, scaled down to about the size they are
/// drawn at.
///
/// The lock is only held for bookkeeping: pixel conversion (decoder threads)
/// and texture building (UI thread) happen outside it, so neither blocks the
/// other for the duration of a full-frame copy.
pub struct FrameStore {
    tiles: Mutex<HashMap<TileKey, TileSlot>>,
    demand: Mutex<Demand>,
    notifier: RwLock<Option<Notifier>>,
    min_interval: Duration,
    max_width: u32,
    /// Last `seq` handed out (store-wide, see [`RgbaFrame::seq`]).
    last_seq: AtomicU64,
    /// Hand visible tiles out as YUV planes instead of RGBA.
    yuv_output: AtomicBool,
    /// Report tiles nobody looks at as unwanted ([`FrameSink::wants`]).
    pause_hidden: AtomicBool,
    /// Bumped when [`FrameSink::wants`] may answer differently.
    demand_tx: watch::Sender<()>,
    /// Whether a remote tile is on screen ([`FrameStore::remote_shown`]).
    remote_shown: watch::Sender<bool>,
}

impl FrameStore {
    /// `max_fps` caps conversions per tile, `max_width` downscales very large
    /// frames (keeps textures small; aspect ratio preserved).
    pub fn new(max_fps: u32, max_width: u32) -> Self {
        Self {
            tiles: Mutex::new(HashMap::new()),
            demand: Mutex::new(Demand::All),
            notifier: RwLock::new(None),
            min_interval: Duration::from_secs_f64(1.0 / f64::from(max_fps.max(1))),
            max_width: max_width.max(16),
            last_seq: AtomicU64::new(0),
            yuv_output: AtomicBool::new(false),
            pause_hidden: AtomicBool::new(false),
            demand_tx: watch::Sender::new(()),
            remote_shown: watch::Sender::new(false),
        }
    }

    /// Say that streams of tiles nobody looks at (window minimized or
    /// covered, tile not drawn) may be paused at their source: decoding and
    /// receiving them is most of what watching costs. Only for a UI that
    /// says what it shows ([`FrameStore::set_visible_tiles`]); a tile that
    /// has not delivered a frame yet is always wanted, so it can show up.
    pub fn set_pause_hidden(&self, on: bool) {
        self.pause_hidden.store(on, Ordering::Relaxed);
        self.demand_tx.send_replace(());
    }

    /// Hand the frames of visible tiles out as I420 planes
    /// ([`RgbaFrame::yuv`]) instead of converting them to RGBA, for a UI that
    /// converts on the GPU. Only applies once the UI has said what it shows
    /// ([`FrameStore::set_visible_tiles`]); readers without a window keep
    /// getting RGBA.
    pub fn set_yuv_output(&self, on: bool) {
        self.yuv_output.store(on, Ordering::Relaxed);
    }

    /// Install the UI wake-up callback.
    pub fn set_notifier(&self, n: Notifier) {
        *self.notifier.write() = Some(n);
    }

    /// Say which tiles are on screen, each with the box (physical pixels) it
    /// is drawn in. Frames of other tiles are only counted, not converted;
    /// an empty map (window hidden, no window) stops all conversion.
    pub fn set_visible_tiles(&self, tiles: HashMap<TileKey, [u32; 2]>) {
        let remote = tiles.keys().any(|t| matches!(t.owner, Owner::Remote(_)));
        // Only wakes subscribers when it flips, not per frame.
        self.remote_shown
            .send_if_modified(|v| std::mem::replace(v, remote) != remote);
        let mut d = self.demand.lock();
        let changed_set = !matches!(&*d, Demand::Only(m)
            if m.len() == tiles.len() && m.keys().all(|k| tiles.contains_key(k)));
        if !matches!(&*d, Demand::Only(m) if *m == tiles) {
            *d = Demand::Only(tiles);
        }
        drop(d);
        if changed_set {
            self.demand_tx.send_replace(());
        }
    }

    /// Whether somebody else's video is on screen right now (the UI's
    /// visible tiles include a remote one); our own preview does not count.
    /// Changes only when that flips (keeps the screen awake, see
    /// [`crate::keep_awake`]).
    pub fn remote_shown(&self) -> watch::Receiver<bool> {
        self.remote_shown.subscribe()
    }

    /// Frames received so far (store-wide counter; diagnostics).
    pub fn seq(&self) -> u64 {
        self.last_seq.load(Ordering::Relaxed)
    }

    /// Wake the UI (e.g. after a view-model change).
    pub fn wake(&self) {
        self.notify();
    }

    fn notify(&self) {
        if let Some(n) = self.notifier.read().as_ref() {
            n();
        }
    }

    /// Tiles that currently have a frame, sorted.
    pub fn tiles(&self) -> Vec<TileKey> {
        let mut v: Vec<TileKey> = self.tiles.lock().keys().copied().collect();
        v.sort();
        v
    }

    /// Snapshot of the frame of `tile` if it is newer than `since_seq`
    /// (cheap: the pixels are shared, not copied).
    pub fn frame_if_newer(&self, tile: TileKey, since_seq: u64) -> Option<RgbaFrame> {
        let g = self.tiles.lock();
        let slot = g.get(&tile)?;
        (slot.frame.seq > since_seq).then(|| slot.frame.clone())
    }

    /// Run `f` on the frame of `tile` if it is newer than `since_seq`. `f`
    /// runs after the store lock is released.
    pub fn with_frame_if_newer<R>(
        &self,
        tile: TileKey,
        since_seq: u64,
        f: impl FnOnce(&RgbaFrame) -> R,
    ) -> Option<R> {
        self.frame_if_newer(tile, since_seq).map(|fr| f(&fr))
    }

    /// Snapshot of the frame for `tile`.
    pub fn get(&self, tile: TileKey) -> Option<RgbaFrame> {
        self.tiles.lock().get(&tile).map(|s| s.frame.clone())
    }

    /// Drop all remote tiles (e.g. after leaving a room).
    pub fn clear_remote(&self) {
        self.tiles
            .lock()
            .retain(|k, _| matches!(k.owner, Owner::Local));
        self.notify();
    }

    /// Output size for a `src_w`x`src_h` frame of `tile`, or `None` when
    /// nobody looks at the tile.
    /// Also says whether to produce YUV planes rather than RGBA.
    fn wanted_size(&self, tile: TileKey, src_w: u32, src_h: u32) -> Option<(u32, u32, bool)> {
        let (w, h) = fit_width(src_w, src_h, self.max_width);
        match &*self.demand.lock() {
            Demand::All => Some((w, h, false)),
            Demand::Only(m) => m.get(&tile).map(|b| {
                let (w, h) = fit_box(w, h, *b);
                (w, h, self.yuv_output.load(Ordering::Relaxed))
            }),
        }
    }
}

impl FrameSink for FrameStore {
    fn on_frame(&self, tile: TileKey, buffer: &dyn VideoBuffer) {
        let now = Instant::now();
        let wanted = self.wanted_size(tile, buffer.width(), buffer.height());
        // 1. Bookkeeping under the lock; take the spare buffer to convert into.
        //    The current frame stays visible to readers meanwhile.
        let (spare, w, h) = {
            let mut g = self.tiles.lock();
            let mut added = false;
            let slot = g.entry(tile).or_insert_with(|| {
                added = true;
                TileSlot {
                    frame: RgbaFrame {
                        width: 0,
                        height: 0,
                        image: Arc::new(ColorImage::new([0, 0], Vec::new())),
                        yuv: None,
                        source_width: 0,
                        source_height: 0,
                        seq: 0,
                        received: 0,
                    },
                    last_convert: None,
                    spare_rgba: Vec::new(),
                    spare_yuv: YuvImage::default(),
                }
            });
            slot.frame.received += 1;
            slot.frame.source_width = buffer.width();
            slot.frame.source_height = buffer.height();
            // 25 % slack: with a stream at exactly the cap, arrival jitter
            // must not make every other frame "too early" (60 fps capped at
            // 60 would otherwise show 30-20 fps with stutter).
            let throttled = slot
                .last_convert
                .is_some_and(|t| now.duration_since(t) < self.min_interval * 3 / 4);
            let job = match wanted {
                Some((w, h, yuv)) if !throttled && w > 0 && h > 0 => {
                    slot.last_convert = Some(now);
                    let spare = if yuv {
                        Spare::Yuv(std::mem::take(&mut slot.spare_yuv))
                    } else {
                        Spare::Rgba(std::mem::take(&mut slot.spare_rgba))
                    };
                    Some((spare, w, h))
                }
                _ => None,
            };
            drop(g);
            match job {
                Some(j) => j,
                None => {
                    // A new tile appears in the UI even before it is shown
                    // (the UI then says whether it wants its pixels).
                    if added {
                        self.demand_tx.send_replace(());
                        self.notify();
                    }
                    return;
                }
            }
        };
        // 2. Convert without holding the lock, straight into the pixels.
        let (image, yuv) = match spare {
            Spare::Rgba(mut pixels) => {
                let n = (w * h) as usize;
                if pixels.len() != n {
                    pixels.clear();
                    pixels.resize(n, Color32::TRANSPARENT);
                }
                write_rgba(buffer, w, h, bytemuck::cast_slice_mut(&mut pixels));
                (ColorImage::new([w as usize, h as usize], pixels), None)
            }
            Spare::Yuv(mut planes) => {
                planes.fill(buffer, w, h);
                (ColorImage::new([0, 0], Vec::new()), Some(Arc::new(planes)))
            }
        };
        // 3. Publish, unless the tile ended meanwhile.
        {
            let mut g = self.tiles.lock();
            let Some(slot) = g.get_mut(&tile) else {
                return;
            };
            slot.frame.width = w;
            slot.frame.height = h;
            let old = std::mem::replace(&mut slot.frame.image, Arc::new(image));
            let old_yuv = std::mem::replace(&mut slot.frame.yuv, yuv);
            slot.frame.seq = self.last_seq.fetch_add(1, Ordering::Relaxed) + 1;
            // Recycle the previous buffers unless a reader (or a texture
            // upload not done yet) still holds them.
            if let Ok(img) = Arc::try_unwrap(old)
                && !img.pixels.is_empty()
            {
                slot.spare_rgba = img.pixels;
            }
            if let Some(Ok(planes)) = old_yuv.map(Arc::try_unwrap) {
                slot.spare_yuv = planes;
            }
        }
        self.notify();
    }

    fn on_end(&self, tile: TileKey) {
        self.tiles.lock().remove(&tile);
        self.demand_tx.send_replace(());
        self.notify();
    }

    fn wants_preview(&self, tile: TileKey) -> bool {
        let shown = match &*self.demand.lock() {
            Demand::All => true,
            Demand::Only(m) => m.contains_key(&tile),
        };
        // Unknown tile: its first frame makes it appear in the UI.
        shown || !self.tiles.lock().contains_key(&tile)
    }

    fn wants(&self, tile: TileKey) -> bool {
        if !self.pause_hidden.load(Ordering::Relaxed) {
            return true;
        }
        let shown = match &*self.demand.lock() {
            Demand::All => true,
            Demand::Only(m) => m.contains_key(&tile),
        };
        shown || !self.tiles.lock().contains_key(&tile)
    }

    fn demand_changes(&self) -> Option<watch::Receiver<()>> {
        Some(self.demand_tx.subscribe())
    }

    fn wake(&self) {
        FrameStore::wake(self);
    }

    fn tiles(&self) -> Vec<TileKey> {
        FrameStore::tiles(self)
    }

    fn frame_store(&self) -> Option<&FrameStore> {
        Some(self)
    }
}

/// Scale (w, h) down so that width <= max_w, keeping even dimensions.
pub fn fit_width(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    if w <= max_w {
        return (w, h);
    }
    let nh = (u64::from(h) * u64::from(max_w) / u64::from(w)) as u32;
    (max_w & !1, nh.max(2) & !1)
}

/// Size to convert a `w`x`h` frame at when it is drawn into a box of
/// `[bw, bh]` pixels (aspect ratio kept): the frame is scaled down by one of
/// a few fixed factors, the smallest that still fills the box, so a small
/// tile does not convert and upload a full-size frame and resizing the
/// window does not resize textures on every pixel. Never scales up.
pub fn fit_box(w: u32, h: u32, [bw, bh]: [u32; 2]) -> (u32, u32) {
    const STEPS: [f64; 6] = [0.125, 0.25, 0.375, 0.5, 0.75, 1.0];
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let need = (f64::from(bw) / f64::from(w)).min(f64::from(bh) / f64::from(h));
    let k = STEPS.into_iter().find(|&k| k >= need).unwrap_or(1.0);
    if k >= 1.0 {
        return (w, h);
    }
    let even = |v: u32| ((f64::from(v) * k).round() as u32 & !1).max(2);
    (even(w), even(h))
}

/// Convert any WebRTC buffer to packed RGBA of size `w`x`h` (scaling if
/// needed) into `out`.
pub fn buffer_to_rgba(buffer: &dyn VideoBuffer, w: u32, h: u32, out: &mut Vec<u8>) {
    out.resize((w * h * 4) as usize, 0);
    write_rgba(buffer, w, h, out);
}

/// Convert any WebRTC buffer to packed RGBA of size `w`x`h` (scaling if
/// needed) into `out`, which must hold exactly `w * h * 4` bytes.
fn write_rgba(buffer: &dyn VideoBuffer, w: u32, h: u32, out: &mut [u8]) {
    assert_eq!(out.len(), (w * h * 4) as usize, "RGBA buffer size");
    if buffer.width() == w && buffer.height() == h {
        buffer.to_argb(VideoFormatType::ABGR, out, w * 4, w as i32, h as i32);
    } else {
        let mut i420 = buffer.to_i420();
        let scaled: &dyn VideoBuffer = &i420.scale(w as i32, h as i32);
        scaled.to_argb(VideoFormatType::ABGR, out, w * 4, w as i32, h as i32);
    }
}

/// Convert packed RGBA (`R,G,B,A` in memory) to a new I420 buffer.
pub fn rgba_to_i420(rgba: &[u8], width: u32, height: u32) -> Option<I420Buffer> {
    if width == 0 || height == 0 || rgba.len() < (width * height * 4) as usize {
        return None;
    }
    let mut buf = I420Buffer::new(width, height);
    let (sy, su, sv) = buf.strides();
    let (y, u, v) = buf.data_mut();
    yuv_helper::abgr_to_i420(
        rgba,
        width * 4,
        y,
        sy,
        u,
        su,
        v,
        sv,
        width as i32,
        height as i32,
    );
    Some(buf)
}

/// Convert BGRA (libyuv `ARGB`, what desktop capturers produce) with the given
/// row stride to a new I420 buffer.
pub fn bgra_to_i420(bgra: &[u8], stride: u32, width: u32, height: u32) -> Option<I420Buffer> {
    if width == 0
        || height == 0
        || stride < width * 4
        || bgra.len() < (stride as usize) * (height as usize)
    {
        return None;
    }
    let mut buf = I420Buffer::new(width, height);
    let (sy, su, sv) = buf.strides();
    let (y, u, v) = buf.data_mut();
    yuv_helper::argb_to_i420(
        bgra,
        stride,
        y,
        sy,
        u,
        su,
        v,
        sv,
        width as i32,
        height as i32,
    );
    Some(buf)
}

/// Read frames from a received video track and hand them to `sink` until
/// the track ends. Calls `sink.on_end(tile)` when done.
pub async fn read_track(track: RtcVideoTrack, tile: TileKey, sink: Arc<dyn FrameSink>) {
    read_track_tapped(track, tile, sink, None).await
}

/// [`read_track`] that also passes every frame to a relay `tap` (P2P
/// relaying: the tap re-publishes frames while a relay hub exists).
pub async fn read_track_tapped(
    track: RtcVideoTrack,
    tile: TileKey,
    sink: Arc<dyn FrameSink>,
    tap: Option<Arc<relay::RelayTap>>,
) {
    let mut stream = NativeVideoStream::new(track);
    let mut n: u64 = 0;
    while let Some(mut frame) = stream.next().await {
        n += 1;
        if n == 1 {
            tracing::info!(
                ?tile,
                w = frame.buffer.width(),
                h = frame.buffer.height(),
                "first video frame"
            );
        }
        sink.on_frame(tile, frame.buffer.as_ref());
        if let Some(t) = &tap {
            t.on_frame(&mut frame);
        }
    }
    tracing::info!(?tile, frames = n, "video track ended");
    sink.on_end(tile);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_preview_is_skipped_when_not_shown() {
        use livekit::webrtc::prelude::I420Buffer;
        let store = FrameStore::new(1000, 64);
        let me = TileKey::local(StreamKind::Screen);
        let other = TileKey::remote(7, StreamKind::Screen);
        // Nothing known yet: the first frame must reach the UI.
        assert!(store.wants_preview(me));
        store.on_frame(me, &I420Buffer::new(16, 8));
        assert!(store.wants_preview(me));
        // mvid in the background: the UI shows only other people's tiles.
        store.set_visible_tiles([(other, [64, 36])].into_iter().collect());
        assert!(!store.wants_preview(me));
        store.set_visible_tiles([(me, [64, 36]), (other, [64, 36])].into_iter().collect());
        assert!(store.wants_preview(me));
    }

    #[test]
    fn fit_width_keeps_aspect() {
        assert_eq!(fit_width(1280, 720, 1920), (1280, 720));
        assert_eq!(fit_width(3840, 2160, 1920), (1920, 1080));
        assert_eq!(fit_width(0, 10, 100), (0, 0));
        let (w, h) = fit_width(1001, 333, 500);
        assert!(w <= 500 && w % 2 == 0 && h % 2 == 0);
    }

    /// Verifies the byte order of the RGBA <-> I420 conversions used for
    /// capture and rendering (libyuv naming is word-order based).
    #[test]
    fn rgba_roundtrip_byte_order() {
        let (w, h) = (16u32, 16u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for px in rgba.as_chunks_mut::<4>().0 {
            *px = [230, 20, 30, 255]; // red
        }
        let i420 = rgba_to_i420(&rgba, w, h).unwrap();
        let mut back = Vec::new();
        buffer_to_rgba(&i420, w, h, &mut back);
        let px = &back[(8 * w as usize + 8) * 4..][..4];
        assert!(px[0] > 180, "red channel lost: {px:?}");
        assert!(px[1] < 70 && px[2] < 80, "wrong channel order: {px:?}");
        assert_eq!(px[3], 255);

        // BGRA input (desktop capture order) of the same red.
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for p in bgra.as_chunks_mut::<4>().0 {
            *p = [30, 20, 230, 255];
        }
        let i420 = bgra_to_i420(&bgra, w * 4, w, h).unwrap();
        buffer_to_rgba(&i420, w, h, &mut back);
        let px = &back[(8 * w as usize + 8) * 4..][..4];
        assert!(px[0] > 180 && px[2] < 80, "bgra mismatch: {px:?}");

        assert!(rgba_to_i420(&rgba[..10], w, h).is_none());
        assert!(bgra_to_i420(&bgra, 3, w, h).is_none());
    }

    #[test]
    fn frame_store_throttles_and_scales() {
        let store = FrameStore::new(1000, 16);
        let i420 = I420Buffer::new(32, 16);
        let t = TileKey::remote(3, StreamKind::Screen);
        store.on_frame(t, &i420);
        let f = store.get(t).unwrap();
        assert_eq!((f.width, f.height), (16, 8));
        assert_eq!(f.bytes().len(), 16 * 8 * 4);
        assert_eq!(f.seq, 1);
        assert!(store.with_frame_if_newer(t, 1, |_| ()).is_none());
        assert!(store.with_frame_if_newer(t, 0, |_| ()).is_some());
        store.on_frame(TileKey::local(StreamKind::Camera), &i420);
        store.clear_remote();
        assert_eq!(store.tiles(), vec![TileKey::local(StreamKind::Camera)]);
        store.on_end(TileKey::local(StreamKind::Camera));
        assert!(store.tiles().is_empty());

        let slow = FrameStore::new(1, 64);
        slow.on_frame(t, &i420);
        slow.on_frame(t, &i420);
        let f = slow.get(t).unwrap();
        assert_eq!((f.seq, f.received), (1, 2));
    }

    /// `seq` comes from one counter for the store: a tile that ends and
    /// starts again continues above its old values, so a reader comparing
    /// with the seq it last showed never misses the new stream's frames.
    #[test]
    fn seq_is_never_reused_after_a_tile_restarts() {
        let store = FrameStore::new(1_000_000, 64);
        let t = TileKey::remote(3, StreamKind::Screen);
        let i420 = I420Buffer::new(32, 16);
        for _ in 0..3 {
            store.on_frame(t, &i420);
        }
        let old = store.get(t).unwrap().seq;
        assert_eq!(old, 3);
        store.on_end(t);
        store.on_frame(t, &i420);
        let f = store.get(t).unwrap();
        assert!(f.seq > old, "{} > {old}", f.seq);
        assert!(store.frame_if_newer(t, old).is_some());
        store.clear_remote();
        store.on_frame(t, &i420);
        assert!(store.get(t).unwrap().seq > f.seq);
    }

    /// The decoded size is recorded even when nothing is converted (for
    /// the headless "frame stats" log).
    #[test]
    fn source_size_is_known_without_conversion() {
        let store = FrameStore::new(1_000_000, 64);
        store.set_visible_tiles(HashMap::new());
        let t = TileKey::remote(3, StreamKind::Screen);
        store.on_frame(t, &I420Buffer::new(1280, 720));
        let f = store.get(t).unwrap();
        assert_eq!((f.seq, f.width, f.height), (0, 0, 0));
        assert_eq!((f.source_width, f.source_height), (1280, 720));
    }

    #[test]
    fn fit_box_steps_down_but_never_up() {
        // Big box: full size.
        assert_eq!(fit_box(1280, 720, [4000, 4000]), (1280, 720));
        assert_eq!(fit_box(1280, 720, [1280, 720]), (1280, 720));
        // Slightly smaller box: still full size (next step would not fill it).
        assert_eq!(fit_box(1280, 720, [1100, 700]), (1280, 720));
        assert_eq!(fit_box(1280, 720, [900, 1000]), (960, 540));
        assert_eq!(fit_box(1280, 720, [640, 360]), (640, 360));
        assert_eq!(fit_box(1280, 720, [300, 600]), (320, 180));
        // Limited by height.
        assert_eq!(fit_box(1280, 720, [5000, 170]), (320, 180));
        // Tiny or empty box: smallest step, even, at least 2.
        assert_eq!(fit_box(1280, 720, [0, 0]), (160, 90 & !1));
        assert_eq!(fit_box(8, 6, [1, 1]), (2, 2));
        assert_eq!(fit_box(0, 720, [100, 100]), (0, 0));
        // Small changes of the box keep the size (no texture churn).
        assert_eq!(
            fit_box(1280, 720, [700, 400]),
            fit_box(1280, 720, [900, 520])
        );
    }

    /// The converter writes `R,G,B,A` bytes straight into the `Color32`
    /// pixels; opaque video makes them valid premultiplied colours.
    #[test]
    fn frame_pixels_are_rgba_color32() {
        let (w, h) = (16u32, 8u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for px in rgba.as_chunks_mut::<4>().0 {
            *px = [230, 20, 30, 255];
        }
        let i420 = rgba_to_i420(&rgba, w, h).unwrap();
        let store = FrameStore::new(1000, 64);
        let t = TileKey::remote(1, StreamKind::Camera);
        store.on_frame(t, &i420);
        let f = store.get(t).unwrap();
        assert_eq!(f.image.size, [16, 8]);
        assert_eq!(f.image.pixels.len(), 16 * 8);
        assert_eq!(f.bytes().len(), 16 * 8 * 4);
        let c = f.image.pixels[4 * 16 + 4];
        assert!(c.r() > 180 && c.g() < 70 && c.b() < 80, "{c:?}");
        assert_eq!(c.a(), 255);
        assert_eq!(&f.bytes()[(4 * 16 + 4) * 4..][..4], &c.to_array());
        assert!(f.image.pixels.iter().all(|p| p.a() == 255), "opaque");
    }

    #[test]
    fn remote_shown_follows_visible_remote_tiles() {
        let store = FrameStore::new(30, 1920);
        let rx = store.remote_shown();
        assert!(!*rx.borrow());
        let local = TileKey::local(StreamKind::Screen);
        let remote = TileKey::remote(7, StreamKind::Screen);
        store.set_visible_tiles(HashMap::from([(local, [100, 100])]));
        assert!(
            !rx.has_changed().unwrap(),
            "own preview alone does not count"
        );
        store.set_visible_tiles(HashMap::from([(local, [100, 100]), (remote, [100, 100])]));
        assert!(rx.has_changed().unwrap());
        assert!(*rx.borrow());
        let mut rx = rx;
        rx.borrow_and_update();
        // Same answer again (every frame): no wake-up.
        store.set_visible_tiles(HashMap::from([(remote, [200, 100])]));
        assert!(!rx.has_changed().unwrap());
        store.set_visible_tiles(HashMap::new());
        assert!(rx.has_changed().unwrap());
        assert!(!*rx.borrow());
    }

    #[test]
    fn only_visible_tiles_are_converted() {
        let woke = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let w2 = woke.clone();
        let store = FrameStore::new(1_000_000, 1920);
        store.set_notifier(Arc::new(move || {
            w2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let woken = || woke.load(std::sync::atomic::Ordering::SeqCst);
        let a = TileKey::remote(1, StreamKind::Screen);
        let b = TileKey::remote(2, StreamKind::Screen);
        let big = I420Buffer::new(1280, 720);

        // Hidden window (nothing visible): counted, never converted; a new
        // tile still wakes the UI once so it can show up.
        store.set_visible_tiles(HashMap::new());
        store.on_frame(a, &big);
        store.on_frame(a, &big);
        let f = store.get(a).unwrap();
        assert_eq!((f.seq, f.received, f.width), (0, 2, 0));
        assert_eq!(woken(), 1, "woken for the new tile only");
        assert_eq!(store.tiles(), vec![a]);

        // `a` drawn small, `b` not drawn at all.
        store.set_visible_tiles(HashMap::from([(a, [400, 300])]));
        store.on_frame(a, &big);
        store.on_frame(b, &big);
        let f = store.get(a).unwrap();
        assert_eq!((f.seq, f.width, f.height), (1, 480, 270));
        assert_eq!(f.image.pixels.len(), 480 * 270);
        assert_eq!(store.get(b).unwrap().seq, 0);
        assert_eq!(woken(), 3, "one conversion, one new tile");

        // Enlarged: full size again.
        std::thread::sleep(Duration::from_millis(2));
        store.set_visible_tiles(HashMap::from([(a, [3000, 2000])]));
        store.on_frame(a, &big);
        let f = store.get(a).unwrap();
        assert_eq!((f.seq, f.width, f.height), (2, 1280, 720));
    }

    /// Once readers let go of a frame its pixel buffer is reused for the
    /// next conversion instead of allocating a new one.
    #[test]
    fn pixel_buffers_are_recycled() {
        let store = FrameStore::new(1_000_000, 64);
        let t = TileKey::local(StreamKind::Camera);
        let buf = I420Buffer::new(32, 16);
        store.on_frame(t, &buf);
        let first = store.get(t).unwrap().image.pixels.as_ptr();
        std::thread::sleep(Duration::from_millis(1));
        store.on_frame(t, &buf); // first buffer becomes the spare
        std::thread::sleep(Duration::from_millis(1));
        store.on_frame(t, &buf); // and is converted into again
        assert_eq!(store.get(t).unwrap().image.pixels.as_ptr(), first);
    }
    /// With YUV output on, visible tiles get tightly packed I420 planes
    /// (same values as the decoded frame, scaled like RGBA would be) and no
    /// RGBA pixels; readers without a window (no visible-tile list) still
    /// get RGBA, and the plane buffers are recycled.
    #[test]
    fn yuv_output_hands_out_packed_planes() {
        let t = TileKey::remote(3, StreamKind::Screen);
        // 6x4 frame with recognisable plane values.
        let mut buf = I420Buffer::new(6, 4);
        {
            let (sy, su, _) = buf.strides();
            let (y, u, v) = buf.data_mut();
            for r in 0..4 {
                for c in 0..6 {
                    y[(r * sy) as usize + c] = (r * 10 + c as u32) as u8;
                }
            }
            for r in 0..2 {
                for c in 0..3 {
                    u[(r * su) as usize + c] = 100 + (r * 3 + c as u32) as u8;
                }
            }
            v.fill(200);
        }
        let store = FrameStore::new(1_000_000, 1920);
        store.set_yuv_output(true);
        // No window said what it shows: RGBA as before.
        store.on_frame(t, &buf);
        let f = store.get(t).unwrap();
        assert!(f.yuv.is_none());
        assert_eq!(f.image.size, [6, 4]);

        store.set_visible_tiles(HashMap::from([(t, [100, 100])]));
        std::thread::sleep(Duration::from_millis(1));
        store.on_frame(t, &buf);
        let f = store.get(t).unwrap();
        let yuv = f.yuv.clone().expect("yuv planes");
        assert_eq!(f.image.size, [0, 0], "no RGBA conversion");
        assert_eq!((f.width, f.height), (6, 4));
        assert_eq!((yuv.width, yuv.height, yuv.chroma_size()), (6, 4, (3, 2)));
        assert_eq!(yuv.y.len(), 24);
        assert_eq!(&yuv.y[6..12], &[10, 11, 12, 13, 14, 15]);
        assert_eq!(yuv.u, vec![100, 101, 102, 103, 104, 105]);
        assert_eq!(yuv.v, vec![200; 6]);

        // Recycled once nobody holds the previous planes.
        let first = yuv.y.as_ptr();
        drop((f, yuv));
        std::thread::sleep(Duration::from_millis(1));
        store.on_frame(t, &buf);
        std::thread::sleep(Duration::from_millis(1));
        store.on_frame(t, &buf);
        assert_eq!(store.get(t).unwrap().yuv.unwrap().y.as_ptr(), first);

        // Drawn small: scaled on the CPU like RGBA.
        let big = I420Buffer::new(1280, 720);
        store.set_visible_tiles(HashMap::from([(t, [400, 300])]));
        std::thread::sleep(Duration::from_millis(1));
        store.on_frame(t, &big);
        let yuv = store.get(t).unwrap().yuv.unwrap();
        assert_eq!((yuv.width, yuv.height), (480, 270));
        assert_eq!((yuv.y.len(), yuv.u.len()), (480 * 270, 240 * 135));

        // Turned off: RGBA again.
        store.set_yuv_output(false);
        std::thread::sleep(Duration::from_millis(1));
        store.on_frame(t, &big);
        let f = store.get(t).unwrap();
        assert!(f.yuv.is_none());
        assert_eq!(f.image.size, [480, 270]);
    }
    /// With pausing on, a tile is unwanted only while it has frames and is
    /// not drawn; every change that can flip that is signalled.
    #[test]
    fn hidden_tiles_are_unwanted_once_they_have_frames() {
        let store = FrameStore::new(1_000_000, 1920);
        let t = TileKey::remote(9, StreamKind::Screen);
        let buf = I420Buffer::new(32, 16);
        let mut rx = store.demand_changes().expect("signals changes");
        let changed = |rx: &mut watch::Receiver<()>| {
            let c = rx.has_changed().unwrap();
            rx.mark_unchanged();
            c
        };
        // Off (default, headless): always wanted.
        store.set_visible_tiles(HashMap::new());
        store.on_frame(t, &buf);
        assert!(store.wants(t));

        store.set_pause_hidden(true);
        assert!(changed(&mut rx));
        assert!(!store.wants(t), "has frames, not drawn");
        assert!(
            store.wants(TileKey::remote(10, StreamKind::Camera)),
            "no frame yet: wanted so it can show up"
        );

        store.set_visible_tiles(HashMap::from([(t, [100, 100])]));
        assert!(changed(&mut rx));
        assert!(store.wants(t));
        // Same tiles at another size: no signal.
        store.set_visible_tiles(HashMap::from([(t, [200, 100])]));
        assert!(!changed(&mut rx));

        store.set_visible_tiles(HashMap::new());
        assert!(changed(&mut rx));
        assert!(!store.wants(t));
        store.on_end(t);
        assert!(changed(&mut rx));
        assert!(store.wants(t));
        // A new tile arriving while hidden is signalled (to pause it).
        store.on_frame(t, &buf);
        assert!(changed(&mut rx));
        assert!(!store.wants(t));
    }
}
