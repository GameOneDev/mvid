//! Windows screen capture for advanced-color desktops (HDR, or Windows 11
//! "Automatic color management" on an SDR monitor).
//!
//! With advanced color active, DWM composes the desktop in linear FP16
//! (scRGB). libwebrtc's capturers ask for 8-bit BGRA, and Windows' conversion
//! into that comes out far too dark. Here Windows Graphics Capture delivers
//! `R16G16B16A16Float` frames instead, and every channel is mapped to SDR
//! sRGB on the CPU through a 64 Ki-entry table: scRGB 1.0 is 80 nits, the
//! monitor's SDR white (`DISPLAYCONFIG_SDR_WHITE_LEVEL`) becomes 1.0, brighter
//! HDR content clips, then the sRGB curve. The BGRA result goes through the
//! same [`bgra_to_i420`] path as libwebrtc frames.
//!
//! Used when [`wanted`] says so (advanced color on the captured monitor, or
//! `MVID_SCREEN_CAPTURE=wgc`), and for any source picked other than the main
//! screen (another monitor or one window), in 8-bit BGRA when the monitor
//! has no advanced color. A main-screen share without advanced color keeps
//! libwebrtc's capturer; `MVID_SCREEN_CAPTURE=webrtc` forces it there.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ::windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use ::windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use ::windows::Graphics::DirectX::DirectXPixelFormat;
use ::windows::Graphics::SizeInt32;
use ::windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use ::windows::Win32::Foundation::{ERROR_SUCCESS, HMODULE, HWND, POINT};
use ::windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use ::windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use ::windows::Win32::Graphics::Dxgi::IDXGIDevice;
use ::windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow,
};
use ::windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use ::windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use ::windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use ::windows::Win32::UI::WindowsAndMessaging::IsWindow;
use ::windows::core::Interface;
use std::ffi::c_void;

use super::bgra_to_i420;
use super::capture_source::ScreenSource;
use super::source::{ErrorFn, FrameOut, sleep_until};

/// scRGB value of SDR white when the display reports no white level.
const DEFAULT_SDR_WHITE: f32 = 1.0;
/// Re-send the last frame this often while the screen does not change (WGC
/// only delivers frames on change; viewers joining later need pictures).
const REPEAT_IDLE: Duration = Duration::from_millis(500);

/// Advanced-color state of a monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorInfo {
    /// HDR, or Automatic color management (wide color enforced).
    pub advanced: bool,
    /// scRGB value of SDR white (1.0 = 80 nits).
    pub sdr_white: f32,
}

/// Color mode of the captured monitor for a capture that converts on the
/// GPU (`gpu_screen_win`), or `None` when `MVID_SCREEN_CAPTURE=webrtc` asks
/// for libwebrtc's capturer (main screen only: other sources have no
/// libwebrtc path).
pub fn capture_color(source: Option<ScreenSource>) -> Option<ColorInfo> {
    let forced = std::env::var("MVID_SCREEN_CAPTURE").unwrap_or_default();
    if forced.eq_ignore_ascii_case("webrtc") && source.is_none_or(|s| s.is_primary()) {
        return None;
    }
    let info = color_info(target_monitor(source)).unwrap_or(ColorInfo {
        advanced: false,
        sdr_white: DEFAULT_SDR_WHITE,
    });
    tracing::info!(?info, "screen color mode");
    Some(info)
}

/// Whether to capture `source` with this module instead of libwebrtc, and
/// the color info of its monitor.
pub fn wanted(source: Option<ScreenSource>) -> Option<ColorInfo> {
    let forced = std::env::var("MVID_SCREEN_CAPTURE").unwrap_or_default();
    let info = color_info(target_monitor(source));
    tracing::info!(?info, forced = %forced, "screen color mode");
    let plain = ColorInfo {
        advanced: false,
        sdr_white: DEFAULT_SDR_WHITE,
    };
    if source.is_some_and(|s| !s.is_primary()) {
        // libwebrtc only captures the main screen here.
        return Some(info.unwrap_or(plain));
    }
    match forced.to_ascii_lowercase().as_str() {
        "webrtc" => None,
        "wgc" => Some(info.unwrap_or(ColorInfo {
            advanced: true,
            ..plain
        })),
        _ => info.filter(|i| i.advanced),
    }
}

pub(super) fn primary_monitor() -> HMONITOR {
    // SAFETY: plain query.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

/// The monitor `source` is on (a window: the one showing most of it).
pub(super) fn target_monitor(source: Option<ScreenSource>) -> HMONITOR {
    match source {
        None => primary_monitor(),
        Some(ScreenSource::Monitor { handle, .. }) => HMONITOR(handle as *mut c_void),
        // SAFETY: plain query (a stale handle gives the nearest monitor).
        Some(ScreenSource::Window { handle, .. }) => unsafe {
            MonitorFromWindow(HWND(handle as *mut c_void), MONITOR_DEFAULTTONEAREST)
        },
    }
}

/// A capture item for `source` (`None`: the main screen).
pub(super) fn capture_item(
    source: Option<ScreenSource>,
) -> ::windows::core::Result<GraphicsCaptureItem> {
    let interop = ::windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // SAFETY: documented interop calls on monitor/window handles.
    unsafe {
        match source {
            Some(ScreenSource::Window { handle, .. }) => {
                interop.CreateForWindow(HWND(handle as *mut c_void))
            }
            other => interop.CreateForMonitor(target_monitor(other)),
        }
    }
}

/// The shared window no longer exists.
pub(super) fn source_gone(source: Option<ScreenSource>) -> bool {
    match source {
        // SAFETY: plain query.
        Some(ScreenSource::Window { handle, .. }) => unsafe {
            !IsWindow(Some(HWND(handle as *mut c_void))).as_bool()
        },
        _ => false,
    }
}

/// Message when the shared window was closed.
pub(super) const WINDOW_CLOSED: &str = "The shared window was closed.";

/// Advanced color and SDR white level of `monitor`, via the DisplayConfig
/// path whose source is its GDI device.
fn color_info(monitor: HMONITOR) -> Option<ColorInfo> {
    // SAFETY: documented DisplayConfig / monitor queries on correctly sized,
    // zero-initialised structures with their headers filled in.
    unsafe {
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
            return None;
        }
        let gdi_name = mi.szDevice;

        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        paths.truncate(np as usize);

        for p in &paths {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: p.sourceInfo.adapterId,
                    id: p.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0
                || !same_wide(&src.viewGdiDeviceName, &gdi_name)
            {
                continue;
            }
            let mut color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut color.header) != 0 {
                return None;
            }
            // Bits: 0 supported, 1 enabled (HDR), 2 wide color enforced
            // (Automatic color management), 3 force disabled.
            let bits = color.Anonymous.value;
            let advanced = bits & 0b0110 != 0 && bits & 0b1000 == 0;

            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                SDRWhiteLevel: 0,
            };
            // SDRWhiteLevel: 1000 = 80 nits = scRGB 1.0.
            let sdr_white =
                if DisplayConfigGetDeviceInfo(&mut white.header) == 0 && white.SDRWhiteLevel > 0 {
                    white.SDRWhiteLevel as f32 / 1000.0
                } else {
                    DEFAULT_SDR_WHITE
                };
            return Some(ColorInfo {
                advanced,
                sdr_white,
            });
        }
        None
    }
}

/// NUL-terminated UTF-16 strings equal.
fn same_wide(a: &[u16], b: &[u16]) -> bool {
    let end = |s: &[u16]| s.iter().position(|c| *c == 0).unwrap_or(s.len());
    a[..end(a)] == b[..end(b)]
}

/// IEEE half-precision bits to f32.
fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = i32::from((h >> 10) & 0x1f);
    let man = f32::from(h & 0x3ff);
    match exp {
        0 => sign * man * (2.0f32).powi(-24),
        31 => {
            if man == 0.0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => sign * (1.0 + man / 1024.0) * (2.0f32).powi(exp - 15),
    }
}

/// Linear [0, 1] to 8-bit sRGB.
fn srgb_encode(v: f32) -> u8 {
    let v = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
    let e = if v <= 0.003_130_8 {
        12.92 * v
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (e * 255.0 + 0.5) as u8
}

/// Half-float scRGB channel -> 8-bit SDR sRGB, for every half value.
fn build_lut(sdr_white: f32) -> Vec<u8> {
    let white = if sdr_white.is_finite() && sdr_white > 0.0 {
        sdr_white
    } else {
        DEFAULT_SDR_WHITE
    };
    (0..=u16::MAX)
        .map(|h| srgb_encode(f16_to_f32(h) / white))
        .collect()
}

/// Convert `h` rows of RGBA half-float pixels (`src_pitch` bytes apart) to
/// tightly packed BGRA8 in `dst`.
fn convert_rows(src: &[u8], src_pitch: usize, w: usize, h: usize, lut: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    dst.reserve(w * h * 4);
    for row in src.chunks(src_pitch).take(h) {
        for px in row[..w * 8].as_chunks::<8>().0 {
            let ch = |i: usize| lut[usize::from(u16::from_le_bytes([px[i], px[i + 1]]))];
            dst.extend_from_slice(&[ch(4), ch(2), ch(0), 255]);
        }
    }
}

fn pool_format(hdr: bool) -> DirectXPixelFormat {
    if hdr {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

/// Copy `h` rows of BGRA8 (`src_pitch` bytes apart) tightly into `dst`.
fn copy_rows(src: &[u8], src_pitch: usize, w: usize, h: usize, dst: &mut Vec<u8>) {
    dst.clear();
    dst.reserve(w * h * 4);
    for row in src.chunks(src_pitch).take(h) {
        dst.extend_from_slice(&row[..w * 4]);
    }
}

/// An open Windows Graphics Capture session of a monitor or window
/// (FP16 tone-mapped on the CPU with advanced color, else BGRA8).
pub struct HdrCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    rt_device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    /// FP16 (advanced color): `lut` maps it to SDR. Else BGRA8.
    hdr: bool,
    lut: Vec<u8>,
    source: Option<ScreenSource>,
    /// Last field: dropped after every COM object above.
    _com: ComGuard,
}

/// COM initialised on this thread (MTA); uninitialised on drop.
struct ComGuard(bool);

impl ComGuard {
    fn new() -> Self {
        // SAFETY: balanced by CoUninitialize in Drop when it succeeded.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

impl HdrCapture {
    /// Open a capture of `source` (`None`: the main screen). Call
    /// [`HdrCapture::run`] on the same thread.
    pub fn open(
        source: Option<ScreenSource>,
        info: ColorInfo,
        include_cursor: bool,
    ) -> Result<Self, String> {
        // On error the guard drops after open_inner's COM objects.
        let com = ComGuard::new();
        Self::open_inner(source, info, include_cursor, com).map_err(|e| e.to_string())
    }

    fn open_inner(
        source: Option<ScreenSource>,
        info: ColorInfo,
        include_cursor: bool,
        com: ComGuard,
    ) -> ::windows::core::Result<Self> {
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(::windows::core::Error::from_hresult(
                ::windows::Win32::Foundation::E_NOTIMPL,
            ));
        }
        // SAFETY: documented D3D11 / WinRT interop calls.
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.ok_or_else(no_object)?;
            let context: ID3D11DeviceContext = context.ok_or_else(no_object)?;
            let dxgi: IDXGIDevice = device.cast()?;
            let rt_device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;

            let item = capture_item(source)?;
            let size = item.Size()?;
            let hdr = info.advanced;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &rt_device,
                pool_format(hdr),
                3,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(include_cursor);
            // Windows 11 only; the yellow border stays on Windows 10.
            let _ = session.SetIsBorderRequired(false);
            super::gpu_screen_win::allow_full_rate(&session);
            session.StartCapture()?;
            tracing::info!(
                w = size.Width,
                h = size.Height,
                sdr_white = info.sdr_white,
                hdr,
                window = matches!(source, Some(ScreenSource::Window { .. })),
                "screen capture: Windows Graphics Capture"
            );
            Ok(Self {
                device,
                context,
                rt_device,
                pool,
                session,
                size,
                hdr,
                lut: if hdr {
                    build_lut(info.sdr_white)
                } else {
                    Vec::new()
                },
                source,
                _com: com,
            })
        }
    }

    /// Capture loop (same contract as libwebrtc's in `screen.rs`).
    pub fn run(mut self, fps: u32, out: FrameOut, stop: Arc<AtomicBool>, on_error: ErrorFn) {
        let mut staging: Option<(ID3D11Texture2D, u32, u32)> = None;
        let mut bgra: Vec<u8> = Vec::new();
        let mut last: Option<(u32, u32)> = None;
        let mut last_push = Instant::now();
        let mut frames = 0u64;
        let mut next = Instant::now();
        let mut checked = Instant::now();
        loop {
            if !sleep_until(next, &stop) {
                break;
            }
            if checked.elapsed() >= Duration::from_secs(1) {
                checked = Instant::now();
                if source_gone(self.source) {
                    on_error(WINDOW_CLOSED.into());
                    break;
                }
            }
            next += out.interval(fps);
            let now = Instant::now();
            if next < now {
                next = now;
            }

            // Newest frame only; older ones are dropped.
            let mut newest = None;
            while let Ok(f) = self.pool.TryGetNextFrame() {
                newest = Some(f);
            }
            match newest {
                Some(frame) => match self.read_frame(&frame, &mut staging, &mut bgra) {
                    Ok(Some(wh)) => last = Some(wh),
                    Ok(None) => continue,
                    Err(e) => {
                        tracing::warn!(error = %e, "screen capture frame failed");
                        on_error(format!("screen capture failed ({e})"));
                        break;
                    }
                },
                None if last.is_some() && last_push.elapsed() >= REPEAT_IDLE => {}
                None => continue,
            }
            let Some((w, h)) = last else { continue };
            // I420 needs even dimensions; bgra is tightly packed at width w.
            let (ew, eh) = (w & !1, h & !1);
            if ew == 0 || eh == 0 {
                continue;
            }
            if let Some(buf) = bgra_to_i420(&bgra, w * 4, ew, eh) {
                if frames == 0 {
                    tracing::info!(w = ew, h = eh, "first screen frame");
                }
                frames += 1;
                last_push = Instant::now();
                out.push(buf);
            }
        }
        tracing::info!(frames, "screen capture stopped");
    }

    /// Copy `frame` to the CPU and convert it into `bgra`. `Ok(None)`: the
    /// monitor size changed (pool recreated; wait for the next frame).
    fn read_frame(
        &mut self,
        frame: &::windows::Graphics::Capture::Direct3D11CaptureFrame,
        staging: &mut Option<(ID3D11Texture2D, u32, u32)>,
        bgra: &mut Vec<u8>,
    ) -> ::windows::core::Result<Option<(u32, u32)>> {
        let content = frame.ContentSize()?;
        if content.Width != self.size.Width || content.Height != self.size.Height {
            self.size = content;
            *staging = None;
            self.pool
                .Recreate(&self.rt_device, pool_format(self.hdr), 3, content)?;
            return Ok(None);
        }
        // SAFETY: documented D3D11 calls; the mapped pointer is read only
        // within RowPitch * height bytes and before Unmap.
        unsafe {
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let tex: ID3D11Texture2D = access.GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            let fresh =
                !matches!(staging, Some((_, w, h)) if *w == desc.Width && *h == desc.Height);
            if fresh {
                let sdesc = D3D11_TEXTURE2D_DESC {
                    MipLevels: 1,
                    ArraySize: 1,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    ..desc
                };
                let mut t = None;
                self.device.CreateTexture2D(&sdesc, None, Some(&mut t))?;
                *staging = Some((t.ok_or_else(no_object)?, desc.Width, desc.Height));
            }
            let Some((st, _, _)) = staging.as_ref() else {
                return Ok(None);
            };
            self.context.CopyResource(st, &tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(st, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let w = (content.Width.max(0) as u32).min(desc.Width);
            let h = (content.Height.max(0) as u32).min(desc.Height);
            let pitch = mapped.RowPitch as usize;
            let bpp = if self.hdr { 8 } else { 4 };
            if !mapped.pData.is_null() && pitch >= w as usize * bpp && h > 0 {
                let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h as usize);
                if self.hdr {
                    convert_rows(src, pitch, w as usize, h as usize, &self.lut, bgra);
                } else {
                    copy_rows(src, pitch, w as usize, h as usize, bgra);
                }
            }
            self.context.Unmap(st, 0);
            Ok(Some((w, h)))
        }
    }
}

impl Drop for HdrCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn no_object() -> ::windows::core::Error {
    ::windows::core::Error::from_hresult(::windows::Win32::Foundation::E_POINTER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_floats() {
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0xbc00), -1.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        assert_eq!(f16_to_f32(0x4000), 2.0);
    }

    #[test]
    fn lut_maps_sdr_white_to_full_and_clips() {
        let lut = build_lut(1.0);
        assert_eq!(lut[0x3c00], 255); // 1.0 = SDR white
        assert_eq!(lut[0x4000], 255); // brighter clips
        assert_eq!(lut[0x0000], 0);
        assert_eq!(lut[0xbc00], 0); // negative
        assert_eq!(lut[0x3800], 188); // linear 0.5 -> sRGB 188
        let lut = build_lut(2.0); // white raised to 160 nits
        assert_eq!(lut[0x4000], 255);
        assert_eq!(lut[0x3c00], 188);
    }

    #[test]
    fn rows_to_bgra() {
        // One pixel R=1.0, G=0.5, B=0, A=1, row pitch padded to 16 bytes.
        let mut src = Vec::new();
        for h in [0x3c00u16, 0x3800, 0x0000, 0x3c00] {
            src.extend_from_slice(&h.to_le_bytes());
        }
        src.extend_from_slice(&[0xee; 8]);
        let mut out = Vec::new();
        convert_rows(&src, 16, 1, 1, &build_lut(1.0), &mut out);
        assert_eq!(out, vec![0, 188, 255, 255]);
    }

    #[test]
    fn bgra_rows_drop_padding() {
        let src = [1, 2, 3, 4, 9, 9, 5, 6, 7, 8, 9, 9];
        let mut out = Vec::new();
        copy_rows(&src, 6, 1, 2, &mut out);
        assert_eq!(out, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
