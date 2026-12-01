//! Windows: list the monitors and windows a screen share can show, with
//! thumbnails, for mvid's picker (`capture_source`).
//!
//! Windows are filtered the way capture pickers usually do: visible,
//! titled, not owned, not tool windows, not cloaked (other virtual desktops,
//! suspended UWP apps), not the shell's desktop/taskbar. Thumbnails come from
//! GDI (StretchBlt of the screen for monitors, `PrintWindow` with
//! `PW_RENDERFULLCONTENT` for windows), not from a capture session, so
//! listing never shows the capture border.

use std::ffi::c_void;

use ::windows::Win32::Foundation::{HWND, LPARAM, RECT};
use ::windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use ::windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC, GetMonitorInfoW, HALFTONE,
    HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO, MONITORINFOEXW, ReleaseDC, SRCCOPY, SelectObject,
    SetStretchBltMode, StretchBlt,
};
use ::windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use ::windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use ::windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, MONITORINFOF_PRIMARY,
    WS_EX_TOOLWINDOW,
};
use ::windows::core::BOOL;

use super::capture_source::{ScreenSource, SourceInfo, THUMB_MAX, Thumbnail, thumb_size};

/// `PW_RENDERFULLCONTENT`: let DWM render the window (GPU-drawn content).
const PW_RENDERFULLCONTENT: u32 = 2;

pub fn list_sources() -> Vec<SourceInfo> {
    let mut out = monitors();
    out.extend(windows());
    out
}

fn wide(s: &[u16]) -> String {
    let end = s.iter().position(|c| *c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

// ---------------------------------------------------------------- monitors

unsafe extern "system" fn monitor_cb(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    // SAFETY: `data` is the &mut Vec passed to EnumDisplayMonitors below.
    let v = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
    v.push(m);
    true.into()
}

fn monitors() -> Vec<SourceInfo> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only pushes into `handles`, alive for the call.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(monitor_cb),
            LPARAM(&mut handles as *mut Vec<HMONITOR> as isize),
        );
    }
    let mut out = Vec::new();
    for (i, m) in handles.into_iter().enumerate() {
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: correctly sized MONITORINFOEXW.
        if !unsafe { GetMonitorInfoW(m, &mut mi as *mut _ as *mut MONITORINFO) }.as_bool() {
            continue;
        }
        let r = mi.monitorInfo.rcMonitor;
        let (w, h) = (
            (r.right - r.left).max(0) as u32,
            (r.bottom - r.top).max(0) as u32,
        );
        let primary = mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
        let title = format!("Screen {}{}", i + 1, if primary { " (main)" } else { "" });
        out.push(SourceInfo {
            source: ScreenSource::Monitor {
                handle: m.0 as isize,
                primary,
            },
            title,
            program: String::new(),
            width: w,
            height: h,
            thumbnail: screen_thumbnail(r),
        });
    }
    // Main screen first.
    out.sort_by_key(|s| !s.source.is_primary());
    out
}

// ----------------------------------------------------------------- windows

unsafe extern "system" fn window_cb(hwnd: HWND, data: LPARAM) -> BOOL {
    // SAFETY: `data` is the &mut Vec passed to EnumWindows below.
    let v = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
    v.push(hwnd);
    true.into()
}

/// Whether `hwnd` is a window people would want to share.
fn shareable(hwnd: HWND) -> bool {
    // SAFETY: read-only queries on a window handle (may be stale: they then
    // fail, and the window is skipped).
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid()) {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return false;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut class);
        let class = String::from_utf16_lossy(&class[..n.max(0) as usize]);
        !matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        )
    }
}

fn program_name(pid: u32) -> String {
    // SAFETY: query-limited handle, closed below; the buffer is sized.
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_WIN32,
            ::windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = ::windows::Win32::Foundation::CloseHandle(h);
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_string()
    }
}

fn windows() -> Vec<SourceInfo> {
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `handles`, alive for the call.
    unsafe {
        let _ = EnumWindows(
            Some(window_cb),
            LPARAM(&mut handles as *mut Vec<HWND> as isize),
        );
    }
    let mut out = Vec::new();
    for hwnd in handles {
        if !shareable(hwnd) {
            continue;
        }
        let mut title = [0u16; 512];
        // SAFETY: sized buffer.
        let n = unsafe { GetWindowTextW(hwnd, &mut title) };
        if n <= 0 {
            continue;
        }
        let title = String::from_utf16_lossy(&title[..n as usize]);
        let mut pid = 0u32;
        // SAFETY: plain query.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let mut r = RECT::default();
        // SAFETY: plain query.
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            continue;
        }
        let (w, h) = (
            (r.right - r.left).max(0) as u32,
            (r.bottom - r.top).max(0) as u32,
        );
        if w < 2 || h < 2 {
            continue;
        }
        // SAFETY: plain query.
        let minimized = unsafe { IsIconic(hwnd) }.as_bool();
        out.push(SourceInfo {
            source: ScreenSource::Window {
                handle: hwnd.0 as isize,
                pid,
            },
            title: if minimized {
                format!("{title} (minimized)")
            } else {
                title
            },
            program: program_name(pid),
            width: w,
            height: h,
            thumbnail: if minimized {
                None
            } else {
                window_thumbnail(hwnd, w, h)
            },
        });
    }
    out
}

// -------------------------------------------------------------- thumbnails

/// A top-down 32-bit DIB selected into its own memory DC.
struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl Dib {
    fn new(reference: HDC, width: u32, height: u32) -> Option<Self> {
        // SAFETY: standard DIB section creation; freed in Drop.
        unsafe {
            let dc = CreateCompatibleDC(Some(reference));
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap.into());
            Some(Self {
                dc,
                bitmap,
                old,
                bits: bits as *mut u8,
                width,
                height,
            })
        }
    }

    /// The picture as RGBA (opaque).
    fn rgba(&self) -> Vec<u8> {
        let n = (self.width * self.height * 4) as usize;
        // SAFETY: the DIB holds width*height 32-bit pixels while alive.
        let bgra = unsafe { std::slice::from_raw_parts(self.bits, n) };
        let mut out = Vec::with_capacity(n);
        for px in bgra.as_chunks::<4>().0 {
            out.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
        out
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        // SAFETY: undo `new` in reverse.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Scale `src` (its full size) into a new thumbnail-sized DIB.
fn shrink(src_dc: HDC, x: i32, y: i32, w: u32, h: u32, flags: u32) -> Option<Thumbnail> {
    let (tw, th) = thumb_size(w, h, THUMB_MAX);
    let thumb = Dib::new(src_dc, tw, th)?;
    // SAFETY: both DCs are valid for the call.
    let ok = unsafe {
        SetStretchBltMode(thumb.dc, HALFTONE);
        StretchBlt(
            thumb.dc,
            0,
            0,
            tw as i32,
            th as i32,
            Some(src_dc),
            x,
            y,
            w as i32,
            h as i32,
            ::windows::Win32::Graphics::Gdi::ROP_CODE(flags),
        )
        .as_bool()
    };
    ok.then(|| Thumbnail {
        width: tw,
        height: th,
        rgba: thumb.rgba(),
    })
}

fn screen_thumbnail(r: RECT) -> Option<Thumbnail> {
    let (w, h) = (
        (r.right - r.left).max(0) as u32,
        (r.bottom - r.top).max(0) as u32,
    );
    if w == 0 || h == 0 {
        return None;
    }
    // SAFETY: the screen DC is released below.
    unsafe {
        let screen = GetDC(None);
        let t = shrink(screen, r.left, r.top, w, h, SRCCOPY.0 | CAPTUREBLT.0);
        ReleaseDC(None, screen);
        t
    }
}

fn window_thumbnail(hwnd: HWND, w: u32, h: u32) -> Option<Thumbnail> {
    // Very large windows would need a huge DIB: skip the picture.
    if u64::from(w) * u64::from(h) > 8192 * 8192 {
        return None;
    }
    // SAFETY: the screen DC is released below; `full` is dropped first.
    unsafe {
        let screen = GetDC(None);
        let t = Dib::new(screen, w, h).and_then(|full| {
            if !PrintWindow(hwnd, full.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool() {
                return None;
            }
            shrink(full.dc, 0, 0, w, h, SRCCOPY.0)
        });
        ReleaseDC(None, screen);
        t
    }
}
