//! What a screen share shows: a monitor or one window, chosen in mvid's own
//! picker where the OS has none mvid can use (Windows). macOS uses the
//! system picker; Linux the desktop portal (Wayland) or the primary screen.

/// A shareable monitor or window. Handles are the OS's (Windows `HMONITOR` /
/// `HWND` as integers); they are only valid while the monitor or window
/// exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenSource {
    Monitor { handle: isize, primary: bool },
    Window { handle: isize, pid: u32 },
}

impl ScreenSource {
    /// The primary monitor (what a share without a choice shows).
    pub fn is_primary(&self) -> bool {
        matches!(self, ScreenSource::Monitor { primary: true, .. })
    }
}

/// A source picked to share, with the name shown while it is shared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenChoice {
    pub source: ScreenSource,
    pub title: String,
}

impl ScreenChoice {
    /// What computer audio goes with it: a window shares only its program's
    /// audio, a monitor everything (except Mumble and mvid).
    pub fn audio_selection(&self) -> super::audio_capture::ShareSelection {
        match self.source {
            ScreenSource::Window { pid, .. } if pid != 0 => {
                super::audio_capture::ShareSelection::Apps { pids: vec![pid] }
            }
            _ => super::audio_capture::ShareSelection::Display,
        }
    }
}

/// A small RGBA picture of a source.
#[derive(Clone, Debug)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// One entry of the picker.
#[derive(Clone, Debug)]
pub struct SourceInfo {
    pub source: ScreenSource,
    /// Monitor name ("Screen 1 (primary)") or window title.
    pub title: String,
    /// The program of a window ("firefox.exe"), empty for monitors.
    pub program: String,
    /// Size in pixels.
    pub width: u32,
    pub height: u32,
    pub thumbnail: Option<Thumbnail>,
}

/// Longest side of a thumbnail.
pub const THUMB_MAX: u32 = 320;

/// Whether mvid shows its own picker on this platform.
pub fn picker_supported() -> bool {
    cfg!(target_os = "windows")
}

/// Monitors (first) and windows that can be shared, with thumbnails.
/// Slow-ish (tens of ms per window): call off the UI thread.
pub fn list_sources() -> Vec<SourceInfo> {
    #[cfg(target_os = "windows")]
    return super::capture_sources_win::list_sources();
    #[cfg(not(target_os = "windows"))]
    Vec::new()
}

/// Fit `w`x`h` into a `max`x`max` box (aspect kept, at least 1x1).
pub fn thumb_size(w: u32, h: u32, max: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (1, 1);
    }
    if w >= h {
        (
            max,
            (u64::from(h) * u64::from(max) / u64::from(w)).max(1) as u32,
        )
    } else {
        (
            (u64::from(w) * u64::from(max) / u64::from(h)).max(1) as u32,
            max,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnails_keep_aspect() {
        assert_eq!(thumb_size(3440, 1440, 320), (320, 133));
        assert_eq!(thumb_size(1080, 1920, 320), (180, 320));
        assert_eq!(thumb_size(0, 10, 320), (1, 1));
        assert_eq!(thumb_size(5000, 1, 320), (320, 1));
    }

    #[test]
    fn primary() {
        assert!(
            ScreenSource::Monitor {
                handle: 1,
                primary: true
            }
            .is_primary()
        );
        assert!(!ScreenSource::Window { handle: 1, pid: 2 }.is_primary());
    }
}
