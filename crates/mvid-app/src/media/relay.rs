//! Relay hub: re-publish a stream we receive (P2P relaying, see
//! `docs/design/p2p-relay.md` §2.1 and §5.3).
//!
//! Encoded frames of a remote track cannot be forwarded with livekit 0.12.1,
//! so a relay decodes (it does anyway, to show the stream) and re-encodes:
//! every decoded frame of a watched P2P tile passes through a [`RelayTap`],
//! which remembers when frames arrive (stall watchdog, "ready" check) and,
//! while a hub exists, hands the same native buffer to the hub's
//! `NativeVideoSource` (no pixel copy; `timestamp_us = 0` re-stamps it).
//! Screen audio is decoded by a second `NativeAudioStream` on the received
//! track and fed into the hub's `NativeAudioSource`.
//!
//! The tap belongs to the tile, not to an upstream session: when the relay
//! re-parents, the new upstream feeds the same tap, so the hub (and every
//! downstream connection) stays up and children only see a short freeze.

use std::time::Instant;

use futures_util::StreamExt;
use livekit::webrtc::audio_source::AudioSourceOptions;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::prelude::*;
use livekit::webrtc::video_source::native::NativeVideoSource;
use parking_lot::Mutex;
use tokio::task::JoinHandle;

use super::audio::{CHANNELS, SAMPLE_RATE};

#[derive(Default)]
struct TapState {
    last_frame: Option<Instant>,
    size: (u32, u32),
    frames: u64,
    /// The hub's video source (`None`: no hub, nothing relayed).
    video: Option<NativeVideoSource>,
    /// The current upstream's remote screen-audio track.
    audio_track: Option<RtcAudioTrack>,
    /// The hub's audio source, fed by `audio_tee`.
    audio: Option<NativeAudioSource>,
    audio_tee: Option<JoinHandle<()>>,
}

/// Per watched tile: frame bookkeeping plus the relay hub, if any.
#[derive(Default)]
pub struct RelayTap {
    state: Mutex<TapState>,
}

/// Tracks a relay session sends.
#[derive(Clone)]
pub struct HubTracks {
    pub video: RtcVideoTrack,
    pub audio: Option<RtcAudioTrack>,
}

impl RelayTap {
    /// A decoded frame arrived (called by the track reader after the sink).
    pub fn on_frame(&self, frame: &mut VideoFrame<Box<dyn VideoBuffer>>) {
        let video = {
            let mut st = self.state.lock();
            st.last_frame = Some(Instant::now());
            st.size = (frame.buffer.width(), frame.buffer.height());
            st.frames += 1;
            st.video.clone()
        };
        if let Some(src) = video {
            frame.timestamp_us = 0;
            frame.frame_metadata = None;
            src.capture_frame(&*frame);
        }
    }

    /// When the last frame arrived.
    pub fn last_frame(&self) -> Option<Instant> {
        self.state.lock().last_frame
    }

    /// Frames seen so far (diagnostics/tests).
    pub fn frames(&self) -> u64 {
        self.state.lock().frames
    }

    /// Whether a hub exists.
    pub fn has_hub(&self) -> bool {
        self.state.lock().video.is_some()
    }

    /// The upstream's remote audio track (a new upstream replaces it); a
    /// running hub starts relaying it.
    pub fn set_audio_track(&self, track: RtcAudioTrack, handle: &tokio::runtime::Handle) {
        let mut st = self.state.lock();
        st.audio_track = Some(track.clone());
        if let Some(src) = st.audio.clone() {
            if let Some(t) = st.audio_tee.take() {
                t.abort();
            }
            st.audio_tee = Some(handle.spawn(audio_tee(track, src)));
        }
    }

    /// Create the hub (once frames flow) and return its tracks. `None`
    /// before the first frame. Must run inside the tokio runtime
    /// (`NativeVideoSource::new` spawns its keepalive there).
    pub fn ensure_hub(
        &self,
        label: &str,
        is_screencast: bool,
        with_audio: bool,
        handle: &tokio::runtime::Handle,
    ) -> Option<(NativeVideoSource, Option<NativeAudioSource>)> {
        let mut st = self.state.lock();
        st.last_frame?;
        let _guard = handle.enter();
        let video = match &st.video {
            Some(v) => v.clone(),
            None => {
                let (width, height) = st.size;
                tracing::info!(label, width, height, "relay hub created");
                let v = NativeVideoSource::new(VideoResolution { width, height }, is_screencast);
                st.video = Some(v.clone());
                v
            }
        };
        if with_audio && st.audio.is_none() && st.audio_track.is_some() {
            let src =
                NativeAudioSource::new(AudioSourceOptions::default(), SAMPLE_RATE, CHANNELS, 0);
            if let Some(track) = st.audio_track.clone() {
                st.audio_tee = Some(handle.spawn(audio_tee(track, src.clone())));
            }
            st.audio = Some(src);
        }
        Some((video, st.audio.clone()))
    }

    /// Stop relaying: frames are no longer passed on. Returns the hub's
    /// sources, which the caller must keep alive until libwebrtc released
    /// the senders using them (see [`retire`]).
    pub fn clear_hub(&self) -> Option<RetiredHub> {
        let mut st = self.state.lock();
        if let Some(t) = st.audio_tee.take() {
            t.abort();
        }
        let audio = st.audio.take();
        let video = st.video.take()?;
        tracing::info!("relay hub dropped");
        Some(RetiredHub { video, audio })
    }
}

impl Drop for RelayTap {
    fn drop(&mut self) {
        if let Some(t) = self.state.get_mut().audio_tee.take() {
            t.abort();
        }
    }
}

/// The sources of a hub that no longer relays.
pub struct RetiredHub {
    pub video: NativeVideoSource,
    pub audio: Option<NativeAudioSource>,
}

/// How long hub tracks and sources outlive their last relay session.
const RETIRE_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

/// Drop a hub's tracks and sources a moment later. Closing a peer
/// connection releases its `RtpSender` asynchronously on libwebrtc's
/// signalling thread; if our handles were gone by then, that release would
/// destroy the track there, after its source, and crash. Local tracks never
/// hit this because they outlive their peers; hub tracks are made to as well.
pub fn retire(tracks: Option<HubTracks>, sources: Option<RetiredHub>) {
    if tracks.is_none() && sources.is_none() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("mvid-relay-retire".into())
        .spawn(move || {
            std::thread::sleep(RETIRE_DELAY);
            // Tracks before their sources, like local tracks.
            drop(tracks);
            drop(sources);
        });
    if let Err(e) = spawned {
        // Keep them rather than risk the crash.
        tracing::warn!(error = %e, "relay hub kept (no retire thread)");
    }
}

/// Decode the received screen audio once more and feed it to the hub.
async fn audio_tee(track: RtcAudioTrack, source: NativeAudioSource) {
    let mut stream = NativeAudioStream::new(track, SAMPLE_RATE as i32, CHANNELS as i32);
    let mut n: u64 = 0;
    while let Some(frame) = stream.next().await {
        n += 1;
        if let Err(e) = source.capture_frame(&frame).await {
            tracing::debug!(error = %e, "relay audio frame dropped");
        }
    }
    tracing::debug!(frames = n, "relay audio tee ended");
}
