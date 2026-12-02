# Local patch of libwebrtc 0.4.2 (crates.io)

Copied from the crates.io package `libwebrtc-0.4.2` (minus its `Cargo.lock`)
and wired in via `[patch.crates-io]` in the workspace `Cargo.toml`. Changes
(search for "mvid patch"):

* `RtpReceiver::set_jitter_buffer_minimum_delay(Option<f64>)`: exposes the
  `webrtc-sys` call of the same name (WebRTC's `jitterBufferTarget`), used
  for mvid's "extra buffering while watching" setting.
* `NativeVideoSource::new_encoded_screencast`: a pre-encoded (pass-through)
  source that declares screen content. Upstream's `new_encoded` always
  passes `is_screencast = false`, so GPU-encoded screen shares missed
  WebRTC's screen-share sender behaviour, notably periodic bandwidth
  probing while the picture is static: the estimate then stayed low and
  busy moments came out blurry.
* `#![allow(warnings)]` / `#![allow(clippy::all)]` in `src/lib.rs` (path
  dependencies are not lint-capped).

When upgrading libwebrtc, re-apply or drop the patch if upstream gained
equivalents.
