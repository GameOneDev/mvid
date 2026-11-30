//! Audio output on Windows: WASAPI shared-mode, event-driven render on the
//! default *console* endpoint (`eConsole`, not `eCommunications`, so Windows
//! does not duck other audio), 48 kHz float stereo with `AUTOCONVERTPCM |
//! SRC_DEFAULT_QUALITY`, 40 ms buffer. One render thread (COM MTA) fills
//! from the mixer ring, zero-filling on underrun; on
//! `AUDCLNT_E_DEVICE_INVALIDATED` (device unplugged / default changed) it
//! re-opens on the new default device.
//!
//! The module is called `windows`, so the crate is named `::windows`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use ::windows::Win32::Foundation::{CloseHandle, HANDLE};
use ::windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
    IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use ::windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use ::windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use ::windows::core::PCWSTR;

use super::{OutputDevice, OutputError};
use crate::media::audio::{CHANNELS, SAMPLE_RATE};

/// `WAVE_FORMAT_IEEE_FLOAT` (mmreg.h).
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// Shared-mode buffer: 40 ms in 100 ns units.
const BUFFER_HNS: i64 = 40 * 10_000;

struct Render {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: HANDLE,
    frames: u32,
}

impl Drop for Render {
    fn drop(&mut self) {
        // SAFETY: valid client and event handle owned by us.
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

fn format() -> WAVEFORMATEX {
    let block = (CHANNELS * 4) as u16;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Opens and starts the default console render endpoint. COM must be
/// initialised on this thread.
fn open_render() -> ::windows::core::Result<Render> {
    // SAFETY: plain COM calls with valid arguments on an MTA thread.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let fmt = format();
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_HNS,
            0,
            &fmt,
            None,
        )?;
        let event = CreateEventW(None, false, false, PCWSTR::null())?;
        let r = (|| {
            client.SetEventHandle(event)?;
            let frames = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            Ok::<_, ::windows::core::Error>((frames, render))
        })();
        let (frames, render) = match r {
            Ok(v) => v,
            Err(e) => {
                let _ = CloseHandle(event);
                return Err(e);
            }
        };
        let out = Render {
            client,
            render,
            event,
            frames,
        };
        out.client.Start()?;
        Ok(out)
    }
}

/// Writes what fits into the endpoint buffer.
fn pump(r: &Render, ring: &mut rtrb::Consumer<f32>) -> ::windows::core::Result<()> {
    // SAFETY: valid client/render client; the buffer returned by GetBuffer
    // holds `want` frames of `CHANNELS` f32 (the format we initialised).
    unsafe {
        let padding = r.client.GetCurrentPadding()?;
        let want = r.frames.saturating_sub(padding);
        if want == 0 {
            return Ok(());
        }
        let data = r.render.GetBuffer(want)?;
        let n = (want * CHANNELS) as usize;
        let out = std::slice::from_raw_parts_mut(data as *mut f32, n);
        let take = ring.slots().min(n) & !1;
        let mut done = 0;
        if let Ok(chunk) = ring.read_chunk(take) {
            let (a, b) = chunk.as_slices();
            out[..a.len()].copy_from_slice(a);
            out[a.len()..a.len() + b.len()].copy_from_slice(b);
            done = a.len() + b.len();
            chunk.commit_all();
        }
        out[done..].fill(0.0);
        r.render.ReleaseBuffer(want, 0)
    }
}

fn run(
    mut ring: rtrb::Consumer<f32>,
    stop: Arc<AtomicBool>,
    first: std::sync::mpsc::Sender<Result<(), String>>,
) {
    // SAFETY: balanced with CoUninitialize below.
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_err() {
        let _ = first.send(Err(format!("CoInitializeEx failed: {hr:?}")));
        return;
    }
    let mut render = match open_render() {
        Ok(r) => {
            let _ = first.send(Ok(()));
            Some(r)
        }
        Err(e) => {
            let _ = first.send(Err(format!("WASAPI render: {e}")));
            // SAFETY: initialised above.
            unsafe { CoUninitialize() };
            return;
        }
    };
    while !stop.load(Ordering::Relaxed) {
        let Some(r) = render.as_ref() else {
            // Device lost: try the (new) default device again.
            std::thread::sleep(Duration::from_millis(200));
            match open_render() {
                Ok(r) => {
                    tracing::info!("audio output re-opened on the default device");
                    render = Some(r);
                }
                Err(e) => tracing::debug!(error = %e, "audio output re-open failed"),
            }
            continue;
        };
        // Signalled when the endpoint wants data; the timeout only bounds
        // how long a stop request waits. SAFETY: valid event handle.
        let _ = unsafe { WaitForSingleObject(r.event, 20) };
        if let Err(e) = pump(r, &mut ring) {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                tracing::info!("audio output device changed");
            } else {
                tracing::warn!(error = %e, "audio output error");
            }
            render = None;
        }
    }
    drop(render);
    // SAFETY: initialised above.
    unsafe { CoUninitialize() };
}

struct WasapiOutput {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl OutputDevice for WasapiOutput {
    fn name(&self) -> &'static str {
        "wasapi-render"
    }
}

impl Drop for WasapiOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub(super) fn open_output(ring: rtrb::Consumer<f32>) -> Result<Box<dyn OutputDevice>, OutputError> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let s = stop.clone();
    let thread = std::thread::Builder::new()
        .name("mvid-audio-out".into())
        .spawn(move || run(ring, s, tx))
        .map_err(|e| OutputError(format!("audio output thread: {e}")))?;
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(Box::new(WasapiOutput {
            stop,
            thread: Some(thread),
        })),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(OutputError(e))
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err(OutputError("audio output did not open in time".into()))
        }
    }
}
