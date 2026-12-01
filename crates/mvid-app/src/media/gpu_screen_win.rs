//! Windows screen sharing that stays on the GPU from capture to encoder.
//!
//! ```text
//! Windows Graphics Capture (BGRA8, or FP16 scRGB with advanced color)
//!   -> copy into our texture
//!   -> FP16 only: pixel shader, scRGB -> SDR sRGB BGRA8 (same maths as
//!      `screen_wgc`'s CPU table: SDR white -> 1.0, clip, sRGB curve)
//!   -> D3D11 video processor: BGRA -> NV12 (BT.601 limited), scaled to the
//!      stream's height cap, into a small ring of textures
//!   -> Media Foundation hardware H.264 encoder reading those textures
//!      (`HwEncoder::open_d3d`, shared multithread-protected device)
//!   -> access units to the pre-encoded libwebrtc source
//! ```
//!
//! Captures the main screen, another monitor or one window
//! (`capture_source`). Only the local preview leaves the GPU: about every 100 ms one NV12 frame
//! is copied back. Used for pre-encoded screen sources (GPU encoding on);
//! any failure while opening returns `Err` and the caller falls back to the
//! CPU paths (`screen_wgc` / libwebrtc capture + `FrameOut` encoding).

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ::windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use ::windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use ::windows::Graphics::DirectX::DirectXPixelFormat;
use ::windows::Graphics::SizeInt32;
use ::windows::Win32::Foundation::HMODULE;
use ::windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use ::windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
};
use ::windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BIND_VIDEO_ENCODER, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SAMPLER_DESC,
    D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VIEWPORT,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use ::windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use ::windows::Win32::Graphics::Dxgi::IDXGIDevice;
use ::windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use ::windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use ::windows::core::{Interface, PCSTR, s};

use super::capture_source::ScreenSource;
use super::hw_encoder_win::HwEncoder;
use super::screen_wgc::{ColorInfo, WINDOW_CLOSED, capture_item, source_gone};
use super::source::{ErrorFn, FrameOut, sleep_until};

/// NV12 textures the encoder reads, reused round robin (encoding is
/// pipelined: a texture may still be read a few frames after it was fed).
const RING: usize = 8;
/// Capture buffers of the frame pool (more than 2 so high refresh rates do
/// not wait for us to release one).
const POOL_BUFFERS: i32 = 3;
/// Re-send the last picture this often while the screen does not change.
const REPEAT_IDLE: Duration = Duration::from_millis(500);

const SHADER: &str = r#"
Texture2D t : register(t0);
SamplerState s : register(s0);
cbuffer C : register(b0) { float inv_white; float3 pad; };
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) {
    V o;
    float2 p = float2((id << 1) & 2, id & 2);
    o.uv = p;
    o.pos = float4(p.x * 2 - 1, 1 - p.y * 2, 0, 1);
    return o;
}
float3 srgb(float3 c) {
    c = saturate(c);
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}
float4 ps(V i) : SV_Target {
    float3 c = t.Sample(s, i.uv).rgb * inv_white;
    return float4(srgb(c), 1);
}
"#;

type WinResult<T> = ::windows::core::Result<T>;

/// COM (MTA) on this thread; undone on drop.
struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful CoInitializeEx in `run`.
            unsafe { CoUninitialize() };
        }
    }
}

fn err(msg: &str) -> ::windows::core::Error {
    ::windows::core::Error::new(::windows::Win32::Foundation::E_FAIL, msg)
}

fn texture(
    device: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    bind: u32,
    staging: bool,
) -> WinResult<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: bind,
        CPUAccessFlags: if staging {
            D3D11_CPU_ACCESS_READ.0 as u32
        } else {
            0
        },
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: plain resource creation.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut t))? };
    t.ok_or_else(|| err("texture"))
}

fn compile(entry: PCSTR, target: PCSTR) -> WinResult<Vec<u8>> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source outlives the call; blobs are read within their size.
    unsafe {
        let r = D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            PCSTR::null(),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Err(e) = r {
            let msg = errors
                .map(|b| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    ))
                    .into_owned()
                })
                .unwrap_or_default();
            tracing::warn!(error = %e, %msg, "shader compile failed");
            return Err(e);
        }
        let b = code.ok_or_else(|| err("shader"))?;
        Ok(
            std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
                .to_vec(),
        )
    }
}

/// scRGB -> SDR BGRA8 pass (advanced-color captures only).
struct ToneMap {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    constants: ID3D11Buffer,
}

impl ToneMap {
    fn new(device: &ID3D11Device, sdr_white: f32) -> WinResult<Self> {
        let vs_code = compile(s!("vs"), s!("vs_5_0"))?;
        let ps_code = compile(s!("ps"), s!("ps_5_0"))?;
        let white = if sdr_white.is_finite() && sdr_white > 0.0 {
            sdr_white
        } else {
            1.0
        };
        let data = [1.0 / white, 0.0, 0.0, 0.0f32];
        // SAFETY: documented D3D11 object creation; `data` outlives the call.
        unsafe {
            let (mut vs, mut ps, mut sampler, mut constants) = (None, None, None, None);
            device.CreateVertexShader(&vs_code, None, Some(&mut vs))?;
            device.CreatePixelShader(&ps_code, None, Some(&mut ps))?;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    Usage: D3D11_USAGE_IMMUTABLE,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                Some(&D3D11_SUBRESOURCE_DATA {
                    pSysMem: data.as_ptr().cast(),
                    ..Default::default()
                }),
                Some(&mut constants),
            )?;
            Ok(Self {
                vs: vs.ok_or_else(|| err("vs"))?,
                ps: ps.ok_or_else(|| err("ps"))?,
                sampler: sampler.ok_or_else(|| err("sampler"))?,
                constants: constants.ok_or_else(|| err("constants"))?,
            })
        }
    }

    fn draw(
        &self,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11ShaderResourceView,
        dst: &ID3D11RenderTargetView,
        w: u32,
        h: u32,
    ) {
        // SAFETY: state set and reset on the immediate context of our device.
        unsafe {
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetShaderResources(0, Some(&[Some(src.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            ctx.OMSetRenderTargets(Some(&[Some(dst.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.Draw(3, 0);
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
    }
}

/// Everything that depends on the capture size and the output size.
struct Stage {
    /// Capture size (w, h) and output size (tw, th).
    size: (u32, u32),
    out_size: (u32, u32),
    /// Copy of the captured frame (BGRA8 or FP16).
    input: ID3D11Texture2D,
    input_srv: Option<ID3D11ShaderResourceView>,
    /// FP16 only: the tone-mapped SDR picture.
    sdr: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
    _vp_enum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    vp_input: ID3D11VideoProcessorInputView,
    ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    preview: ID3D11Texture2D,
    encoder: HwEncoder,
}

/// The open capture: device, WGC session, color conversion.
struct Pipeline {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    rt_device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    hdr: bool,
    tone: Option<ToneMap>,
    stage: Option<Stage>,
    /// The GPU codec of the share (H.264 or AV1).
    codec: crate::settings::GpuCodec,
    fps: u32,
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        set_gpu_priority(None);
    }
}

/// With a device: let the GPU scheduler prefer this process (the "high"
/// class needs no admin rights; "realtime" would) and this device's work, so
/// a game keeping the GPU busy does not starve capture, conversion and
/// encoding. `None`: back to normal when the share ends. Failures only log.
fn set_gpu_priority(device: Option<&ID3D11Device>) {
    use ::windows::Wdk::Graphics::Direct3D::{
        D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
        D3DKMTSetProcessSchedulingPriorityClass,
    };
    use ::windows::Win32::System::Threading::GetCurrentProcess;
    let class = if device.is_some() {
        D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH
    } else {
        D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL
    };
    // SAFETY: plain scheduler calls on our own process and device.
    unsafe {
        let process = D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class);
        let thread = device.map(|d| {
            d.cast::<IDXGIDevice>()
                .and_then(|x| x.SetGPUThreadPriority(7))
                .is_ok()
        });
        tracing::info!(
            high = device.is_some(),
            process_class_set = process.is_ok(),
            device_priority_set = ?thread,
            "GPU scheduling priority for screen sharing"
        );
    }
}

fn pixel_format(hdr: bool) -> DirectXPixelFormat {
    if hdr {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

impl Pipeline {
    fn open(
        source: Option<ScreenSource>,
        color: ColorInfo,
        include_cursor: bool,
        fps: u32,
    ) -> WinResult<Self> {
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(err("Windows Graphics Capture unsupported"));
        }
        // SAFETY: documented D3D11 / WinRT interop calls.
        unsafe {
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )?;
            let device: ID3D11Device = device.ok_or_else(|| err("device"))?;
            let ctx: ID3D11DeviceContext = ctx.ok_or_else(|| err("context"))?;
            // The encoder MFT uses the device from its own threads.
            let mt: ID3D11Multithread = device.cast()?;
            let _ = mt.SetMultithreadProtected(true);
            set_gpu_priority(Some(&device));
            let video: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = ctx.cast()?;

            let dxgi: IDXGIDevice = device.cast()?;
            let rt_device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let item: GraphicsCaptureItem = capture_item(source)?;
            let pool_size = item.Size()?;
            let hdr = color.advanced;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &rt_device,
                pixel_format(hdr),
                POOL_BUFFERS,
                pool_size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(include_cursor);
            let _ = session.SetIsBorderRequired(false);
            allow_full_rate(&session);
            let tone = if hdr {
                Some(ToneMap::new(&device, color.sdr_white)?)
            } else {
                None
            };
            session.StartCapture()?;
            Ok(Self {
                device,
                ctx,
                video,
                vctx,
                rt_device,
                pool,
                session,
                pool_size,
                hdr,
                tone,
                stage: None,
                codec: crate::settings::GpuCodec::H264,
                fps,
            })
        }
    }

    /// (Re)build the size-dependent objects and the encoder.
    fn build_stage(
        &mut self,
        size: (u32, u32),
        out_size: (u32, u32),
        bitrate: u32,
    ) -> WinResult<()> {
        self.stage = None;
        let (w, h) = size;
        let (tw, th) = out_size;
        let srv_rt = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
        let fmt = if self.hdr {
            DXGI_FORMAT_R16G16B16A16_FLOAT
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        let input = texture(&self.device, w, h, fmt, srv_rt, false)?;
        // SAFETY: documented D3D11 view / video-processor creation.
        unsafe {
            let (input_srv, sdr) = if self.hdr {
                let mut srv = None;
                self.device
                    .CreateShaderResourceView(&input, None, Some(&mut srv))?;
                let t = texture(
                    &self.device,
                    w,
                    h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    srv_rt,
                    false,
                )?;
                let mut rtv = None;
                self.device
                    .CreateRenderTargetView(&t, None, Some(&mut rtv))?;
                (srv, Some((t, rtv.ok_or_else(|| err("rtv"))?)))
            } else {
                (None, None)
            };
            let vp_src = sdr.as_ref().map_or(&input, |(t, _)| t);

            let rate = DXGI_RATIONAL {
                Numerator: self.fps.max(1),
                Denominator: 1,
            };
            let vp_enum =
                self.video
                    .CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                        InputFrameRate: rate,
                        InputWidth: w,
                        InputHeight: h,
                        OutputFrameRate: rate,
                        OutputWidth: tw,
                        OutputHeight: th,
                        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                    })?;
            let vp = self.video.CreateVideoProcessor(&vp_enum, 0)?;
            self.vctx.VideoProcessorSetStreamFrameFormat(
                &vp,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.vctx
                .VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            if let Ok(v1) = self.vctx.cast::<ID3D11VideoContext1>() {
                // Full-range sRGB in, BT.601 limited out (what every mvid
                // viewer and the CPU path use).
                v1.VideoProcessorSetStreamColorSpace1(
                    &vp,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                v1.VideoProcessorSetOutputColorSpace1(
                    &vp,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
                );
            }
            let mut vp_input = None;
            self.video.CreateVideoProcessorInputView(
                vp_src,
                &vp_enum,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                },
                Some(&mut vp_input),
            )?;

            let mut ring = Vec::with_capacity(RING);
            for _ in 0..RING {
                // Encoder-bindable where the driver allows it.
                let t = texture(
                    &self.device,
                    tw,
                    th,
                    DXGI_FORMAT_NV12,
                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                    false,
                )
                .or_else(|_| {
                    texture(
                        &self.device,
                        tw,
                        th,
                        DXGI_FORMAT_NV12,
                        D3D11_BIND_RENDER_TARGET.0 as u32,
                        false,
                    )
                })?;
                let mut view = None;
                self.video.CreateVideoProcessorOutputView(
                    &t,
                    &vp_enum,
                    &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                        },
                    },
                    Some(&mut view),
                )?;
                ring.push((t, view.ok_or_else(|| err("vp output"))?));
            }
            let preview = texture(&self.device, tw, th, DXGI_FORMAT_NV12, 0, true)?;
            let encoder = HwEncoder::open_d3d(self.codec, &self.device, tw, th, self.fps, bitrate)
                .map_err(|e| err(&e))?;
            self.stage = Some(Stage {
                size,
                out_size,
                input,
                input_srv,
                sdr,
                _vp_enum: vp_enum,
                vp,
                vp_input: vp_input.ok_or_else(|| err("vp input"))?,
                ring,
                preview,
                encoder,
            });
        }
        Ok(())
    }

    /// Convert `frame` into ring slot `slot` (GPU only).
    fn convert(&mut self, frame: &Direct3D11CaptureFrame, slot: usize) -> WinResult<()> {
        let Some(st) = self.stage.as_ref() else {
            return Ok(());
        };
        // SAFETY: documented D3D11 calls on our device's immediate context.
        unsafe {
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let tex: ID3D11Texture2D = access.GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if (desc.Width, desc.Height) == st.size {
                self.ctx.CopyResource(&st.input, &tex);
            } else {
                // Pool texture larger than the content: copy the content.
                self.ctx.CopySubresourceRegion(
                    &st.input,
                    0,
                    0,
                    0,
                    0,
                    &tex,
                    0,
                    Some(&::windows::Win32::Graphics::Direct3D11::D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: st.size.0.min(desc.Width),
                        bottom: st.size.1.min(desc.Height),
                        back: 1,
                    }),
                );
            }
            if let (Some(tone), Some(srv), Some((_, rtv))) = (&self.tone, &st.input_srv, &st.sdr) {
                tone.draw(&self.ctx, srv, rtv, st.size.0, st.size.1);
            }
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(st.vp_input.clone())),
                ..Default::default()
            };
            let mut streams = [stream];
            let r = self
                .vctx
                .VideoProcessorBlt(&st.vp, &st.ring[slot].1, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            r
        }
    }

    /// Copy ring slot `slot` back and hand it to the preview.
    fn preview(&self, slot: usize, out: &FrameOut) -> WinResult<()> {
        let Some(st) = self.stage.as_ref() else {
            return Ok(());
        };
        let (w, h) = st.out_size;
        // SAFETY: the mapped NV12 staging texture is read within
        // RowPitch * (h + h/2) bytes before Unmap.
        unsafe {
            self.ctx.CopyResource(&st.preview, &st.ring[slot].0);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&st.preview, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let pitch = m.RowPitch as usize;
            let rows = h as usize + (h as usize).div_ceil(2);
            if !m.pData.is_null() && pitch >= w as usize {
                let all = std::slice::from_raw_parts(m.pData as *const u8, pitch * rows);
                let (y, uv) = all.split_at(pitch * h as usize);
                out.preview_nv12(w, h, y, pitch, uv, pitch);
            }
            self.ctx.Unmap(&st.preview, 0);
        }
        Ok(())
    }
}

/// Let Windows Graphics Capture deliver frames at up to mvid's highest
/// frame rate. Its default minimum interval between frames (Windows 11
/// 24H2+) held captures to about 60 fps even on high-refresh monitors; the
/// capture loop paces itself to the stream's frame rate anyway. Older
/// Windows has no such setting (and no such limit to lift).
pub(super) fn allow_full_rate(session: &GraphicsCaptureSession) {
    let before = session.MinUpdateInterval().map(|t| t.Duration);
    let want = ::windows::Foundation::TimeSpan {
        Duration: 10_000_000 / i64::from(crate::settings::MAX_FPS),
    };
    match session.SetMinUpdateInterval(want) {
        Ok(()) => tracing::info!(
            default_100ns = ?before.ok(),
            set_100ns = want.Duration,
            "screen capture: minimum update interval lowered"
        ),
        Err(e) => tracing::debug!(error = %e, "no capture update interval setting"),
    }
}

/// Run the GPU screen pipeline until `stop`. `Err` before the first frame
/// is encoded means it could not open: the caller falls back.
pub fn run(
    source: Option<ScreenSource>,
    color: ColorInfo,
    include_cursor: bool,
    fps: u32,
    out: FrameOut,
    stop: Arc<AtomicBool>,
    on_error: ErrorFn,
) -> Result<(), String> {
    // SAFETY: balanced by ComGuard (declared first: dropped last).
    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());
    let mut p = Pipeline::open(source, color, include_cursor, fps).map_err(|e| e.to_string())?;
    p.codec = out.gpu_codec().unwrap_or_default();
    {
        let (w, h) = (
            p.pool_size.Width.max(2) as u32,
            p.pool_size.Height.max(2) as u32,
        );
        let size = (w & !1, h & !1);
        p.build_stage(
            size,
            out.target_size(size.0, size.1),
            out.gpu_start_bitrate(),
        )
        .map_err(|e| e.to_string())?;
    }
    tracing::info!(
        hdr = p.hdr,
        "screen capture: GPU pipeline (capture, convert and encode on the GPU)"
    );

    let epoch = Instant::now();
    let mut slot = 0usize;
    let mut last: Option<usize> = None;
    let mut last_send = Instant::now();
    let mut frames = 0u64;
    let mut next = Instant::now();
    let mut bitrate = out.gpu_start_bitrate();
    let mut checked = Instant::now();
    loop {
        if !sleep_until(next, &stop) {
            break;
        }
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            if source_gone(source) {
                on_error(WINDOW_CLOSED.into());
                break;
            }
        }
        next += out.interval(fps);
        let now = Instant::now();
        if next < now {
            next = now;
        }

        // Encoding is pipelined: hand on what finished since the last tick.
        if let Some(st) = p.stage.as_mut() {
            match st.encoder.poll() {
                Ok(units) => {
                    for au in units {
                        out.send_access_unit(
                            &au.data,
                            au.keyframe,
                            au.width,
                            au.height,
                            au.timestamp_us,
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "GPU encoder stopped");
                    on_error(format!("screen encoding failed ({e})"));
                    break;
                }
            }
        }

        let mut newest = None;
        while let Ok(f) = p.pool.TryGetNextFrame() {
            newest = Some(f);
        }
        let step: WinResult<Option<usize>> = (|| {
            match newest {
                Some(frame) => {
                    let c = frame.ContentSize()?;
                    if c.Width != p.pool_size.Width || c.Height != p.pool_size.Height {
                        // Resolution changed: new pool and stage.
                        p.pool_size = c;
                        p.pool
                            .Recreate(&p.rt_device, pixel_format(p.hdr), POOL_BUFFERS, c)?;
                        p.stage = None;
                        last = None;
                        return Ok(None);
                    }
                    let size = ((c.Width.max(2) as u32) & !1, (c.Height.max(2) as u32) & !1);
                    let target = out.target_size(size.0, size.1);
                    if p.stage
                        .as_ref()
                        .is_none_or(|s| s.size != size || s.out_size != target)
                    {
                        p.build_stage(size, target, bitrate)?;
                        last = None;
                    }
                    p.convert(&frame, slot)?;
                    let used = slot;
                    slot = (slot + 1) % RING;
                    Ok(Some(used))
                }
                None if last.is_some() && last_send.elapsed() >= REPEAT_IDLE => Ok(last),
                None => Ok(None),
            }
        })();
        let used = match step {
            Ok(Some(i)) => i,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(error = %e, "GPU screen pipeline failed");
                on_error(format!("screen capture failed ({e})"));
                break;
            }
        };
        let Some(st) = p.stage.as_mut() else { continue };
        if out.take_keyframe_request() {
            st.encoder.request_keyframe();
        }
        if let Some(b) = out.take_target_bitrate() {
            bitrate = b;
            st.encoder.set_bitrate(b);
        }
        let ts = epoch.elapsed().as_micros() as i64;
        match st.encoder.encode_texture(&st.ring[used].0, ts) {
            Ok(units) => {
                for au in units {
                    out.send_access_unit(
                        &au.data,
                        au.keyframe,
                        au.width,
                        au.height,
                        au.timestamp_us,
                    );
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "GPU encoder stopped");
                on_error(format!("screen encoding failed ({e})"));
                break;
            }
        }
        last = Some(used);
        last_send = Instant::now();
        frames += 1;
        if frames == 1 {
            let (w, h) = st.out_size;
            tracing::info!(w, h, "first screen frame");
        }
        if out.preview_due()
            && let Err(e) = p.preview(used, &out)
        {
            tracing::debug!(error = %e, "preview readback failed");
        }
    }
    tracing::info!(frames, "screen capture stopped");
    Ok(())
}
