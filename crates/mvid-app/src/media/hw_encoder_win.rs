//! H.264 or AV1 encoding on the GPU via a Media Foundation hardware encoder
//! MFT (NVIDIA NVENC, AMD AMF or Intel Quick Sync, whichever Windows lists;
//! AV1 needs a GPU with an AV1 encoder).
//!
//! The bundled libwebrtc has no hardware encoder on Windows. Screen shares
//! therefore encode here and hand libwebrtc finished access units through a
//! pre-encoded source (`NativeVideoSource::new_encoded`, pass-through
//! encoder). Keyframe and bitrate requests from the senders come back through
//! that source and are applied with [`HwEncoder::request_keyframe`] and
//! [`HwEncoder::set_bitrate`].
//!
//! Hardware MFTs are asynchronous: they announce `METransformNeedInput` and
//! `METransformHaveOutput` events. [`HwEncoder::encode`] is called once per
//! captured frame on the capture thread; it feeds the frame when the encoder
//! asked for input (otherwise the frame is skipped, the GPU is behind) and
//! collects whatever output is ready, waiting a few milliseconds for the
//! frame it just fed (low-latency mode delivers one output per input).
//!
//! Input is NV12 (system memory, or D3D11 textures with `open_d3d`), constant
//! bitrate, no B-frames. H.264: Annex-B High profile, keyframes carry SPS/PPS
//! (prepended from the output type when the encoder leaves them out). AV1:
//! Main 4:2:0 8-bit OBUs; libwebrtc's pass-through normalises them and keeps
//! the sequence header on keyframes.

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use ::windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use ::windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample,
    IMFTransform, METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint,
    MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncAV1VProfile_Main_420_8, eAVEncCommonRateControlMode_CBR,
    eAVEncH264VProfile_High,
};
use ::windows::Win32::Media::MediaFoundation::{MF_SA_D3D11_AWARE, MFT_MESSAGE_SET_D3D_MANAGER};
use ::windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use ::windows::Win32::System::Variant::VARIANT;
use ::windows::core::{GUID, Interface, PWSTR};

use crate::settings::GpuCodec;

/// How long [`HwEncoder::encode`] waits for the frame it just fed.
const OUTPUT_WAIT: Duration = Duration::from_millis(40);
/// How often the encoder logs its throughput.
const REPORT_EVERY: Duration = Duration::from_secs(5);
/// From this frame rate on, ask the encoder for its fastest preset: at
/// 120+ fps a frame arrives every 8 ms or less, and a frame that arrives
/// while the GPU is still encoding the last one is skipped.
const FAST_PRESET_FPS: u32 = 90;

/// Throughput counters (logged every [`REPORT_EVERY`]).
struct Report {
    since: Instant,
    offered: u64,
    skipped: u64,
    encoded: u64,
    latency: Duration,
}

impl Report {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            offered: 0,
            skipped: 0,
            encoded: 0,
            latency: Duration::ZERO,
        }
    }
}

/// A keyframe at least this often, so a lost one heals without a request.
const KEYFRAME_EVERY_S: u32 = 10;

/// One I420 picture (strides in bytes).
pub struct I420Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub stride_y: usize,
    pub stride_u: usize,
    pub stride_v: usize,
}

/// One encoded access unit (Annex-B).
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
    /// Capture time of the frame it encodes (µs, the caller's clock: the
    /// timestamp given to `encode`/`encode_texture`).
    pub timestamp_us: i64,
}

/// COM (MTA) and Media Foundation started on this thread; undone on drop.
struct MfGuard {
    com: bool,
    mf: bool,
}

impl MfGuard {
    fn new() -> ::windows::core::Result<Self> {
        // SAFETY: balanced in Drop.
        unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let mut g = Self { com, mf: false };
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
            g.mf = true;
            Ok(g)
        }
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: matches the successful calls in new().
        unsafe {
            if self.mf {
                let _ = MFShutdown();
            }
            if self.com {
                CoUninitialize();
            }
        }
    }
}

/// A running hardware H.264 or AV1 encoder for one picture size.
pub struct HwEncoder {
    kind: GpuCodec,
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    input_id: u32,
    output_id: u32,
    provides_samples: bool,
    output_size: u32,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    need_input: u32,
    force_key: bool,
    sequence_header: Vec<u8>,
    /// When each frame still being encoded was fed (oldest first).
    fed_at: std::collections::VecDeque<Instant>,
    /// Counters since the last [`REPORT_EVERY`] log line.
    report: Report,
    pub name: String,
    /// D3D11 mode: the device manager the MFT reads textures through.
    _manager: Option<IMFDXGIDeviceManager>,
    /// Last field: Media Foundation shuts down after every object above.
    _mf: MfGuard,
}

fn subtype(kind: GpuCodec) -> GUID {
    match kind {
        GpuCodec::H264 => MFVideoFormat_H264,
        GpuCodec::Av1 => MFVideoFormat_AV1,
    }
}

/// Hardware NV12 -> `kind` encoders, best first.
///
/// # Safety
/// COM and Media Foundation are started on this thread.
unsafe fn hardware_encoders(kind: GpuCodec) -> Vec<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(kind),
    };
    let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    // SAFETY: MFTEnumEx returns a CoTaskMem array of `n` owned references;
    // each is moved out exactly once, then the array is freed.
    unsafe {
        if MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut ptr,
            &mut n,
        )
        .is_err()
            || ptr.is_null()
        {
            return Vec::new();
        }
        let list = (0..n as usize)
            .filter_map(|i| std::ptr::read(ptr.add(i)))
            .collect();
        CoTaskMemFree(Some(ptr as *const _));
        list
    }
}

fn friendly_name(a: &IMFActivate) -> String {
    // SAFETY: GetAllocatedString hands us a CoTaskMem string we free.
    unsafe {
        let mut s = PWSTR::null();
        let mut len = 0u32;
        if a.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut s, &mut len)
            .is_err()
            || s.is_null()
        {
            return "hardware encoder".into();
        }
        let name = s.to_string().unwrap_or_default();
        CoTaskMemFree(Some(s.0 as *const _));
        name
    }
}

fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn set_codec(codec: &ICodecAPI, api: &GUID, value: VARIANT) -> bool {
    // SAFETY: plain property set; `value` outlives the call.
    unsafe { codec.SetValue(api, &value).is_ok() }
}

impl HwEncoder {
    /// Open the first hardware encoder that accepts `width`x`height` at
    /// `fps` and `bitrate` bits/s. Must stay on the calling thread.
    pub fn open(
        kind: GpuCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, String> {
        Self::open_with(kind, width, height, fps, bitrate, None)
    }

    /// Like [`HwEncoder::open`], reading NV12 textures of `device`
    /// ([`HwEncoder::encode_texture`]) instead of system memory. Only
    /// encoders that are D3D11-aware (and on that device's GPU) accept.
    /// `device` must be multithread-protected (the MFT uses it from its
    /// own threads).
    pub fn open_d3d(
        kind: GpuCodec,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, String> {
        Self::open_with(kind, width, height, fps, bitrate, Some(device))
    }

    fn open_with(
        kind: GpuCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        device: Option<&ID3D11Device>,
    ) -> Result<Self, String> {
        let mf = MfGuard::new().map_err(|e| format!("Media Foundation: {e}"))?;
        let manager = match device {
            None => None,
            // SAFETY: documented device-manager setup.
            Some(d) => unsafe {
                let mut token = 0u32;
                let mut m: Option<IMFDXGIDeviceManager> = None;
                MFCreateDXGIDeviceManager(&mut token, &mut m)
                    .map_err(|e| format!("device manager: {e}"))?;
                let m = m.ok_or("device manager: none")?;
                m.ResetDevice(d, token)
                    .map_err(|e| format!("device manager: {e}"))?;
                Some(m)
            },
        };
        // SAFETY: COM/MF started above (on this thread).
        let candidates = unsafe { hardware_encoders(kind) };
        if candidates.is_empty() {
            return Err(format!("no hardware {kind:?} encoder"));
        }
        let mut last_err = String::new();
        for a in candidates {
            let name = friendly_name(&a);
            // SAFETY: documented activation; the object is shut down on drop.
            match unsafe {
                Self::configure(&a, kind, width, height, fps, bitrate, manager.as_ref())
            } {
                Ok(parts) => {
                    tracing::info!(
                        encoder = %name,
                        width,
                        height,
                        fps,
                        kbps = bitrate / 1000,
                        gpu_input = manager.is_some(),
                        codec = ?kind,
                        "GPU encoder"
                    );
                    let mut e =
                        Self::from_parts(parts, kind, name, width, height, fps, bitrate, mf);
                    e._manager = manager;
                    return Ok(e);
                }
                Err(e) => {
                    tracing::debug!(encoder = %name, error = %e, "encoder rejected");
                    // SAFETY: release what activation created.
                    unsafe {
                        let _ = a.ShutdownObject();
                    }
                    last_err = format!("{name}: {e}");
                }
            }
        }
        Err(last_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        p: Parts,
        kind: GpuCodec,
        name: String,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        mf: MfGuard,
    ) -> Self {
        Self {
            kind,
            mft: p.mft,
            events: p.events,
            codec: p.codec,
            input_id: p.input_id,
            output_id: p.output_id,
            provides_samples: p.provides_samples,
            output_size: p.output_size,
            width,
            height,
            fps,
            bitrate,
            need_input: 0,
            force_key: true,
            sequence_header: p.sequence_header,
            fed_at: Default::default(),
            report: Report::new(),
            name,
            _manager: None,
            _mf: mf,
        }
    }

    /// # Safety
    /// COM/MF started on this thread.
    #[allow(clippy::too_many_arguments)]
    unsafe fn configure(
        a: &IMFActivate,
        kind: GpuCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        manager: Option<&IMFDXGIDeviceManager>,
    ) -> ::windows::core::Result<Parts> {
        // SAFETY (whole block): documented MFT setup sequence: unlock async,
        // codec properties, output type before input type, start streaming.
        unsafe {
            let mft: IMFTransform = a.ActivateObject()?;
            let attrs = mft.GetAttributes()?;
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            if let Some(m) = manager {
                if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                    return Err(::windows::core::Error::from_hresult(
                        ::windows::Win32::Foundation::E_NOTIMPL,
                    ));
                }
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize)?;
            }

            let (mut ins, mut outs) = ([0u32], [0u32]);
            let (input_id, output_id) = match mft.GetStreamIDs(&mut ins, &mut outs) {
                Ok(()) => (ins[0], outs[0]),
                Err(_) => (0, 0), // E_NOTIMPL: fixed streams numbered from 0
            };

            let codec: Option<ICodecAPI> = mft.cast().ok();
            if let Some(c) = &codec {
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonRateControlMode,
                    VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                set_codec(c, &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate));
                set_codec(c, &CODECAPI_AVLowLatencyMode, VARIANT::from(true));
                set_codec(
                    c,
                    &CODECAPI_AVEncMPVDefaultBPictureCount,
                    VARIANT::from(0u32),
                );
                set_codec(
                    c,
                    &CODECAPI_AVEncMPVGOPSize,
                    VARIANT::from(fps.max(1) * KEYFRAME_EVERY_S),
                );
                if fps >= FAST_PRESET_FPS {
                    // 0 = fastest; costs a little quality per bit, keeps up
                    // with high frame rates (the default is a mid preset).
                    set_codec(c, &CODECAPI_AVEncCommonQualityVsSpeed, VARIANT::from(0u32));
                }
            }

            let out: IMFMediaType = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &subtype(kind))?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps.max(1), 1))?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            match kind {
                GpuCodec::H264 => {
                    out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?
                }
                // Main 4:2:0 8-bit: what WebRTC's AV1 decoders expect.
                GpuCodec::Av1 => {
                    let _ =
                        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncAV1VProfile_Main_420_8.0 as u32);
                }
            }
            mft.SetOutputType(output_id, &out, 0)?;

            let input: IMFMediaType = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
            input.SetUINT64(&MF_MT_FRAME_RATE, pack(fps.max(1), 1))?;
            input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(input_id, &input, 0)?;

            let info = mft.GetOutputStreamInfo(output_id)?;
            let provides_samples = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            let output_size = info.cbSize.max(width * height * 3 / 2);
            let sequence_header = sequence_header(&mft, output_id);

            let events: IMFMediaEventGenerator = mft.cast()?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Parts {
                mft,
                events,
                codec,
                input_id,
                output_id,
                provides_samples,
                output_size,
                sequence_header,
            })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Make the next encoded frame a keyframe.
    pub fn request_keyframe(&mut self) {
        self.force_key = true;
    }

    /// Change the target bitrate (bits/s) live.
    pub fn set_bitrate(&mut self, bps: u32) {
        let bps = bps.max(100_000);
        let diff = bps.abs_diff(self.bitrate);
        if diff * 20 < self.bitrate {
            return; // under 5 %: not worth a reconfiguration
        }
        if let Some(c) = &self.codec
            && set_codec(c, &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bps))
        {
            self.bitrate = bps;
        }
    }

    /// Encode one frame (same size as the encoder). Returns the access units
    /// that are ready (usually this frame's). `Err` = the encoder died.
    pub fn encode(
        &mut self,
        frame: &I420Planes<'_>,
        timestamp_us: i64,
    ) -> Result<Vec<AccessUnit>, String> {
        // SAFETY: MF calls on the encoder's thread.
        self.feed(true, |e| unsafe { e.nv12_sample(frame, timestamp_us) })
    }

    /// Encode an NV12 texture of the device given to
    /// [`HwEncoder::open_d3d`] (same size as the encoder). The texture must
    /// not be written again until a few more frames were encoded.
    ///
    /// Pipelined: does not wait for this frame's output (it comes from a
    /// later call or [`HwEncoder::poll`]), so encoder latency does not
    /// lower the capture rate.
    pub fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        timestamp_us: i64,
    ) -> Result<Vec<AccessUnit>, String> {
        let duration = 10_000_000 / i64::from(self.fps.max(1));
        // SAFETY: documented MF calls; the buffer holds its own reference to
        // the texture.
        self.feed(false, |_| unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(timestamp_us * 10)?;
            sample.SetSampleDuration(duration)?;
            Ok(sample)
        })
    }

    /// Access units that became ready since the last call (pipelined use).
    pub fn poll(&mut self) -> Result<Vec<AccessUnit>, String> {
        let mut out = Vec::new();
        self.pump(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// Feed the sample `make` builds when the encoder wants input, and
    /// collect output (with `wait`, waiting briefly for this frame's).
    fn feed(
        &mut self,
        wait: bool,
        make: impl FnOnce(&Self) -> ::windows::core::Result<IMFSample>,
    ) -> Result<Vec<AccessUnit>, String> {
        let mut out = Vec::new();
        self.pump(&mut out).map_err(|e| e.to_string())?;
        self.report_throughput();
        self.report.offered += 1;
        if self.need_input == 0 {
            // The GPU is still busy with earlier frames: skip this one.
            self.report.skipped += 1;
            return Ok(out);
        }
        let sample = make(self).map_err(|e| e.to_string())?;
        // SAFETY: MF calls on the encoder's thread.
        unsafe {
            if self.force_key
                && let Some(c) = &self.codec
            {
                set_codec(c, &CODECAPI_AVEncVideoForceKeyFrame, VARIANT::from(1u32));
            }
            self.mft
                .ProcessInput(self.input_id, &sample, 0)
                .map_err(|e| e.to_string())?;
        }
        self.force_key = false;
        self.need_input -= 1;
        self.fed_at.push_back(Instant::now());
        if self.fed_at.len() > 64 {
            // An encoder that drops frames without output: keep it bounded.
            self.fed_at.pop_front();
        }
        if !wait {
            self.pump(&mut out).map_err(|e| e.to_string())?;
            return Ok(out);
        }
        let before = out.len();
        let deadline = Instant::now() + OUTPUT_WAIT;
        while out.len() == before && Instant::now() < deadline {
            self.pump(&mut out).map_err(|e| e.to_string())?;
            if out.len() == before {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(out)
    }

    /// Log frames offered, skipped (GPU still busy) and the average encode
    /// time every [`REPORT_EVERY`]: the limit WebRTC's "limited by" cannot
    /// see.
    fn report_throughput(&mut self) {
        let r = &self.report;
        let secs = r.since.elapsed().as_secs_f64();
        if secs < REPORT_EVERY.as_secs_f64() {
            return;
        }
        let avg_ms = if r.encoded > 0 {
            r.latency.as_secs_f64() * 1000.0 / r.encoded as f64
        } else {
            0.0
        };
        tracing::info!(
            codec = ?self.kind,
            width = self.width,
            height = self.height,
            offered_fps = format!("{:.0}", r.offered as f64 / secs),
            encoded_fps = format!("{:.0}", r.encoded as f64 / secs),
            skipped_busy = r.skipped,
            avg_encode_ms = format!("{avg_ms:.1}"),
            "GPU encoder throughput"
        );
        self.report = Report::new();
    }

    /// Handle every queued encoder event without blocking.
    fn pump(&mut self, out: &mut Vec<AccessUnit>) -> ::windows::core::Result<()> {
        loop {
            // SAFETY: event queue of our MFT.
            let ev = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e),
            };
            // SAFETY: plain getter.
            let ty = unsafe { ev.GetType()? };
            if ty == METransformNeedInput.0 as u32 {
                self.need_input += 1;
            } else if ty == METransformHaveOutput.0 as u32 {
                self.take_output(out)?;
            }
        }
    }

    fn take_output(&mut self, out: &mut Vec<AccessUnit>) -> ::windows::core::Result<()> {
        // SAFETY: ProcessOutput with one buffer; the sample and event
        // collection it returns are taken out of the ManuallyDrop fields and
        // released exactly once.
        unsafe {
            let sample = if self.provides_samples {
                None
            } else {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                Some(s)
            };
            let mut buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_id,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = self.mft.ProcessOutput(0, &mut buf, &mut status);
            let sample = ManuallyDrop::take(&mut buf[0].pSample);
            drop(ManuallyDrop::take(&mut buf[0].pEvents));
            match res {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // Take the type the encoder proposes now.
                    let t = self.mft.GetOutputAvailableType(self.output_id, 0)?;
                    self.mft.SetOutputType(self.output_id, &t, 0)?;
                    let h = sequence_header(&self.mft, self.output_id);
                    if !h.is_empty() {
                        self.sequence_header = h;
                    }
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
            let Some(sample) = sample else {
                return Ok(());
            };
            let mut data = sample_bytes(&sample)?;
            if data.is_empty() {
                return Ok(());
            }
            let keyframe = sample
                .GetUINT32(&MFSampleExtension_CleanPoint)
                .map(|v| v != 0)
                .unwrap_or_else(|_| match self.kind {
                    GpuCodec::H264 => has_nal(&data, 5),
                    GpuCodec::Av1 => has_obu(&data, OBU_SEQUENCE_HEADER),
                });
            // H.264: SPS/PPS on every keyframe. AV1: libwebrtc's pass-through
            // caches the sequence header and re-inserts it on keyframes (the
            // output type's header is an av1C record, not OBUs).
            if self.kind == GpuCodec::H264
                && keyframe
                && !has_nal(&data, 7)
                && !self.sequence_header.is_empty()
            {
                let mut with = self.sequence_header.clone();
                with.extend_from_slice(&data);
                data = with;
            }
            if let Some(t) = self.fed_at.pop_front() {
                self.report.encoded += 1;
                self.report.latency += t.elapsed();
            }
            // The input's sample time (100 ns units) comes out with it.
            let timestamp_us = sample.GetSampleTime().map_or(0, |t| t / 10);
            out.push(AccessUnit {
                timestamp_us,
                data,
                keyframe,
                width: self.width,
                height: self.height,
            });
            Ok(())
        }
    }

    /// An NV12 sample of `f` (Y rows, then interleaved U/V rows).
    ///
    /// # Safety
    /// MF calls on the encoder's thread.
    unsafe fn nv12_sample(
        &self,
        f: &I420Planes<'_>,
        timestamp_us: i64,
    ) -> ::windows::core::Result<IMFSample> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let len = w * h + cw * 2 * ch;
        // SAFETY: the locked buffer is valid for `max` bytes until Unlock.
        unsafe {
            let buffer = MFCreateMemoryBuffer(len as u32)?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut max = 0u32;
            buffer.Lock(&mut ptr, Some(&mut max), None)?;
            if !ptr.is_null() && max as usize >= len {
                let dst = std::slice::from_raw_parts_mut(ptr, len);
                fill_nv12(f, w, h, dst);
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(len as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(timestamp_us * 10)?;
            sample.SetSampleDuration(10_000_000 / i64::from(self.fps.max(1)))?;
            Ok(sample)
        }
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        // SAFETY: end the stream before the MFT is released.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

struct Parts {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    input_id: u32,
    output_id: u32,
    provides_samples: bool,
    output_size: u32,
    sequence_header: Vec<u8>,
}

/// SPS/PPS (Annex-B) of the current output type, if the encoder sets it.
fn sequence_header(mft: &IMFTransform, output_id: u32) -> Vec<u8> {
    // SAFETY: blob read into a buffer of the reported size.
    unsafe {
        let Ok(t) = mft.GetOutputCurrentType(output_id) else {
            return Vec::new();
        };
        let Ok(n) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
            return Vec::new();
        };
        let mut v = vec![0u8; n as usize];
        if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut v, None)
            .is_err()
        {
            return Vec::new();
        }
        v
    }
}

/// The bytes of a sample, contiguous.
///
/// # Safety
/// `s` is a live sample.
unsafe fn sample_bytes(s: &IMFSample) -> ::windows::core::Result<Vec<u8>> {
    // SAFETY: the locked buffer is valid for `cur` bytes until Unlock.
    unsafe {
        let b = s.ConvertToContiguousBuffer()?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur = 0u32;
        b.Lock(&mut ptr, None, Some(&mut cur))?;
        let v = if ptr.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, cur as usize).to_vec()
        };
        b.Unlock()?;
        Ok(v)
    }
}

/// I420 -> NV12 into `dst` (`w*h` luma, then `ceil(w/2)*2 * ceil(h/2)`
/// interleaved chroma).
fn fill_nv12(f: &I420Planes<'_>, w: usize, h: usize, dst: &mut [u8]) {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (luma, chroma) = dst.split_at_mut(w * h);
    for (r, row) in luma.chunks_exact_mut(w).enumerate().take(h) {
        let o = r * f.stride_y;
        if let Some(src) = f.y.get(o..o + w) {
            row.copy_from_slice(src);
        }
    }
    for (r, row) in chroma.chunks_exact_mut(cw * 2).enumerate().take(ch) {
        let (ou, ov) = (r * f.stride_u, r * f.stride_v);
        let (Some(u), Some(v)) = (f.u.get(ou..ou + cw), f.v.get(ov..ov + cw)) else {
            continue;
        };
        for (i, px) in row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            px[0] = u[i];
            px[1] = v[i];
        }
    }
}

/// AV1 `OBU_SEQUENCE_HEADER`.
const OBU_SEQUENCE_HEADER: u8 = 1;

/// Whether AV1 low-overhead bitstream `data` (OBUs with size fields)
/// contains an OBU of `obu_type`.
fn has_obu(data: &[u8], obu_type: u8) -> bool {
    let mut i = 0;
    while i < data.len() {
        let header = data[i];
        let ty = (header >> 3) & 0x0f;
        if ty == obu_type {
            return true;
        }
        let has_ext = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        i += 1 + usize::from(has_ext);
        if !has_size {
            return false; // last OBU runs to the end
        }
        // leb128 size
        let mut size: u64 = 0;
        let mut shift = 0;
        loop {
            let Some(&b) = data.get(i) else {
                return false;
            };
            i += 1;
            size |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 56 {
                return false;
            }
        }
        i = i.saturating_add(size as usize);
    }
    false
}

/// Whether Annex-B `data` contains a NAL unit of `nal_type`.
fn has_nal(data: &[u8], nal_type: u8) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if data[i + 3] & 0x1f == nal_type {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_interleaves_chroma() {
        // 4x2 picture, chroma 2x1, padded strides.
        let y = [1, 2, 3, 4, 0, 5, 6, 7, 8, 0];
        let u = [10, 11, 0];
        let v = [20, 21, 0];
        let f = I420Planes {
            y: &y,
            u: &u,
            v: &v,
            stride_y: 5,
            stride_u: 3,
            stride_v: 3,
        };
        let mut dst = vec![0u8; 4 * 2 + 4];
        fill_nv12(&f, 4, 2, &mut dst);
        assert_eq!(dst, vec![1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 11, 21]);
    }

    #[test]
    fn finds_av1_obus() {
        // Temporal delimiter (type 2, size 0), sequence header (type 1,
        // size 3), frame (type 6, size 2).
        let key = [0x12, 0x00, 0x0a, 0x03, 1, 2, 3, 0x32, 0x02, 9, 9];
        assert!(has_obu(&key, OBU_SEQUENCE_HEADER));
        let delta = [0x12, 0x00, 0x32, 0x02, 9, 9];
        assert!(!has_obu(&delta, OBU_SEQUENCE_HEADER));
        // Truncated size field: no panic.
        assert!(!has_obu(&[0x32, 0x80], OBU_SEQUENCE_HEADER));
    }

    #[test]
    fn finds_nal_types() {
        let idr = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9];
        assert!(has_nal(&idr, 7));
        assert!(has_nal(&idr, 8));
        assert!(has_nal(&idr, 5));
        let p = [0, 0, 0, 1, 0x41, 1, 2, 3];
        assert!(!has_nal(&p, 5));
        assert!(!has_nal(&p, 7));
    }
}
