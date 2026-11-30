//! Camera capture behind a small [`Camera`] trait (feature `camera`).
//!
//! The default implementation uses `nokhwa` with the native backend of each
//! OS (AVFoundation, Media Foundation, V4L2). Frames are decoded to RGB
//! (MJPEG is decoded by nokhwa), expanded to RGBA and converted to I420.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use super::rgba_to_i420;
use super::source::{ErrorFn, FrameOut, sleep_until};
use crate::settings::CameraEntry;

/// A frame source that yields packed RGBA images.
pub trait Camera {
    /// Capture the next frame into `rgba`, returning its size.
    fn next_frame(&mut self, rgba: &mut Vec<u8>) -> Result<(u32, u32), String>;
}

/// Camera settings.
#[derive(Clone, Debug)]
pub struct CameraSettings {
    pub device: u32,
    /// Stable id chosen in the settings; preferred over `device` while that
    /// camera is listed (indexes shift when cameras are plugged in).
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Default for CameraSettings {
    fn default() -> Self {
        Self {
            device: 0,
            id: String::new(),
            width: 1280,
            height: 720,
            fps: 30,
        }
    }
}

/// nokhwa-backed camera. Must be created and used on the same thread.
pub struct NokhwaCamera {
    cam: nokhwa::Camera,
}

impl NokhwaCamera {
    /// Open the device (asks for camera permission on macOS on first use).
    pub fn open(s: &CameraSettings) -> Result<Self, String> {
        Self::open_with_stop(s, &AtomicBool::new(false))
    }

    /// Like [`NokhwaCamera::open`], but gives up waiting for the macOS
    /// permission prompt as soon as `stop` is set (the user stopped the
    /// camera or quit), so the capture thread can be joined promptly.
    pub fn open_with_stop(s: &CameraSettings, stop: &AtomicBool) -> Result<Self, String> {
        use nokhwa::pixel_format::RgbFormat;
        use nokhwa::utils::{
            CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType,
            Resolution,
        };

        #[cfg(target_os = "macos")]
        request_permission(stop)?;
        #[cfg(not(target_os = "macos"))]
        let _ = stop;

        let device = if s.id.is_empty() {
            s.device
        } else {
            match list_cameras() {
                Ok(list) => resolve_index(&list, &s.id, s.device),
                Err(e) => {
                    tracing::debug!(error = %e, "camera list failed; using the index");
                    s.device
                }
            }
        };
        let index = CameraIndex::Index(device);
        let want = CameraFormat::new(
            Resolution::new(s.width, s.height),
            FrameFormat::MJPEG,
            s.fps,
        );
        let cam = nokhwa::Camera::new(
            index.clone(),
            RequestedFormat::new::<RgbFormat>(RequestedFormatType::Closest(want)),
        )
        .or_else(|e| {
            tracing::debug!(error = %e, "closest camera format failed, trying any");
            nokhwa::Camera::new(
                index,
                RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate),
            )
        })
        .map_err(|e| format!("cannot open camera {device}: {e}"))?;
        let mut cam = cam;
        cam.open_stream()
            .map_err(|e| format!("cannot start camera: {e}"))?;
        tracing::info!(format = %cam.camera_format(), name = %cam.info().human_name(), "camera opened");
        Ok(Self { cam })
    }
}

impl Camera for NokhwaCamera {
    fn next_frame(&mut self, rgba: &mut Vec<u8>) -> Result<(u32, u32), String> {
        use nokhwa::pixel_format::RgbFormat;
        let frame = self.cam.frame().map_err(|e| e.to_string())?;
        let img = frame
            .decode_image::<RgbFormat>()
            .map_err(|e| e.to_string())?;
        let (w, h) = (img.width(), img.height());
        rgb_to_rgba(img.as_raw(), rgba);
        Ok((w, h))
    }
}

impl Drop for NokhwaCamera {
    fn drop(&mut self) {
        if let Err(e) = self.cam.stop_stream() {
            tracing::debug!(error = %e, "camera stop failed");
        }
    }
}

/// Cameras the OS reports, with friendly names and stable ids. May be slow
/// on some backends: call it off the UI thread.
pub fn list_cameras() -> Result<Vec<CameraEntry>, String> {
    let list = nokhwa::query(nokhwa::utils::ApiBackend::Auto).map_err(|e| e.to_string())?;
    Ok(list
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let name = c.human_name();
            CameraEntry {
                index: c.index().as_index().unwrap_or(i as u32),
                id: c.misc(),
                name: if name.trim().is_empty() {
                    format!("Camera {}", i + 1)
                } else {
                    name.trim().to_string()
                },
            }
        })
        .collect())
}

/// Index to open: the listed camera with stable `id`, else `fallback`.
pub fn resolve_index(list: &[CameraEntry], id: &str, fallback: u32) -> u32 {
    list.iter()
        .find(|c| !id.is_empty() && c.id == id)
        .map_or(fallback, |c| c.index)
}

#[cfg(target_os = "macos")]
fn request_permission(stop: &AtomicBool) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::RecvTimeoutError;
    if nokhwa::nokhwa_check() {
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    nokhwa::nokhwa_initialize(move |ok| {
        let _ = tx.send(ok);
    });
    let deadline = Instant::now() + std::time::Duration::from_secs(120);
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("camera start cancelled".into());
        }
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(true) => return Ok(()),
            Ok(false) => return Err("camera permission denied".into()),
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(_) => return Err("camera permission request timed out".into()),
        }
    }
}

/// Expand packed RGB24 to RGBA.
pub fn rgb_to_rgba(rgb: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(rgb.len() / 3 * 4);
    for px in rgb.as_chunks::<3>().0 {
        out.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
}

/// Capture loop for [`super::source::LocalVideo::start`]. `open` creates the
/// camera on the capture thread (some backends are not `Send`).
pub fn run<C, F>(open: F, fps: u32, out: FrameOut, stop: Arc<AtomicBool>, on_error: ErrorFn)
where
    C: Camera,
    F: FnOnce() -> Result<C, String>,
{
    let mut cam = match open() {
        Ok(c) => c,
        Err(e) => {
            // Stopped while opening (e.g. permission prompt cancelled): not
            // an error worth showing.
            if !stop.load(std::sync::atomic::Ordering::SeqCst) {
                on_error(e);
            }
            return;
        }
    };
    let mut rgba = Vec::new();
    let mut errors = 0u32;
    let mut next = Instant::now();
    let mut n: u64 = 0;
    loop {
        if !sleep_until(next, &stop) {
            break;
        }
        // Camera reads block until the next frame; the timer only caps the rate.
        match cam.next_frame(&mut rgba) {
            Ok((w, h)) => {
                errors = 0;
                let (w2, h2) = (w & !1, h & !1);
                let buf = if (w2, h2) == (w, h) {
                    rgba_to_i420(&rgba, w, h)
                } else {
                    crop_rgba(&rgba, w, w2, h2).and_then(|c| rgba_to_i420(&c, w2, h2))
                };
                if let Some(buf) = buf {
                    out.push(buf);
                    n += 1;
                }
            }
            Err(e) => {
                errors += 1;
                tracing::debug!(error = %e, "camera frame error");
                if errors >= 30 {
                    on_error(format!("camera stopped: {e}"));
                    break;
                }
            }
        }
        // The rate cap may change while running (settings).
        next += out.interval(fps);
        let now = Instant::now();
        if next < now {
            next = now;
        }
    }
    tracing::info!(frames = n, "camera capture stopped");
}

fn crop_rgba(rgba: &[u8], src_w: u32, w: u32, h: u32) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h as usize {
        let start = y * src_w as usize * 4;
        out.extend_from_slice(rgba.get(start..start + w as usize * 4)?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rgb_expand_and_crop() {
        let mut out = Vec::new();
        rgb_to_rgba(&[1, 2, 3, 4, 5, 6], &mut out);
        assert_eq!(out, vec![1, 2, 3, 255, 4, 5, 6, 255]);
        let img: Vec<u8> = (0..(3 * 3 * 4)).map(|v| v as u8).collect();
        let c = crop_rgba(&img, 3, 2, 2).unwrap();
        assert_eq!(c.len(), 16);
        assert_eq!(&c[8..12], &img[12..16]);
    }

    #[test]
    fn camera_by_stable_id() {
        let list = vec![
            CameraEntry {
                index: 0,
                id: "built-in".into(),
                name: "FaceTime HD".into(),
            },
            CameraEntry {
                index: 1,
                id: "usb-1".into(),
                name: "USB cam".into(),
            },
        ];
        assert_eq!(resolve_index(&list, "usb-1", 0), 1);
        assert_eq!(resolve_index(&list, "gone", 3), 3);
        assert_eq!(resolve_index(&list, "", 1), 1);
    }

    struct FakeCam(u32);
    impl Camera for FakeCam {
        fn next_frame(&mut self, rgba: &mut Vec<u8>) -> Result<(u32, u32), String> {
            self.0 += 1;
            if self.0 > 3 {
                return Err("unplugged".into());
            }
            rgba.clear();
            rgba.resize(5 * 3 * 4, 128);
            Ok((5, 3))
        }
    }

    #[tokio::test]
    async fn run_loop_reports_persistent_errors() {
        use livekit::webrtc::prelude::VideoResolution;
        use livekit::webrtc::video_source::native::NativeVideoSource;
        let src = NativeVideoSource::new(
            VideoResolution {
                width: 4,
                height: 2,
            },
            false,
        );
        let out = FrameOut::new(
            src,
            mvid_proto::StreamKind::Camera,
            None,
            Duration::from_millis(1),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let err = Arc::new(parking_lot::Mutex::new(None));
        let e2 = err.clone();
        run(
            || Ok(FakeCam(0)),
            60,
            out,
            stop,
            Arc::new(move |e| *e2.lock() = Some(e)),
        );
        assert!(err.lock().as_deref().unwrap_or("").contains("unplugged"));
    }
}
