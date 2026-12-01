# Local patch of livekit 0.12.1 (crates.io)

Copied verbatim from the crates.io package `livekit-0.12.1` and wired in via
`[patch.crates-io]` in the workspace `Cargo.toml`. Only change:

* `TrackPublishOptions::stereo: bool` (default `false`); when set on an audio
  track, `prepare_publish` sets `AddTrackRequest.stereo = true` and pushes
  `AudioTrackFeature::TfStereo`. LiveKit server (participant_sdp.go) otherwise
  removes `stereo=1` from the publisher answer, so screen-share audio would be
  encoded as mono voice. See docs/design/audio-streaming.md.

When upgrading livekit, re-apply (search for "mvid patch") or drop the patch if
upstream gained an equivalent option.
* `#![allow(warnings)]` in `src/lib.rs` (path dependencies are not lint-capped).
* `RemoteParticipant::add_publication_inner` (`src/room/participant/remote_participant.rs`):
  subscription updates (`UpdateSubscription`) of a publication are sent in
  call order from one task per publication. Upstream spawned one task per
  `set_subscribed` call, so `set_subscribed(false)` then `set_subscribed(true)`
  within a millisecond could reach the SFU reordered and leave the track
  unsubscribed (screen audio never arrived in the app when watching right
  after joining a room that already had the screen published).
* `RemoteTrack` / `RemoteVideoTrack` / `RemoteAudioTrack`
  `::set_jitter_buffer_minimum_delay(Option<f64>)`: extra receive buffering
  of a subscribed track (via the patched libwebrtc `RtpReceiver`, see
  `vendor/libwebrtc-0.4.2/MVID-PATCH.md`), for mvid's "extra buffering while
  watching" setting.
