//! Screen capture via libwebrtc's `DesktopCapturer`.
//!
//! * macOS: ScreenCaptureKit with the system picker (the user chooses a
//!   display, window or application in a system sheet; needs Screen Recording
//!   permission).
//! * Windows: the primary screen (first source). With HDR or Automatic
//!   color management on, `screen_wgc` captures instead (see there).
//! * Linux: X11, or the XDG desktop portal on Wayland (`glib-main-loop`).
//!
//! `capture_frame()` is driven by our own timer at `fps`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use livekit::webrtc::desktop_capturer::{
    CaptureError, DesktopCaptureSourceType, DesktopCapturer, DesktopCapturerOptions,
};

use super::bgra_to_i420;
use super::source::{ErrorFn, FrameOut, sleep_until};

/// Screen capture settings.
#[derive(Clone, Debug)]
pub struct ScreenCapture {
    pub fps: u32,
    pub include_cursor: bool,
    /// What to show (mvid's picker, Windows); `None`: the main screen (or
    /// the system picker on macOS).
    pub source: Option<super::capture_source::ScreenSource>,
}

impl ScreenCapture {
    /// Capture loop for [`super::source::LocalVideo::start`]. Calls `on_error`
    /// and returns on a permanent failure.
    pub fn run(self, out: FrameOut, stop: Arc<AtomicBool>, on_error: ErrorFn) {
        // Windows with HDR or Automatic color management: libwebrtc's 8-bit
        // capture comes out far too dark; capture FP16 and map it to SDR.
        // Windows with GPU encoding: capture, convert and encode on the GPU.
        #[cfg(target_os = "windows")]
        if out.is_pre_encoded()
            && let Some(color) = super::screen_wgc::capture_color(self.source)
        {
            match super::gpu_screen_win::run(
                self.source,
                color,
                self.include_cursor,
                self.fps,
                out.clone(),
                stop.clone(),
                on_error.clone(),
            ) {
                Ok(()) => return,
                Err(e) => tracing::warn!(
                    error = %e,
                    "GPU screen pipeline unavailable; capturing on the CPU"
                ),
            }
        }
        #[cfg(target_os = "windows")]
        if let Some(info) = super::screen_wgc::wanted(self.source) {
            match super::screen_wgc::HdrCapture::open(self.source, info, self.include_cursor) {
                Ok(c) => {
                    c.run(self.fps, out, stop, on_error);
                    return;
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    "Windows Graphics Capture unavailable; using libwebrtc"
                ),
            }
        }
        // libwebrtc only captures the main screen here.
        if self.source.is_some_and(|s| !s.is_primary()) {
            on_error("This screen or window cannot be captured on this computer.".into());
            return;
        }

        // macOS: `Generic` builds `CreateGenericCapturerSck`, whose system
        // picker offers displays, windows and applications (`Screen` offers
        // displays only). What the user picks is observed separately by
        // `audio_capture::macos::watch_picker` to choose the audio scope.
        //
        // The generic SCK capturer only exists with the picker (macOS 14+);
        // below that `CreateGenericCapturer` returns null, so fall back to the
        // display capturer there (screen audio is unavailable anyway: Core
        // Audio taps need 14.2, and `watch_picker` reports that).
        #[cfg(target_os = "macos")]
        let kind = if objc2::runtime::AnyClass::get(c"SCContentSharingPicker").is_some() {
            DesktopCaptureSourceType::Generic
        } else {
            DesktopCaptureSourceType::Screen
        };
        #[cfg(not(target_os = "macos"))]
        let kind = DesktopCaptureSourceType::Screen;
        let mut opts = DesktopCapturerOptions::new(kind);
        opts.set_include_cursor(self.include_cursor);
        #[cfg(target_os = "macos")]
        opts.set_sck_system_picker(true);

        let Some(mut capturer) = DesktopCapturer::new(opts) else {
            on_error("screen capture is not available (permission denied?)".into());
            return;
        };

        // With the macOS system picker no source is selected up front.
        #[cfg(target_os = "macos")]
        let source = None;
        #[cfg(not(target_os = "macos"))]
        let source = {
            let list = capturer.get_source_list();
            for s in &list {
                tracing::debug!(source = %s, "capture source");
            }
            list.into_iter().next()
        };

        let failed = Arc::new(AtomicBool::new(false));
        let frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
        {
            let failed = failed.clone();
            let frames = frames.clone();
            let on_error = on_error.clone();
            let out = out.clone();
            // Runs on a libwebrtc thread: never let a panic unwind into C++.
            capturer.start_capture(source, move |res| {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match res {
                    Ok(frame) => {
                        let (w, h) = (frame.width(), frame.height());
                        if w <= 0 || h <= 0 {
                            return;
                        }
                        // I420 needs even dimensions for clean chroma; crop one
                        // pixel if needed.
                        let (w, h) = ((w as u32) & !1, (h as u32) & !1);
                        if let Some(buf) = bgra_to_i420(frame.data(), frame.stride(), w, h) {
                            if frames.fetch_add(1, Ordering::Relaxed) == 0 {
                                tracing::info!(w, h, "first screen frame");
                            }
                            out.push(buf);
                        }
                    }
                    Err(CaptureError::Temporary) => {}
                    Err(CaptureError::Permanent) => {
                        if !failed.swap(true, Ordering::SeqCst) {
                            on_error(
                                "screen capture failed (permission denied or source closed)".into(),
                            );
                        }
                    }
                }));
                if r.is_err() {
                    tracing::error!("panic in screen capture callback");
                }
            });
        }

        let mut next = Instant::now();
        while !failed.load(Ordering::SeqCst) {
            if !sleep_until(next, &stop) {
                break;
            }
            capturer.capture_frame();
            // The rate cap may change while running (settings).
            next += out.interval(self.fps);
            let now = Instant::now();
            if next < now {
                next = now;
            }
        }
        tracing::info!(
            frames = frames.load(Ordering::Relaxed),
            "screen capture stopped"
        );
    }
}
