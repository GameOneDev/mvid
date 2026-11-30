# Third-party notices

mvid itself is licensed under the MIT license (see [`LICENSE`](LICENSE)).
mvid's source tree and binary releases also contain third-party code that is
under its own license. This file lists that code and reproduces the notices
those licenses require.

Release artifacts carry these notices as follows:

| Artifact | Notices inside |
|---|---|
| `mvid-<ver>.mumble_plugin` | `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.html` (next to `manifest.xml`) |
| `mvid-<ver>-macos.zip` (`mvid.app`) | `Contents/Resources/`: `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.html`, `LICENSE-libwebrtc.md`, `NOTICE-webrtc-sys.md` |
| `mvid-app-<ver>-setup.exe` / Windows zip | install directory: the same five files as the macOS app |
| Linux app archive | the same five files, next to the binary |
| `mvid-bridge` archive | `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.html` |
| `mvid-bridge` container image | `/usr/share/doc/mvid-bridge/`: `LICENSE`, `THIRD_PARTY_NOTICES.md` |

- `THIRD_PARTY_LICENSES.html` is generated at release time by
  [cargo-about](https://github.com/EmbarkStudios/cargo-about) (configuration:
  `about.toml`, template: `about.hbs`). It reproduces the copyright notices and
  full license texts of every Rust crate compiled into mvid's binaries,
  including the Apache License 2.0, the egui default fonts' licenses
  (Ubuntu Font Licence 1.0, SIL OFL 1.1) and the IJG license of mozjpeg.
- `LICENSE-libwebrtc.md` is the `LICENSE.md` that ships inside the prebuilt
  libwebrtc archive downloaded by `webrtc-sys` (see below).
- `NOTICE-webrtc-sys.md` is the `NOTICE.md` of the `webrtc-sys` crate
  (copied into this repository as `packaging/notices/webrtc-sys-NOTICE.md`),
  which Apache-2.0 section 4(d) requires to be passed on.

The packaging scripts copy all of these with `scripts/stage-notices.sh`.
`cargo deny check licenses` (configured in `deny.toml`) enforces the allowed
set of licenses in CI. To generate the crate license report locally:

```sh
cargo install --locked cargo-about --features cli   # once
cargo about generate --locked --workspace -o THIRD_PARTY_LICENSES.html about.hbs
```

---

## Mumble (vendored files)

Files:

- `vendor/mumble/Mumble.proto`
- `vendor/mumble/MumblePlugin.h` (plugin API 1.2.0)
- `vendor/mumble/MumbleProtocol.h`
- `crates/mvid-devserver/proto/MumbleUDP.proto`

These are copied from [mumble-voip/mumble](https://github.com/mumble-voip/mumble)
v1.5.857. `Mumble.proto` is compiled by `mvid-mumble` (and so reaches
`mvid-bridge`, `mvid-devserver` and the tests through it), `MumbleUDP.proto`
by `mvid-devserver`, and `mvid-plugin` contains bindings generated from
`MumblePlugin.h` and `MumbleProtocol.h`. Their headers say "Use of this source code
is governed by a BSD-style license that can be found in the LICENSE file at
the root of the Mumble source tree". That license is:

```text
Copyright (C) 2005-2022 The Mumble Developers

All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

- Redistributions of source code must retain the above copyright notice,
  this list of conditions and the following disclaimer.
- Redistributions in binary form must reproduce the above copyright notice,
  this list of conditions and the following disclaimer in the documentation
  and/or other materials provided with the distribution.
- Neither the name of The Mumble Developers nor the names of its
  contributors may be used to endorse or promote products derived from this
  software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE FOUNDATION OR
CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

"Mumble" is used only to describe compatibility. mvid is not affiliated with
or endorsed by the Mumble project.

## WebRTC (libwebrtc), in mvid-app

`mvid-app` statically links a prebuilt libwebrtc that the `webrtc-sys` crate
(LiveKit) downloads from
[livekit/rust-sdks releases](https://github.com/livekit/rust-sdks/releases)
at build time. WebRTC is licensed under the BSD-3-Clause license below, plus
Google's additional IP rights grant (patents), also below.

The prebuilt archive also contains third-party code with its own licenses,
among them abseil-cpp, BoringSSL, dav1d, FFmpeg, libaom, libc++,
libjpeg-turbo, libsrtp, libvpx, libyuv, openh264, Opus, Perfetto, pffft,
protobuf, rnnoise and zlib. Their full license texts are in the archive's
`LICENSE.md`, which every mvid-app release ships as `LICENSE-libwebrtc.md`.
Note that the FFmpeg part of that build is licensed under the GNU LGPL 2.1
or later; see `LICENSE-libwebrtc.md` for the text.

```text
Copyright (c) 2011, The WebRTC project authors. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

  * Redistributions of source code must retain the above copyright
    notice, this list of conditions and the following disclaimer.

  * Redistributions in binary form must reproduce the above copyright
    notice, this list of conditions and the following disclaimer in
    the documentation and/or other materials provided with the
    distribution.

  * Neither the name of Google nor the names of its contributors may
    be used to endorse or promote products derived from this software
    without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

```text
Additional IP Rights Grant (Patents)

"This implementation" means the copyrightable works distributed by
Google as part of the WebRTC code package.

Google hereby grants to you a perpetual, worldwide, non-exclusive,
no-charge, irrevocable (except as stated in this section) patent
license to make, have made, use, offer to sell, sell, import,
transfer, and otherwise run, modify and propagate the contents of this
implementation of the WebRTC code package, where such license applies
only to those patent claims, both currently owned by Google and
acquired in the future, licensable by Google that are necessarily
infringed by this implementation of the WebRTC code package. This
grant does not include claims that would be infringed only as a
consequence of further modification of this implementation. If you or
your agent or exclusive licensee institute or order or agree to the
institution of patent litigation against any entity (including a
cross-claim or counterclaim in a lawsuit) alleging that this
implementation of the WebRTC code package or any code incorporated
within this implementation of the WebRTC code package constitutes
direct or contributory patent infringement, or inducement of patent
infringement, then any patent rights granted to you under this License
for this implementation of the WebRTC code package shall terminate as
of the date such litigation is filed.
```

## LiveKit Rust SDK, in mvid-app and mvid-bridge

`livekit`, `livekit-api`, `livekit-protocol`, `libwebrtc`, `webrtc-sys` and
the other `livekit-*` crates from
[livekit/rust-sdks](https://github.com/livekit/rust-sdks) are
Copyright LiveKit, Inc. and licensed under the
[Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0).
`mvid-app` uses `livekit` (SFU mode and the libwebrtc bindings);
`mvid-bridge` uses `livekit-api` (access tokens, room service, webhooks).

`webrtc-sys` also carries a `NOTICE.md` (patches by Wandbox LLC, tnoho and
Shiguredo Inc. under Apache-2.0; build system ideas from arcas-io under MIT).
It is reproduced in `packaging/notices/webrtc-sys-NOTICE.md` and shipped as
`NOTICE-webrtc-sys.md` with every mvid-app artifact.

"LiveKit" is a trademark of LiveKit, Inc. It is used only to describe
compatibility. mvid is not affiliated with or endorsed by LiveKit, Inc.

## Other Rust crates

| Used by | Notable crates | Licenses |
|---|---|---|
| mvid-app | egui / eframe / wgpu, nokhwa (camera), tokio, interprocess | MIT, Apache-2.0, MIT OR Apache-2.0, 0BSD, IJG, OFL-1.1, Ubuntu-font-1.0 |
| mvid-plugin | tokio, interprocess, tracing | MIT, MIT OR Apache-2.0, 0BSD |
| mvid-bridge, mvid-devserver | tokio, rustls, ring, prost, axum, clap | MIT, Apache-2.0, ISC, BSD-3-Clause |
| mvid-proto | ciborium, flate2, crypto_box | MIT OR Apache-2.0, Apache-2.0 |

Two items in the mvid-app dependency tree need a specific mention:

- **mozjpeg / mozjpeg-sys** (via nokhwa, camera capture): this software is
  based in part on the work of the Independent JPEG Group (IJG license; also
  Zlib and BSD-3-Clause for libjpeg-turbo).
- **epaint_default_fonts** (via egui): bundles the Ubuntu font (Ubuntu Font
  Licence 1.0) and Noto Emoji / emoji-icon-font (SIL Open Font License 1.1).

Their full license texts are in `THIRD_PARTY_LICENSES.html`.

With the `rustls-tls-webpki-roots` feature the Mozilla root certificate list
is embedded (`webpki-roots`, CDLA-Permissive-2.0). The full set of allowed
licenses is in `deny.toml`.

## Containers in `deploy/` (not linked into mvid)

The example deployment runs these as separate containers. They are not part
of any mvid binary:

- `livekit/livekit-server`: Apache-2.0
- `caddy`: Apache-2.0
- `mumblevoip/mumble-server` (test profile only): BSD-3-Clause
