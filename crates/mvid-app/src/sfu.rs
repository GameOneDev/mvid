//! SFU mode: a LiveKit room joined with a token from a trusted mvid-bridge.
//!
//! [`SfuSession::spawn`] connects, publishes/unpublishes local sources on
//! command and renders subscribed remote video tracks into the frame sink,
//! mapping LiveKit participant identities (`s<session>-<hash>`) back to
//! Mumble sessions.
//!
//! Subscribe on watch: the room is joined with auto-subscribe off, so a
//! stream is only received (server and viewer bandwidth) while the user
//! watches it ([`SfuCommand::Subscribe`]). Streams in the room are reported
//! with [`SfuEvent::Available`] either way.
//!
//! The encoder of a publication cannot be changed in place through the
//! LiveKit SDK (no public sender access), so new settings republish it
//! ([`SfuCommand::Publish`] again); viewers that watch it re-subscribe to
//! the new track by themselves ([`SubState`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use livekit::options::{AudioEncoding, TrackPublishOptions, VideoCodec, VideoEncoding};
use livekit::prelude::*;
use livekit::webrtc::audio_source::RtcAudioSource;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::rtp_parameters::DegradationPreference;
use livekit::webrtc::rtp_sender::VideoEncoderBackend;
use livekit::webrtc::video_source::RtcVideoSource;
use livekit::webrtc::video_source::native::NativeVideoSource;
use mvid_proto::StreamKind;
use mvid_proto::identity::parse_participant_identity;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::media::audio::OPUS_MAX_BITRATE;
use crate::media::audio_playback::AudioPlayback;
use crate::media::{FrameSink, Owner, TileKey, read_track};
use crate::settings::{Codec, StreamParams, pick_codec};
use crate::stats::{StatsReport, Via};

/// A remote stream in the room: (Mumble session, kind).
pub type StreamKey = (u32, StreamKind);

/// Encoder options of one publication (from the video settings).
#[derive(Clone, Debug, PartialEq)]
pub struct PublishParams {
    pub codec: VideoCodec,
    pub max_bitrate_bps: u64,
    pub max_fps: f64,
    pub simulcast: bool,
    pub degradation: DegradationPreference,
    /// The source carries mvid's own encoding (GPU) in this codec: publish
    /// it through libwebrtc's pass-through encoder, no simulcast.
    pub pre_encoded: Option<Codec>,
}

impl PublishParams {
    /// From the effective settings of a stream; the codec is the first
    /// preferred one this machine can encode.
    pub fn from_settings(p: &StreamParams, encodable: &[Codec]) -> Self {
        Self {
            codec: pick_codec(&p.codecs, encodable).to_livekit(),
            max_bitrate_bps: p.max_bitrate_bps(),
            max_fps: f64::from(p.max_fps),
            simulcast: p.simulcast,
            degradation: p.degradation.to_webrtc(),
            pre_encoded: None,
        }
    }
}

/// LiveKit publish options for `kind` with `p`.
pub fn publish_options(kind: StreamKind, p: &PublishParams) -> TrackPublishOptions {
    if let Some(codec) = p.pre_encoded {
        return TrackPublishOptions {
            simulcast: false,
            video_codec: codec.to_livekit(),
            video_encoder: VideoEncoderBackend::PreEncoded,
            ..publish_options(
                kind,
                &PublishParams {
                    pre_encoded: None,
                    ..p.clone()
                },
            )
        };
    }
    TrackPublishOptions {
        source: match kind {
            StreamKind::Screen => TrackSource::Screenshare,
            StreamKind::Camera => TrackSource::Camera,
        },
        simulcast: p.simulcast,
        video_codec: p.codec,
        video_encoding: Some(VideoEncoding {
            max_bitrate: p.max_bitrate_bps,
            max_framerate: p.max_fps,
        }),
        degradation_preference: Some(p.degradation),
        ..Default::default()
    }
}

/// LiveKit publish options for screen-share computer audio: Opus stereo
/// 128 kbps, no DTX, no RED (music, not voice).
pub fn screen_audio_options() -> TrackPublishOptions {
    TrackPublishOptions {
        source: TrackSource::ScreenshareAudio,
        stream: "screen".into(),
        dtx: false,
        red: false,
        stereo: true,
        audio_encoding: Some(AudioEncoding {
            max_bitrate: OPUS_MAX_BITRATE,
        }),
        ..Default::default()
    }
}

/// Commands for a running SFU session.
#[derive(Debug)]
pub enum SfuCommand {
    /// Publish (or republish with new options) the local source of `kind`.
    Publish {
        kind: StreamKind,
        source: NativeVideoSource,
        params: PublishParams,
        /// Computer audio published next to a screen share.
        audio: Option<NativeAudioSource>,
    },
    Unpublish {
        kind: StreamKind,
    },
    /// Stop publishing the screen share's computer audio (the video stays).
    UnpublishAudio,
    /// Publish computer audio next to the already published screen share
    /// (its capture started after the video). No-op when audio is published
    /// already or no screen share is.
    PublishAudio {
        audio: NativeAudioSource,
    },
    /// Receive this stream (the user watches it). Kept while it is not in
    /// the room, and applied again when it is published anew (new track id
    /// after a republish or reconnect).
    Subscribe {
        session: u32,
        kind: StreamKind,
    },
    /// Stop receiving it.
    Unsubscribe {
        session: u32,
        kind: StreamKind,
    },
    /// Send the WebRTC stats of `tile` (local publication or remote
    /// subscription) to `reply`.
    Stats {
        tile: TileKey,
        reply: mpsc::UnboundedSender<StatsReport>,
    },
    /// Extra receive buffering of watched streams (seconds; `None`: WebRTC's
    /// adaptive minimum), for running and future subscriptions.
    SetReceiveBuffer {
        seconds: Option<f64>,
    },
    Leave,
}

/// Events from an SFU session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SfuEvent {
    Connected {
        room: String,
    },
    /// The session ended (left, kicked, network, or connect failure).
    Ended {
        error: Option<String>,
    },
    /// A stream is published in the room (or no longer is). Nothing is
    /// received until it is subscribed.
    Available {
        session: u32,
        kind: StreamKind,
        on: bool,
    },
    /// A subscribed remote stream started or stopped rendering.
    RemoteStream {
        session: u32,
        kind: StreamKind,
        active: bool,
    },
    /// A local publish failed.
    PublishFailed {
        kind: StreamKind,
        error: String,
    },
    /// The screen share's computer audio could not be published (e.g. a
    /// bridge whose tokens do not grant `screen_share_audio`); the video
    /// stays published.
    AudioPublishFailed {
        error: String,
    },
}

/// Parameters for joining a room.
#[derive(Clone, Debug)]
pub struct SfuParams {
    pub url: String,
    pub token: String,
    /// Our own Mumble session (our participant is skipped when rendering).
    pub local_session: Option<u32>,
}

/// Map a config codec name to a LiveKit codec.
pub fn codec_from_name(name: &str) -> VideoCodec {
    match name {
        "vp9" => VideoCodec::VP9,
        "av1" => VideoCodec::AV1,
        "h264" => VideoCodec::H264,
        _ => VideoCodec::VP8,
    }
}

/// Map a LiveKit track source to our stream kind.
pub fn kind_from_source(source: TrackSource) -> Option<StreamKind> {
    match source {
        TrackSource::Screenshare => Some(StreamKind::Screen),
        TrackSource::Camera => Some(StreamKind::Camera),
        _ => None,
    }
}

/// What to do with a remote publication.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SubAction {
    /// Subscribe (`true`) or unsubscribe.
    Set(StreamKey, bool),
    /// Tell the controller the stream is (not) in the room.
    Available(StreamKey, bool),
}

/// Subscribe-on-watch bookkeeping: which streams are in the room (with
/// their track sid) and which ones the user watches.
#[derive(Default, Debug)]
struct SubState {
    available: HashMap<StreamKey, String>,
    wanted: HashSet<StreamKey>,
}

impl SubState {
    /// A publication (initial room state, or a new/re-published track).
    fn published(&mut self, key: StreamKey, sid: &str) -> Vec<SubAction> {
        let mut out = Vec::new();
        match self.available.insert(key, sid.to_string()) {
            Some(old) if old == sid => return out,
            Some(_) => {}
            None => out.push(SubAction::Available(key, true)),
        }
        if self.wanted.contains(&key) {
            out.push(SubAction::Set(key, true));
        }
        out
    }

    fn unpublished(&mut self, key: StreamKey, sid: &str) -> Vec<SubAction> {
        if self.available.get(&key).is_some_and(|s| s == sid) {
            self.available.remove(&key);
            return vec![SubAction::Available(key, false)];
        }
        Vec::new()
    }

    fn participant_left(&mut self, session: u32) -> Vec<SubAction> {
        let gone: Vec<StreamKey> = self
            .available
            .keys()
            .filter(|(s, _)| *s == session)
            .copied()
            .collect();
        gone.into_iter()
            .map(|k| {
                self.available.remove(&k);
                SubAction::Available(k, false)
            })
            .collect()
    }

    fn want(&mut self, key: StreamKey, on: bool) -> Vec<SubAction> {
        let changed = if on {
            self.wanted.insert(key)
        } else {
            self.wanted.remove(&key)
        };
        if changed && self.available.contains_key(&key) {
            vec![SubAction::Set(key, on)]
        } else {
            Vec::new()
        }
    }
}

/// Handle to a running SFU session task.
pub struct SfuSession {
    tx: mpsc::UnboundedSender<SfuCommand>,
    task: JoinHandle<()>,
}

impl SfuSession {
    /// Connect in the background. `id` is echoed to identify events from
    /// this session (sessions get replaced on channel changes).
    pub fn spawn(
        params: SfuParams,
        sink: Arc<dyn FrameSink>,
        playback: Option<Arc<AudioPlayback>>,
        events: mpsc::UnboundedSender<(u64, SfuEvent)>,
        id: u64,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let err = run(params, sink, playback, rx, &events, id).await.err();
            if let Some(e) = &err {
                tracing::warn!(error = %e, "sfu session ended with error");
            }
            let _ = events.send((id, SfuEvent::Ended { error: err }));
        });
        Self { tx, task }
    }

    /// A session without a room whose commands go to the returned
    /// receiver (controller tests).
    #[cfg(test)]
    pub(crate) fn detached() -> (Self, mpsc::UnboundedReceiver<SfuCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async {});
        (Self { tx, task }, rx)
    }

    pub fn send(&self, cmd: SfuCommand) {
        let _ = self.tx.send(cmd);
    }

    /// Ask the session to leave; it finishes in the background and is
    /// aborted if it does not finish in time. A session that is still
    /// connecting stops connecting at once (see [`run`]).
    pub fn leave(self) {
        let _ = self.tx.send(SfuCommand::Leave);
        let mut task = self.task;
        tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                tracing::warn!("sfu session did not leave in time; aborting it");
                task.abort();
            }
        });
    }
}

struct Remote {
    tile: TileKey,
    reader: JoinHandle<()>,
    track: RemoteVideoTrack,
    /// Whether the SFU forwards it (paused while nobody looks at it).
    enabled: bool,
}

/// A subscribed remote screen-audio track being played.
struct RemoteAudio {
    tile: TileKey,
    track: RemoteAudioTrack,
    /// Playback id ([`AudioPlayback::add`]).
    id: u64,
}

/// How long a stream nobody looks at keeps coming before it is paused
/// (minimizing and restoring right away, or a layout change, does not
/// pause it). Resuming is immediate.
const PAUSE_HIDDEN_AFTER: Duration = Duration::from_secs(2);

/// State of a connected session.
struct Session<'a> {
    room: Room,
    params: SfuParams,
    sink: Arc<dyn FrameSink>,
    events: &'a mpsc::UnboundedSender<(u64, SfuEvent)>,
    id: u64,
    published: HashMap<StreamKind, (TrackSid, LocalVideoTrack)>,
    /// Our screen share's computer audio.
    published_audio: Option<(TrackSid, LocalAudioTrack)>,
    remotes: HashMap<TrackSid, Remote>,
    pubs: HashMap<StreamKey, RemoteTrackPublication>,
    subs: SubState,
    /// Where received screen audio is played (`None`: ignored).
    playback: Option<Arc<AudioPlayback>>,
    /// Screen-audio publications in the room, subscribed together with
    /// their video (subscribe on watch).
    audio_pubs: HashMap<StreamKey, RemoteTrackPublication>,
    audio_remotes: HashMap<TrackSid, RemoteAudio>,
    /// Extra receive buffering ([`SfuCommand::SetReceiveBuffer`]).
    recv_buffer: Option<f64>,
}

impl Session<'_> {
    fn emit(&self, ev: SfuEvent) {
        let _ = self.events.send((self.id, ev));
    }

    /// The mvid stream a remote publication carries, if any.
    fn key_of(
        &self,
        participant: &RemoteParticipant,
        publication: &RemoteTrackPublication,
    ) -> Option<StreamKey> {
        if publication.kind() != TrackKind::Video {
            return None;
        }
        let kind = kind_from_source(publication.source())?;
        let identity = participant.identity();
        let Some((session, _hash)) = parse_participant_identity(identity.as_str()) else {
            tracing::debug!(identity = %identity.as_str(), "ignoring non-mvid participant");
            return None;
        };
        (Some(session) != self.params.local_session).then_some((session, kind))
    }

    /// The screen stream a remote screen-audio publication belongs to.
    fn audio_key_of(
        &self,
        participant: &RemoteParticipant,
        publication: &RemoteTrackPublication,
    ) -> Option<StreamKey> {
        if publication.kind() != TrackKind::Audio
            || publication.source() != TrackSource::ScreenshareAudio
        {
            return None;
        }
        let identity = participant.identity();
        let (session, _hash) = parse_participant_identity(identity.as_str())?;
        (Some(session) != self.params.local_session).then_some((session, StreamKind::Screen))
    }

    /// Stop playing the screen audio of `key`.
    fn end_audio(&mut self, key: StreamKey) {
        let tile = TileKey::remote(key.0, key.1);
        let sids: Vec<TrackSid> = self
            .audio_remotes
            .iter()
            .filter(|(_, r)| r.tile == tile)
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in sids {
            self.drop_audio(&sid);
        }
    }

    fn drop_audio(&mut self, sid: &TrackSid) {
        if let Some(r) = self.audio_remotes.remove(sid)
            && let Some(p) = &self.playback
        {
            p.remove_if(r.tile, r.id);
        }
    }

    fn apply(&mut self, actions: Vec<SubAction>) {
        for a in actions {
            match a {
                SubAction::Available((session, kind), on) => {
                    tracing::debug!(session, kind = kind.as_str(), on, "stream in the room");
                    if !on {
                        self.pubs.remove(&(session, kind));
                    }
                    self.emit(SfuEvent::Available { session, kind, on });
                }
                SubAction::Set(key, on) => {
                    if let Some(p) = self.pubs.get(&key) {
                        tracing::info!(
                            session = key.0,
                            kind = key.1.as_str(),
                            on,
                            "sfu subscription"
                        );
                        p.set_subscribed(on);
                    }
                    if let Some(a) = self.audio_pubs.get(&key)
                        && self.playback.is_some()
                    {
                        a.set_subscribed(on);
                    }
                    if !on {
                        self.end_remote(key);
                        self.end_audio(key);
                    }
                }
            }
        }
    }

    fn on_published(
        &mut self,
        participant: &RemoteParticipant,
        publication: RemoteTrackPublication,
    ) {
        if let Some(key) = self.audio_key_of(participant, &publication) {
            // Received only while its screen is watched. Publications start
            // unsubscribed (no auto-subscribe): only ask for the change, as
            // the room reports each publication twice (initial sync and
            // `Connected`) and a needless unsubscribe just before the watch's
            // subscribe used to race it (see vendor/livekit-0.12.1/MVID-PATCH.md).
            let watched = self.subs.wanted.contains(&key) && self.playback.is_some();
            tracing::debug!(session = key.0, sid = %publication.sid(), watched, "screen audio in the room");
            if watched && !publication.is_desired() {
                publication.set_subscribed(true);
            }
            self.audio_pubs.insert(key, publication);
            return;
        }
        let Some(key) = self.key_of(participant, &publication) else {
            return;
        };
        let sid = publication.sid();
        self.pubs.insert(key, publication);
        let actions = self.subs.published(key, sid.as_str());
        self.apply(actions);
    }

    /// Stop rendering `key` (unsubscribed by us).
    fn end_remote(&mut self, key: StreamKey) {
        let tile = TileKey::remote(key.0, key.1);
        let sids: Vec<TrackSid> = self
            .remotes
            .iter()
            .filter(|(_, r)| r.tile == tile)
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in sids {
            self.drop_remote(&sid);
        }
    }

    /// Pause (`disable`) the streams nobody looks at, resume the others.
    /// With `disable` false only resumes.
    fn sync_enabled(&mut self, disable: bool) {
        for r in self.remotes.values_mut() {
            let want = self.sink.wants(r.tile);
            if want == r.enabled || (!want && !disable) {
                continue;
            }
            let Owner::Remote(session) = r.tile.owner else {
                continue;
            };
            if let Some(p) = self.pubs.get(&(session, r.tile.kind)) {
                tracing::debug!(
                    session,
                    kind = r.tile.kind.as_str(),
                    on = want,
                    "remote video {}",
                    if want {
                        "resumed"
                    } else {
                        "paused (not visible)"
                    }
                );
                p.set_enabled(want);
                r.enabled = want;
            }
        }
    }

    fn drop_remote(&mut self, sid: &TrackSid) {
        if let Some(r) = self.remotes.remove(sid) {
            r.reader.abort();
            self.sink.on_end(r.tile);
            if let Owner::Remote(session) = r.tile.owner {
                self.emit(SfuEvent::RemoteStream {
                    session,
                    kind: r.tile.kind,
                    active: false,
                });
            }
        }
    }

    /// Initial room state: publications of participants already there
    /// (with auto-subscribe off, nothing is received until watched).
    fn sync_participants(&mut self) {
        for (_, participant) in self.room.remote_participants() {
            for (_, publication) in participant.track_publications() {
                self.on_published(&participant, publication);
            }
        }
    }

    async fn command(&mut self, cmd: SfuCommand) {
        match cmd {
            SfuCommand::Publish {
                kind,
                source,
                params,
                audio,
            } => {
                if let Some((sid, _)) = self.published.remove(&kind) {
                    let _ = self.room.local_participant().unpublish_track(&sid).await;
                }
                if kind == StreamKind::Screen {
                    self.unpublish_audio().await;
                }
                match publish(&self.room, kind, source, &params).await {
                    Ok(p) => {
                        self.published.insert(kind, p);
                        if let (StreamKind::Screen, Some(a)) = (kind, audio) {
                            match publish_audio(&self.room, a).await {
                                Ok(p) => self.published_audio = Some(p),
                                // Video goes on without audio.
                                Err(e) => self.audio_publish_failed(e),
                            }
                        }
                    }
                    Err(error) => self.emit(SfuEvent::PublishFailed { kind, error }),
                }
            }
            SfuCommand::Unpublish { kind } => {
                if kind == StreamKind::Screen {
                    self.unpublish_audio().await;
                }
                if let Some((sid, _)) = self.published.remove(&kind)
                    && let Err(e) = self.room.local_participant().unpublish_track(&sid).await
                {
                    tracing::warn!(error = %e, "unpublish failed");
                }
            }
            SfuCommand::UnpublishAudio => self.unpublish_audio().await,
            SfuCommand::PublishAudio { audio } => {
                if self.published.contains_key(&StreamKind::Screen)
                    && self.published_audio.is_none()
                {
                    match publish_audio(&self.room, audio).await {
                        Ok(p) => self.published_audio = Some(p),
                        Err(e) => self.audio_publish_failed(e),
                    }
                }
            }
            SfuCommand::Subscribe { session, kind } => {
                let a = self.subs.want((session, kind), true);
                self.apply(a);
            }
            SfuCommand::Unsubscribe { session, kind } => {
                let a = self.subs.want((session, kind), false);
                self.apply(a);
                self.end_remote((session, kind));
                if let Some(p) = self.audio_pubs.get(&(session, kind)) {
                    p.set_subscribed(false);
                }
                self.end_audio((session, kind));
            }
            SfuCommand::Stats { tile, reply } => self.stats(tile, reply),
            SfuCommand::SetReceiveBuffer { seconds } => {
                self.recv_buffer = seconds;
                for r in self.remotes.values() {
                    r.track.set_jitter_buffer_minimum_delay(seconds);
                }
                for a in self.audio_remotes.values() {
                    a.track.set_jitter_buffer_minimum_delay(seconds);
                }
            }
            SfuCommand::Leave => {}
        }
    }

    fn audio_publish_failed(&self, e: impl std::fmt::Display) {
        tracing::warn!(error = %e, "screen audio not published");
        self.emit(SfuEvent::AudioPublishFailed {
            error: e.to_string(),
        });
    }

    async fn unpublish_audio(&mut self) {
        if let Some((sid, _)) = self.published_audio.take()
            && let Err(e) = self.room.local_participant().unpublish_track(&sid).await
        {
            tracing::warn!(error = %e, "unpublish screen audio failed");
        }
    }

    /// Fetch stats in the background (never blocks room events).
    fn stats(&self, tile: TileKey, reply: mpsc::UnboundedSender<StatsReport>) {
        match tile.owner {
            Owner::Local => {
                if let Some((_, track)) = self.published.get(&tile.kind) {
                    let track = track.clone();
                    let audio = (tile.kind == StreamKind::Screen)
                        .then(|| self.published_audio.as_ref().map(|(_, t)| t.clone()))
                        .flatten();
                    tokio::spawn(async move {
                        match track.get_stats().await {
                            Ok(mut stats) => {
                                if let Some(a) = audio
                                    && let Ok(more) = a.get_stats().await
                                {
                                    stats.extend(more);
                                }
                                let _ = reply.send(StatsReport {
                                    tile,
                                    via: Via::Sfu,
                                    stats,
                                });
                            }
                            Err(e) => tracing::debug!(error = %e, "sfu publish stats"),
                        }
                    });
                }
            }
            Owner::Remote(_) => {
                if let Some(r) = self.remotes.values().find(|r| r.tile == tile) {
                    let track = r.track.clone();
                    let audio = self
                        .audio_remotes
                        .values()
                        .find(|a| a.tile == tile)
                        .map(|a| a.track.clone());
                    tokio::spawn(async move {
                        match track.get_stats().await {
                            Ok(mut stats) => {
                                if let Some(a) = audio
                                    && let Ok(more) = a.get_stats().await
                                {
                                    stats.extend(more);
                                }
                                let _ = reply.send(StatsReport {
                                    tile,
                                    via: Via::Sfu,
                                    stats,
                                });
                            }
                            Err(e) => tracing::debug!(error = %e, "sfu receive stats"),
                        }
                    });
                }
            }
        }
    }

    /// A screen-audio subscription arrived: play it if its screen is still
    /// watched.
    fn audio_subscribed(
        &mut self,
        participant: &RemoteParticipant,
        publication: &RemoteTrackPublication,
        audio: RemoteAudioTrack,
    ) {
        let Some(key) = self.audio_key_of(participant, publication) else {
            return;
        };
        let Some(playback) = self.playback.clone() else {
            publication.set_subscribed(false);
            return;
        };
        if !self.subs.wanted.contains(&key) {
            publication.set_subscribed(false);
            return;
        }
        let tile = TileKey::remote(key.0, key.1);
        tracing::info!(session = key.0, "subscribed to remote screen audio");
        let id = playback.add(tile, audio.rtc_track());
        let sid = publication.sid();
        self.audio_remotes
            .retain(|s, r| r.tile != tile || *s == sid);
        self.audio_remotes.insert(
            sid,
            RemoteAudio {
                tile,
                track: audio,
                id,
            },
        );
    }

    /// Handle one room event; `Err` ends the session.
    fn event(&mut self, ev: RoomEvent) -> Result<(), String> {
        match ev {
            RoomEvent::Connected {
                participants_with_tracks,
            } => {
                for (participant, pubs) in participants_with_tracks {
                    for publication in pubs {
                        self.on_published(&participant, publication);
                    }
                }
            }
            RoomEvent::TrackPublished {
                publication,
                participant,
            } => self.on_published(&participant, publication),
            RoomEvent::TrackUnpublished {
                publication,
                participant,
            } => {
                if let Some(key) = self.audio_key_of(&participant, &publication) {
                    if self
                        .audio_pubs
                        .get(&key)
                        .is_some_and(|p| p.sid() == publication.sid())
                    {
                        self.audio_pubs.remove(&key);
                    }
                    self.drop_audio(&publication.sid());
                    return Ok(());
                }
                if let Some(key) = self.key_of(&participant, &publication) {
                    let a = self.subs.unpublished(key, publication.sid().as_str());
                    self.apply(a);
                }
                self.drop_remote(&publication.sid());
            }
            RoomEvent::ParticipantDisconnected(participant) => {
                let identity = participant.identity();
                if let Some((session, _)) = parse_participant_identity(identity.as_str()) {
                    let a = self.subs.participant_left(session);
                    self.apply(a);
                    let key = (session, StreamKind::Screen);
                    self.audio_pubs.remove(&key);
                    self.end_audio(key);
                }
            }
            RoomEvent::TrackSubscribed {
                track,
                publication,
                participant,
            } => {
                track.set_jitter_buffer_minimum_delay(self.recv_buffer);
                let video = match track {
                    RemoteTrack::Video(v) => v,
                    RemoteTrack::Audio(audio) => {
                        self.audio_subscribed(&participant, &publication, audio);
                        return Ok(());
                    }
                };
                let Some((session, kind)) = self.key_of(&participant, &publication) else {
                    return Ok(());
                };
                if !self.subs.wanted.contains(&(session, kind)) {
                    // Not (or no longer) watched: e.g. unwatched while the
                    // subscription was on its way.
                    publication.set_subscribed(false);
                    return Ok(());
                }
                let tile = TileKey::remote(session, kind);
                tracing::info!(session, kind = kind.as_str(), "subscribed to remote video");
                let reader = tokio::spawn(read_track(video.rtc_track(), tile, self.sink.clone()));
                let remote = Remote {
                    tile,
                    reader,
                    track: video,
                    enabled: true,
                };
                if !publication.is_enabled() {
                    publication.set_enabled(true); // resubscribed after a pause
                }
                if let Some(old) = self.remotes.insert(publication.sid(), remote) {
                    old.reader.abort();
                }
                self.emit(SfuEvent::RemoteStream {
                    session,
                    kind,
                    active: true,
                });
            }
            RoomEvent::TrackUnsubscribed { publication, .. } => {
                self.drop_remote(&publication.sid());
                self.drop_audio(&publication.sid());
            }
            RoomEvent::TrackSubscriptionFailed {
                participant,
                error,
                track_sid,
            } => {
                tracing::warn!(
                    identity = %participant.identity().as_str(),
                    sid = %track_sid,
                    error = %error,
                    "sfu subscription failed"
                );
            }
            RoomEvent::LocalTrackRepublished {
                publication, track, ..
            } => {
                // Reconnects republish with a new sid: keep it for unpublish.
                match (kind_from_source(publication.source()), track) {
                    (Some(kind), LocalTrack::Video(video)) => {
                        self.published.insert(kind, (publication.sid(), video));
                    }
                    (None, LocalTrack::Audio(audio))
                        if publication.source() == TrackSource::ScreenshareAudio =>
                    {
                        self.published_audio = Some((publication.sid(), audio));
                    }
                    _ => {}
                }
            }
            RoomEvent::Disconnected { reason } => {
                return Err(format!("disconnected from the SFU: {reason:?}"));
            }
            RoomEvent::Reconnecting => tracing::info!("sfu reconnecting"),
            RoomEvent::Reconnected => tracing::info!("sfu reconnected"),
            _ => {}
        }
        Ok(())
    }
}

async fn run(
    params: SfuParams,
    sink: Arc<dyn FrameSink>,
    playback: Option<Arc<AudioPlayback>>,
    mut rx: mpsc::UnboundedReceiver<SfuCommand>,
    events: &mpsc::UnboundedSender<(u64, SfuEvent)>,
    id: u64,
) -> Result<(), String> {
    let mut opts = RoomOptions::default();
    // Subscribe on watch: nothing is received (server and viewer
    // bandwidth) until the user watches a stream.
    opts.auto_subscribe = false;
    opts.adaptive_stream = true;
    opts.dynacast = true;
    tracing::info!(url = %params.url, "joining LiveKit room");
    // Keep reading commands while connecting: a Leave (channel change) must
    // cancel the join instead of publishing into the old channel's room.
    let mut pending: Vec<SfuCommand> = Vec::new();
    let (url, token) = (params.url.clone(), params.token.clone());
    let connect = tokio::time::timeout(Duration::from_secs(20), Room::connect(&url, &token, opts));
    tokio::pin!(connect);
    let (room, mut room_events) = loop {
        tokio::select! {
            r = &mut connect => {
                break r
                    .map_err(|_| "connecting to the SFU timed out".to_string())?
                    .map_err(|e| format!("connecting to the SFU failed: {e}"))?;
            }
            cmd = rx.recv() => match cmd {
                Some(SfuCommand::Leave) | None => {
                    tracing::info!("left before the SFU connection was up");
                    return Ok(());
                }
                Some(c) => pending.push(c),
            },
        }
    };
    // Commands that arrived while the connect future completed.
    while let Ok(c) = rx.try_recv() {
        pending.push(c);
    }
    if pending.iter().any(|c| matches!(c, SfuCommand::Leave)) {
        tracing::info!("left right after the SFU connection came up");
        if let Err(e) = room.close().await {
            tracing::debug!(error = %e, "room close");
        }
        return Ok(());
    }
    let room_name = room.name();
    tracing::info!(room = %room_name, "joined LiveKit room");
    let _ = events.send((id, SfuEvent::Connected { room: room_name }));

    let mut s = Session {
        room,
        params,
        sink,
        events,
        id,
        published: HashMap::new(),
        published_audio: None,
        remotes: HashMap::new(),
        pubs: HashMap::new(),
        subs: SubState::default(),
        playback,
        audio_pubs: HashMap::new(),
        audio_remotes: HashMap::new(),
        recv_buffer: None,
    };

    // Net effect of what was queued while connecting (a Publish followed by
    // an Unpublish of the same kind publishes nothing; audio commands edit
    // the screen entry in order); watches in order.
    type Wanted = Option<(NativeVideoSource, PublishParams, Option<NativeAudioSource>)>;
    let mut wanted: HashMap<StreamKind, Wanted> = HashMap::new();
    // Screen audio switched on/off with no queued screen Publish to carry it.
    let mut audio_cmd: Option<Option<NativeAudioSource>> = None;
    for c in pending {
        match c {
            SfuCommand::Publish {
                kind,
                source,
                params,
                audio,
            } => {
                wanted.insert(kind, Some((source, params, audio)));
            }
            SfuCommand::UnpublishAudio | SfuCommand::PublishAudio { .. } => {
                let audio = match c {
                    SfuCommand::PublishAudio { audio } => Some(audio),
                    _ => None,
                };
                match wanted.get_mut(&StreamKind::Screen) {
                    Some(Some((_, _, a))) => *a = audio,
                    Some(None) => {}
                    None => audio_cmd = Some(audio),
                }
            }
            SfuCommand::Unpublish { kind } => {
                wanted.insert(kind, None);
            }
            SfuCommand::Subscribe { session, kind } => {
                s.subs.want((session, kind), true);
            }
            SfuCommand::Unsubscribe { session, kind } => {
                s.subs.want((session, kind), false);
            }
            SfuCommand::SetReceiveBuffer { seconds } => s.recv_buffer = seconds,
            SfuCommand::Stats { .. } | SfuCommand::Leave => {}
        }
    }
    // Participants already in the room (their TrackPublished events came
    // before our event receiver existed; RoomEvent::Connected repeats them).
    s.sync_participants();
    for (kind, w) in wanted {
        if let Some((source, params, audio)) = w {
            s.command(SfuCommand::Publish {
                kind,
                source,
                params,
                audio,
            })
            .await;
        }
    }
    match audio_cmd {
        Some(Some(audio)) => s.command(SfuCommand::PublishAudio { audio }).await,
        Some(None) => s.unpublish_audio().await,
        None => {}
    }

    // Pause streams nobody looks at (window minimized or covered).
    let mut demand = s.sink.demand_changes();
    let mut pause_at: Option<tokio::time::Instant> = None;
    let result = loop {
        tokio::select! {
            r = async {
                match demand.as_mut() {
                    Some(d) => d.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if r.is_err() {
                    demand = None;
                } else {
                    s.sync_enabled(false);
                    pause_at = Some(tokio::time::Instant::now() + PAUSE_HIDDEN_AFTER);
                }
            }
            _ = async {
                match pause_at {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            } => {
                pause_at = None;
                s.sync_enabled(true);
            }
            cmd = rx.recv() => match cmd {
                Some(SfuCommand::Leave) | None => break Ok(()),
                Some(c) => s.command(c).await,
            },
            ev = room_events.recv() => match ev {
                None => break Err("room event stream closed".to_string()),
                Some(ev) => {
                    if let Err(e) = s.event(ev) {
                        break Err(e);
                    }
                }
            },
        }
    };

    let sids: Vec<TrackSid> = s.remotes.keys().cloned().collect();
    for sid in sids {
        if let Some(r) = s.remotes.remove(&sid) {
            r.reader.abort();
            s.sink.on_end(r.tile);
        }
    }
    let sids: Vec<TrackSid> = s.audio_remotes.keys().cloned().collect();
    for sid in sids {
        s.drop_audio(&sid);
    }
    if let Err(e) = s.room.close().await {
        tracing::debug!(error = %e, "room close");
    }
    result
}

async fn publish(
    room: &Room,
    kind: StreamKind,
    source: NativeVideoSource,
    params: &PublishParams,
) -> Result<(TrackSid, LocalVideoTrack), String> {
    let name = match kind {
        StreamKind::Screen => "screen",
        StreamKind::Camera => "camera",
    };
    let track = LocalVideoTrack::create_video_track(name, RtcVideoSource::Native(source));
    let opts = publish_options(kind, params);
    let publication = room
        .local_participant()
        .publish_track(LocalTrack::Video(track.clone()), opts)
        .await
        .map_err(|e| format!("publish {name}: {e}"))?;
    tracing::info!(
        kind = name,
        sid = %publication.sid(),
        codec = ?params.codec,
        max_kbps = params.max_bitrate_bps / 1000,
        max_fps = params.max_fps,
        simulcast = params.simulcast,
        "published to SFU"
    );
    Ok((publication.sid(), track))
}

async fn publish_audio(
    room: &Room,
    source: NativeAudioSource,
) -> Result<(TrackSid, LocalAudioTrack), String> {
    let track = LocalAudioTrack::create_audio_track("screen-audio", RtcAudioSource::Native(source));
    let publication = room
        .local_participant()
        .publish_track(LocalTrack::Audio(track.clone()), screen_audio_options())
        .await
        .map_err(|e| format!("publish screen audio: {e}"))?;
    tracing::info!(sid = %publication.sid(), "published screen audio to SFU");
    Ok((publication.sid(), track))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_options_follow_settings() {
        use crate::settings::{Quality, ScreenContent, preset};
        let p = preset(StreamKind::Screen, Quality::Balanced, ScreenContent::Text);
        let pp = PublishParams::from_settings(&p, &[Codec::Vp8, Codec::Vp9]);
        assert_eq!(pp.codec, VideoCodec::VP9);
        let o = publish_options(StreamKind::Screen, &pp);
        assert_eq!(o.source, TrackSource::Screenshare);
        assert!(!o.simulcast);
        let enc = o.video_encoding.expect("encoding set");
        assert_eq!((enc.max_bitrate, enc.max_framerate), (1_500_000, 15.0));
        assert_eq!(
            o.degradation_preference,
            Some(DegradationPreference::MaintainResolution)
        );
        // VP9 not encodable here: VP8.
        assert_eq!(
            PublishParams::from_settings(&p, &[Codec::Vp8]).codec,
            VideoCodec::VP8
        );
        let cam = preset(StreamKind::Camera, Quality::Auto, ScreenContent::Text);
        let o = publish_options(
            StreamKind::Camera,
            &PublishParams::from_settings(&cam, &[Codec::Vp8]),
        );
        assert!(o.simulcast);
        assert_eq!(o.source, TrackSource::Camera);
        assert_eq!(
            o.degradation_preference,
            Some(DegradationPreference::MaintainFramerate)
        );
    }

    /// Subscribe on watch: nothing is subscribed until wanted; a wanted
    /// stream is subscribed when (re)published, also with a new track sid.
    #[test]
    fn subscriptions_follow_watches_and_republishes() {
        use SubAction::{Available, Set};
        let k = (6, StreamKind::Screen);
        let mut s = SubState::default();
        assert_eq!(s.published(k, "TR_1"), vec![Available(k, true)]);
        assert_eq!(s.published(k, "TR_1"), vec![], "repeat (Connected + sync)");
        assert_eq!(s.want(k, true), vec![Set(k, true)]);
        assert_eq!(s.want(k, true), vec![]);
        // Republish (new settings / reconnect): unpublished, then a new sid.
        assert_eq!(s.unpublished(k, "TR_old"), vec![], "stale sid ignored");
        assert_eq!(s.unpublished(k, "TR_1"), vec![Available(k, false)]);
        assert_eq!(
            s.published(k, "TR_2"),
            vec![Available(k, true), Set(k, true)]
        );
        // Replaced without an unpublish in between: subscribe again.
        assert_eq!(s.published(k, "TR_3"), vec![Set(k, true)]);
        assert_eq!(s.want(k, false), vec![Set(k, false)]);
        assert_eq!(s.published(k, "TR_4"), vec![]);
        // Watched before it is in the room: subscribed when it shows up.
        let c = (7, StreamKind::Camera);
        assert_eq!(s.want(c, true), vec![]);
        assert_eq!(
            s.published(c, "TR_9"),
            vec![Available(c, true), Set(c, true)]
        );
        assert_eq!(s.participant_left(7), vec![Available(c, false)]);
        assert_eq!(s.participant_left(7), vec![]);
    }

    #[test]
    fn screen_audio_is_stereo_music() {
        let o = screen_audio_options();
        assert_eq!(o.source, TrackSource::ScreenshareAudio);
        assert!(o.stereo && !o.dtx && !o.red);
        assert_eq!(o.audio_encoding.map(|e| e.max_bitrate), Some(128_000));
    }

    #[test]
    fn mappings() {
        assert_eq!(codec_from_name("vp9"), VideoCodec::VP9);
        assert_eq!(codec_from_name("bogus"), VideoCodec::VP8);
        assert_eq!(
            kind_from_source(TrackSource::Screenshare),
            Some(StreamKind::Screen)
        );
        assert_eq!(
            kind_from_source(TrackSource::Camera),
            Some(StreamKind::Camera)
        );
        assert_eq!(kind_from_source(TrackSource::Microphone), None);
    }
}

#[cfg(test)]
mod leave_tests {
    use super::*;
    use crate::media::FrameStore;

    /// A Leave sent while the connection attempt is still pending ends the
    /// session right away (no Publish into the old room afterwards).
    #[tokio::test]
    async fn leave_while_connecting_ends_promptly() {
        // A listener that accepts TCP but never answers: Room::connect hangs.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = tokio::spawn(async move {
            let mut conns = Vec::new();
            while let Ok((c, _)) = listener.accept().await {
                conns.push(c);
            }
        });
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let s = SfuSession::spawn(
            SfuParams {
                url: format!("ws://127.0.0.1:{port}"),
                token: "t".into(),
                local_session: None,
            },
            Arc::new(FrameStore::new(30, 64)),
            None,
            ev_tx,
            1,
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = tokio::time::Instant::now();
        s.leave();
        let ev = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .expect("session did not end after Leave")
            .unwrap();
        assert_eq!(ev, (1, SfuEvent::Ended { error: None }));
        assert!(started.elapsed() < Duration::from_secs(3));
        hold.abort();
    }
}
