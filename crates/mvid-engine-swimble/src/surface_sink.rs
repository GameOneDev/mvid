//! A [`FrameSink`] that renders decoded video (and our own previews) to
//! Swimble video surfaces (`swimble.video`).
//!
//! * The first frame of a tile creates its surface (`create_surface`, with a
//!   label, the user's session and the kind); the UI bridge then shows it as
//!   a `video` node. The stream's end ends the surface (`end_surface`; ids
//!   are never reused).
//! * Frames go out with `push_pixel_buffer` when libwebrtc hands us a
//!   CVPixelBuffer (macOS hardware decoding, camera capture), otherwise as
//!   I420 planes with `push_i420` (the host copies them before returning).
//!   Pushing is wait-free on the host side (latest frame wins).
//! * `SWIMBLE_EV_SURFACE_VISIBILITY` drives [`FrameSink::wants`]: a remote
//!   tile whose surface is hidden (window closed or minimized, tile scrolled
//!   away) is unwanted, so the controller pauses receiving and decoding it
//!   (mvid-app's SFU path; P2P streams keep flowing but are not pushed). A
//!   tile that has no surface yet, or whose visibility is unknown, is
//!   wanted, so it can show up.
//!
//! Called on libwebrtc decoder threads and capture threads; only short
//! bookkeeping happens under the lock (surface creation included: host calls
//! never block).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use livekit::webrtc::prelude::{VideoBuffer, VideoBufferType};
use mvid_app::media::{FrameSink, Owner, TileKey};
use mvid_proto::StreamKind;
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::watch;

use crate::host::{HostApi, HostError};

/// Where the surfaces go: the real host, or a test double.
pub trait VideoHost: Send + Sync + 'static {
    fn create_surface(&self, conn: i32, json: &str) -> Result<u64, HostError>;
    fn update_surface(&self, surface: u64, json: &str) -> Result<(), HostError>;
    fn end_surface(&self, surface: u64) -> Result<(), HostError>;
    fn push_i420(
        &self,
        surface: u64,
        planes: (&[u8], &[u8], &[u8]),
        strides: (u32, u32, u32),
        width: u32,
        height: u32,
        pts_us: i64,
    ) -> Result<(), HostError>;
    fn push_pixel_buffer(
        &self,
        surface: u64,
        pixel_buffer: *mut std::ffi::c_void,
        pts_us: i64,
    ) -> Result<(), HostError>;
}

impl VideoHost for HostApi {
    fn create_surface(&self, conn: i32, json: &str) -> Result<u64, HostError> {
        HostApi::create_surface(self, conn, json)
    }
    fn update_surface(&self, surface: u64, json: &str) -> Result<(), HostError> {
        HostApi::update_surface(self, surface, json)
    }
    fn end_surface(&self, surface: u64) -> Result<(), HostError> {
        HostApi::end_surface(self, surface)
    }
    fn push_i420(
        &self,
        surface: u64,
        planes: (&[u8], &[u8], &[u8]),
        strides: (u32, u32, u32),
        width: u32,
        height: u32,
        pts_us: i64,
    ) -> Result<(), HostError> {
        HostApi::push_i420(self, surface, planes, strides, width, height, pts_us)
    }
    fn push_pixel_buffer(
        &self,
        surface: u64,
        pixel_buffer: *mut std::ffi::c_void,
        pts_us: i64,
    ) -> Result<(), HostError> {
        HostApi::push_pixel_buffer(self, surface, pixel_buffer, pts_us)
    }
}

/// One tile's surface.
#[derive(Debug)]
struct Surface {
    id: u64,
    /// `None` until the host reported visibility.
    visible: Option<bool>,
    label: String,
    /// `push_pixel_buffer` said unsupported: always push I420.
    no_pixel_buffers: bool,
}

#[derive(Default)]
struct State {
    surfaces: HashMap<TileKey, Surface>,
    /// Tiles whose surface could not be created (no CAP_VIDEO, …); retried
    /// once the denial may have been lifted ([`SurfaceSink::retry_failed`]).
    failed: HashMap<TileKey, HostError>,
    /// Display names by session, for surface labels.
    names: HashMap<u32, String>,
    /// The connection surfaces are created for (-1 = none).
    conn: i32,
    stopped: bool,
    /// Remote tiles that may have a surface (watched, or still shared);
    /// `None` until the engine first says. Frames of other remote tiles are
    /// dropped: a stream that ended without its track ending must not keep
    /// (or bring back) a frozen last picture.
    remote_allowed: Option<HashSet<TileKey>>,
}

/// Renders tiles to Swimble video surfaces.
pub struct SurfaceSink {
    host: Arc<dyn VideoHost>,
    state: Mutex<State>,
    demand: watch::Sender<()>,
    /// Called (without the lock held) when a surface was created or ended,
    /// so the viewer window can be rendered again.
    on_change: Box<dyn Fn() + Send + Sync>,
    epoch: Instant,
}

fn label_for(names: &HashMap<u32, String>, tile: TileKey) -> String {
    let who = match tile.owner {
        Owner::Local => "You".to_owned(),
        Owner::Remote(s) => names.get(&s).cloned().unwrap_or_else(|| format!("#{s}")),
    };
    format!("{who} · {}", tile.kind.as_str())
}

fn surface_json(tile: TileKey, label: &str) -> String {
    let kind = match tile.kind {
        StreamKind::Screen => "screen",
        StreamKind::Camera => "camera",
    };
    let mut v = json!({"label": label, "kind": kind});
    if let Owner::Remote(s) = tile.owner {
        v["user"] = json!(s);
    }
    if tile.kind == StreamKind::Screen {
        v["aspect"] = json!(16.0 / 9.0);
    }
    v.to_string()
}

impl SurfaceSink {
    pub fn new(host: Arc<dyn VideoHost>, on_change: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            host,
            state: Mutex::new(State {
                conn: -1,
                ..Default::default()
            }),
            demand: watch::Sender::new(()),
            on_change,
            epoch: Instant::now(),
        }
    }

    /// The connection new surfaces belong to (its visibility events).
    pub fn set_connection(&self, conn: Option<i32>) {
        self.state.lock().conn = conn.unwrap_or(-1);
    }

    /// Current surfaces, for the viewer window.
    pub fn surfaces(&self) -> Vec<(TileKey, u64)> {
        let mut v: Vec<(TileKey, u64)> = self
            .state
            .lock()
            .surfaces
            .iter()
            .map(|(k, s)| (*k, s.id))
            .collect();
        v.sort();
        v
    }

    /// Whether a surface was refused (and why), for the UI.
    pub fn denied(&self) -> bool {
        self.state
            .lock()
            .failed
            .values()
            .any(|e| e.0 == crate::ffi::SWIMBLE_DENIED)
    }

    /// Forget refused tiles so their next frame tries again (permissions
    /// may have changed). Their streams were paused ([`FrameSink::wants`]),
    /// so demand changes to resume them.
    pub fn retry_failed(&self) {
        let had = {
            let mut st = self.state.lock();
            let had = !st.failed.is_empty();
            st.failed.clear();
            had
        };
        if had {
            self.demand.send_replace(());
        }
    }

    /// New display names: relabel surfaces whose user is now known.
    pub fn set_names(&self, names: HashMap<u32, String>) {
        let mut updates = Vec::new();
        {
            let mut st = self.state.lock();
            if st.names == names {
                return;
            }
            st.names = names;
            let State {
                surfaces, names, ..
            } = &mut *st;
            for (tile, s) in surfaces.iter_mut() {
                let label = label_for(names, *tile);
                if label != s.label {
                    s.label = label.clone();
                    updates.push((s.id, surface_json(*tile, &label)));
                }
            }
        }
        for (id, json) in updates {
            if let Err(e) = self.host.update_surface(id, &json) {
                tracing::debug!(surface = id, error = %e, "update_surface");
            }
        }
    }

    /// The remote tiles that may show video now (see `State::remote_allowed`).
    /// Surfaces of other remote tiles end.
    pub fn set_remote_allowed(&self, allowed: HashSet<TileKey>) {
        let ended: Vec<(TileKey, u64)> = {
            let mut st = self.state.lock();
            let stale: Vec<TileKey> = st
                .surfaces
                .keys()
                .filter(|t| matches!(t.owner, Owner::Remote(_)) && !allowed.contains(t))
                .copied()
                .collect();
            st.remote_allowed = Some(allowed);
            stale
                .into_iter()
                .filter_map(|t| st.surfaces.remove(&t).map(|s| (t, s.id)))
                .collect()
        };
        if ended.is_empty() {
            return;
        }
        for (tile, id) in ended {
            tracing::info!(?tile, surface = id, "video surface ended (stream gone)");
            let _ = self.host.end_surface(id);
        }
        self.demand.send_replace(());
        (self.on_change)();
    }

    /// `SWIMBLE_EV_SURFACE_VISIBILITY`.
    pub fn set_visible(&self, surface: u64, visible: bool) {
        let mut changed = false;
        {
            let mut st = self.state.lock();
            if let Some(s) = st.surfaces.values_mut().find(|s| s.id == surface) {
                changed = s.visible != Some(visible);
                s.visible = Some(visible);
            }
        }
        if changed {
            tracing::debug!(surface, visible, "surface visibility");
            self.demand.send_replace(());
        }
    }

    /// End every surface (engine stop). Frames that still arrive are dropped.
    pub fn end_all(&self) {
        let ended: Vec<u64> = {
            let mut st = self.state.lock();
            st.stopped = true;
            st.surfaces.drain().map(|(_, s)| s.id).collect()
        };
        for id in ended {
            let _ = self.host.end_surface(id);
        }
    }

    /// The surface for `tile`, created on first use. `None`: drop the frame.
    fn surface_for(&self, tile: TileKey) -> Option<(u64, bool)> {
        let created;
        {
            let mut st = self.state.lock();
            if st.stopped || st.failed.contains_key(&tile) {
                return None;
            }
            if matches!(tile.owner, Owner::Remote(_))
                && st
                    .remote_allowed
                    .as_ref()
                    .is_some_and(|a| !a.contains(&tile))
            {
                return None;
            }
            if let Some(s) = st.surfaces.get(&tile) {
                if s.visible == Some(false) {
                    return None;
                }
                return Some((s.id, s.no_pixel_buffers));
            }
            let label = label_for(&st.names, tile);
            let json = surface_json(tile, &label);
            let mut res = self.host.create_surface(st.conn, &json);
            if st.conn != -1 && res == Err(HostError(crate::ffi::SWIMBLE_NOT_FOUND)) {
                // The connection went away meanwhile: not tied to one.
                res = self.host.create_surface(-1, &json);
            }
            match res {
                Ok(id) => {
                    tracing::info!(?tile, surface = id, "video surface created");
                    st.surfaces.insert(
                        tile,
                        Surface {
                            id,
                            visible: None,
                            label,
                            no_pixel_buffers: false,
                        },
                    );
                    created = id;
                }
                Err(e) => {
                    tracing::warn!(?tile, error = %e, "could not create a video surface");
                    st.failed.insert(tile, e);
                    drop(st);
                    // Nothing can show this tile until a retry: pause it.
                    self.demand.send_replace(());
                    (self.on_change)();
                    return None;
                }
            }
        }
        (self.on_change)();
        Some((created, false))
    }

    fn pts_us(&self) -> i64 {
        i64::try_from(self.epoch.elapsed().as_micros()).unwrap_or(i64::MAX)
    }

    #[cfg(target_os = "macos")]
    fn push_native(&self, tile: TileKey, surface: u64, buffer: &dyn VideoBuffer) -> bool {
        let Some(native) = buffer.as_native() else {
            return false;
        };
        let pb = native.get_cv_pixel_buffer();
        if pb.is_null() {
            return false;
        }
        match self.host.push_pixel_buffer(surface, pb, self.pts_us()) {
            Ok(()) => true,
            Err(HostError(crate::ffi::SWIMBLE_UNSUPPORTED)) => {
                if let Some(s) = self.state.lock().surfaces.get_mut(&tile) {
                    s.no_pixel_buffers = true;
                }
                false
            }
            Err(e) => {
                tracing::trace!(surface, error = %e, "push_pixel_buffer");
                true
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn push_native(&self, _tile: TileKey, _surface: u64, _buffer: &dyn VideoBuffer) -> bool {
        false
    }
}

/// An Objective-C autorelease pool for the current scope (macOS).
///
/// Frames arrive on libwebrtc threads, which have no autorelease pool.
/// `get_cv_pixel_buffer` and `to_i420` on a native (VideoToolbox) buffer go
/// through webrtc-sys code built without ARC that receives an autoreleased
/// `RTCCVPixelBuffer` from libwebrtc. Without a pool to drain it, every
/// decoded frame (and its IOSurface, charged to VTDecoderXPCService) stayed
/// alive forever: gigabytes within seconds at 60 fps.
#[cfg(target_os = "macos")]
struct AutoreleasePool(*mut std::ffi::c_void);

#[cfg(target_os = "macos")]
#[link(name = "objc")]
unsafe extern "C" {
    fn objc_autoreleasePoolPush() -> *mut std::ffi::c_void;
    fn objc_autoreleasePoolPop(pool: *mut std::ffi::c_void);
}

#[cfg(target_os = "macos")]
impl AutoreleasePool {
    fn new() -> Self {
        // SAFETY: plain runtime call; popped on the same thread in Drop.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

#[cfg(target_os = "macos")]
impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: the token came from objc_autoreleasePoolPush on this
        // thread (the type is !Send) and pools are popped in LIFO order.
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

impl FrameSink for SurfaceSink {
    fn on_frame(&self, tile: TileKey, buffer: &dyn VideoBuffer) {
        // Drained when this frame is handed over (the host retains what it
        // keeps), so nothing per frame outlives the call.
        #[cfg(target_os = "macos")]
        let _pool = AutoreleasePool::new();
        let Some((surface, no_pb)) = self.surface_for(tile) else {
            return;
        };
        if !no_pb
            && buffer.buffer_type() == VideoBufferType::Native
            && self.push_native(tile, surface, buffer)
        {
            return;
        }
        let converted;
        let i420 = match buffer.as_i420() {
            Some(b) => b,
            None => {
                converted = buffer.to_i420();
                &converted
            }
        };
        let (w, h) = (i420.width(), i420.height());
        if w == 0 || h == 0 {
            return;
        }
        if let Err(e) =
            self.host
                .push_i420(surface, i420.data(), i420.strides(), w, h, self.pts_us())
        {
            tracing::trace!(surface, error = %e, "push_i420");
        }
    }

    fn on_end(&self, tile: TileKey) {
        let ended = {
            let mut st = self.state.lock();
            st.failed.remove(&tile);
            st.surfaces.remove(&tile)
        };
        if let Some(s) = ended {
            tracing::info!(?tile, surface = s.id, "video surface ended");
            let _ = self.host.end_surface(s.id);
            self.demand.send_replace(());
            (self.on_change)();
        }
    }

    fn wants(&self, tile: TileKey) -> bool {
        let st = self.state.lock();
        // A refused tile is never shown until `retry_failed`: do not keep
        // its stream subscribed and decoding.
        !st.failed.contains_key(&tile)
            && st
                .surfaces
                .get(&tile)
                .is_none_or(|s| s.visible != Some(false))
    }

    fn wants_preview(&self, tile: TileKey) -> bool {
        self.wants(tile)
    }

    fn demand_changes(&self) -> Option<watch::Receiver<()>> {
        Some(self.demand.subscribe())
    }

    fn tiles(&self) -> Vec<TileKey> {
        self.surfaces().into_iter().map(|(t, _)| t).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use livekit::webrtc::prelude::I420Buffer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Rec {
        calls: Mutex<Vec<String>>,
        next: Mutex<u64>,
        deny: bool,
    }

    impl VideoHost for Rec {
        fn create_surface(&self, conn: i32, json: &str) -> Result<u64, HostError> {
            if self.deny {
                return Err(HostError(crate::ffi::SWIMBLE_DENIED));
            }
            let mut n = self.next.lock();
            *n += 1;
            self.calls.lock().push(format!("create {conn} {json}"));
            Ok(*n)
        }
        fn update_surface(&self, surface: u64, json: &str) -> Result<(), HostError> {
            self.calls.lock().push(format!("update {surface} {json}"));
            Ok(())
        }
        fn end_surface(&self, surface: u64) -> Result<(), HostError> {
            self.calls.lock().push(format!("end {surface}"));
            Ok(())
        }
        fn push_i420(
            &self,
            surface: u64,
            planes: (&[u8], &[u8], &[u8]),
            strides: (u32, u32, u32),
            width: u32,
            height: u32,
            _pts_us: i64,
        ) -> Result<(), HostError> {
            self.calls.lock().push(format!(
                "i420 {surface} {width}x{height} {:?} y0={}",
                strides, planes.0[0]
            ));
            Ok(())
        }
        fn push_pixel_buffer(
            &self,
            _surface: u64,
            _pb: *mut std::ffi::c_void,
            _pts_us: i64,
        ) -> Result<(), HostError> {
            Err(HostError(crate::ffi::SWIMBLE_UNSUPPORTED))
        }
    }

    fn frame(w: u32, h: u32, y: u8) -> I420Buffer {
        let mut b = I420Buffer::new(w, h);
        let (dy, _, _) = b.data_mut();
        dy.fill(y);
        b
    }

    #[test]
    fn surfaces_of_streams_gone_end_and_stay_gone() {
        let host = Arc::new(Rec::default());
        let sink = SurfaceSink::new(host.clone(), Box::new(|| {}));
        let alice = TileKey::remote(17, StreamKind::Screen);
        let bob = TileKey::remote(18, StreamKind::Camera);
        let me = TileKey::local(StreamKind::Screen);
        sink.on_frame(alice, &frame(32, 18, 1));
        sink.on_frame(bob, &frame(32, 18, 1));
        sink.on_frame(me, &frame(32, 18, 1));
        assert_eq!(sink.surfaces().len(), 3);
        // Alice stopped sharing (her track has not ended): her surface ends,
        // late frames do not bring it back; local previews are not affected.
        sink.set_remote_allowed([bob].into());
        assert_eq!(sink.surfaces(), vec![(me, 3), (bob, 2)]);
        assert!(host.calls.lock().contains(&"end 1".to_string()));
        sink.on_frame(alice, &frame(32, 18, 2));
        assert!(!sink.surfaces().iter().any(|(t, _)| *t == alice));
        // She shares again: a new surface.
        sink.set_remote_allowed([alice, bob].into());
        sink.on_frame(alice, &frame(32, 18, 3));
        assert!(sink.surfaces().iter().any(|(t, s)| *t == alice && *s == 4));
    }

    #[test]
    fn frames_go_to_surfaces_and_visibility_drives_demand() {
        let host = Arc::new(Rec::default());
        let changes = Arc::new(AtomicUsize::new(0));
        let c = changes.clone();
        let sink = SurfaceSink::new(
            host.clone(),
            Box::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            }),
        );
        sink.set_connection(Some(2));
        sink.set_names([(17, "alice".to_string())].into());
        let tile = TileKey::remote(17, StreamKind::Screen);
        assert!(sink.wants(tile), "no surface yet: wanted");
        sink.on_frame(tile, &frame(64, 36, 200));
        sink.on_frame(tile, &frame(64, 36, 100));
        assert_eq!(sink.surfaces(), vec![(tile, 1)]);
        assert_eq!(changes.load(Ordering::Relaxed), 1);
        {
            let calls = host.calls.lock();
            assert!(calls[0].starts_with("create 2 "), "{calls:?}");
            assert!(
                calls[0].contains("\"label\":\"alice · screen\""),
                "{calls:?}"
            );
            assert!(calls[0].contains("\"user\":17"), "{calls:?}");
            assert_eq!(calls[1], "i420 1 64x36 (64, 32, 32) y0=200");
            assert_eq!(calls[2], "i420 1 64x36 (64, 32, 32) y0=100");
        }

        let mut demand = sink.demand_changes().unwrap();
        demand.mark_unchanged();
        sink.set_visible(1, false);
        assert!(demand.has_changed().unwrap());
        assert!(!sink.wants(tile), "hidden surface: paused");
        let before = host.calls.lock().len();
        sink.on_frame(tile, &frame(64, 36, 1));
        assert_eq!(host.calls.lock().len(), before, "hidden: not pushed");
        sink.set_visible(1, true);
        assert!(sink.wants(tile));

        sink.on_end(tile);
        assert!(sink.surfaces().is_empty());
        assert_eq!(host.calls.lock().last().unwrap(), "end 1");
        // A new stream gets a new surface.
        sink.on_frame(tile, &frame(32, 18, 5));
        assert_eq!(sink.surfaces(), vec![(tile, 2)]);
        sink.end_all();
        assert_eq!(host.calls.lock().last().unwrap(), "end 2");
        sink.on_frame(tile, &frame(32, 18, 5));
        assert!(sink.surfaces().is_empty(), "stopped: nothing new");
    }

    #[test]
    fn refused_surface_drops_frames_and_reports() {
        let host = Arc::new(Rec {
            deny: true,
            ..Default::default()
        });
        let sink = SurfaceSink::new(host.clone(), Box::new(|| {}));
        let tile = TileKey::local(StreamKind::Camera);
        let mut demand = sink.demand_changes().unwrap();
        demand.mark_unchanged();
        assert!(sink.wants(tile) && sink.wants_preview(tile));
        sink.on_frame(tile, &frame(16, 16, 0));
        sink.on_frame(tile, &frame(16, 16, 0));
        assert!(sink.denied());
        assert!(host.calls.lock().is_empty());
        // Refused: paused until a retry, which resumes it.
        assert!(demand.has_changed().unwrap());
        assert!(!sink.wants(tile) && !sink.wants_preview(tile));
        demand.mark_unchanged();
        sink.retry_failed();
        assert!(demand.has_changed().unwrap());
        assert!(sink.wants(tile));
        assert!(!sink.denied());
    }
}
