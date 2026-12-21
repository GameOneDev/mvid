# Contributing to mvid

Thanks for your interest in mvid! Bug reports, testing on platforms we have
not covered yet (Windows, Linux, Wayland compositors), documentation fixes and
code are all welcome.

- **Bugs and feature ideas:** open an issue using the templates.
- **Security problems:** do not open a public issue; see [SECURITY.md](SECURITY.md).
- **Bigger changes** (protocol, IPC, new dependencies, UI redesigns): please
  open an issue first so we can agree on the approach.

By contributing you agree that your contributions are licensed under the
project's [MIT license](LICENSE), and that you follow the
[Code of Conduct](CODE_OF_CONDUCT.md).

## Getting started

Read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how the pieces fit
together and [docs/DEVELOPING.md](docs/DEVELOPING.md) for the full developer
guide (workspace layout, local multi-client setup, end-to-end tests,
packaging). [docs/PROTOCOL.md](docs/PROTOCOL.md) is the wire contract.

### Toolchain

- Rust stable, 1.92 or newer (edition 2024): `rustup update stable`.
- **Plugin, bridge, dev server, libraries:** nothing else. The plugin's FFI
  bindings are committed (`crates/mvid-plugin/src/ffi_generated.rs`); only
  regenerating them with `crates/mvid-plugin/scripts/regen-bindings.sh` needs
  libclang. `prost-build` uses a vendored `protoc`.
- **macOS plugin (universal):**
  `rustup target add aarch64-apple-darwin x86_64-apple-darwin`.
- **App (`mvid-app`)**, which links libwebrtc:
  - macOS: Xcode command line tools.
  - Windows: Visual Studio 2022 Build Tools (C++ workload), LLVM with
    `LIBCLANG_PATH` set.
  - Linux: clang 21 or newer (Ubuntu 24.04 ships 18; use an LLVM release or
    apt.llvm.org) and the packages listed in
    [packaging/linux/README.md](packaging/linux/README.md#build-dependencies-debianubuntu).

### The prebuilt libwebrtc download

The first build of `mvid-app` (or anything that links it, such as the
`mvid-e2e` tests) makes `webrtc-sys` download a prebuilt libwebrtc from
LiveKit's GitHub releases: 115–280 MB per target, extracted into the cargo
target directory (`<target>/[<triple>/]<profile>/build/scratch-*/out/livekit_webrtc/`).
Each new target directory downloads it again. To download it once and reuse
it:

```sh
export LK_CUSTOM_WEBRTC="$(scripts/fetch-libwebrtc.sh)"   # cached in ~/.cache/mvid/libwebrtc
```

The script reads the libwebrtc version from the `webrtc-sys-build` crate that
`Cargo.lock` pins, so it always matches what cargo would download. CI uses the
same script.

### `-ObjC` on macOS

libwebrtc's Objective-C codec factories live in categories inside a static
library. Without the `-ObjC` linker flag the linker drops them and the process
aborts with "unrecognized selector" when the codec factory is created.
`crates/mvid-app/build.rs` and `crates/mvid-e2e/build.rs` pass it. Because
`cargo:rustc-link-arg` only applies to the package that emits it, **any new
crate whose binaries or tests link `mvid-app` needs the same build script.**

## Building and testing

```sh
# Fast: everything except the app (no libwebrtc)
cargo test -p mvid-proto -p mvid-mumble -p mvid-plugin -p mvid-engine-abi -p mvid-bridge -p mvid-devserver
cargo test -p mvid-proto --features crypto

# App and end-to-end tests (links libwebrtc)
cargo build -p mvid-app
cargo test  -p mvid-app
cargo test  -p mvid-e2e

# Everything (what CI runs)
cargo test --workspace

# Deploy templates vs. the bridge's real config schema
scripts/check-deploy-config.sh
```

Notes:

- **`headless_binary` needs the `mvid-app` executable** in the same target
  directory and profile. `cargo test --workspace` builds it; with
  `cargo test -p mvid-e2e` alone, run `cargo build -p mvid-app` first. The test
  skips with a note when the binary is missing, unless
  `MVID_E2E_REQUIRE_APP_BINARY=1` is set (CI sets it).
- **Separate target directories.** When working on several crates at once,
  use one target directory per task to avoid cargo lock contention, for
  example `CARGO_TARGET_DIR=target-plugin cargo test -p mvid-plugin`.
  `target-*` is gitignored. Keep the app and the e2e tests in the same target
  directory (they share the libwebrtc download and the app binary), or set
  `LK_CUSTOM_WEBRTC` as above.
- **exFAT volumes.** On an exFAT disk macOS creates `._*` AppleDouble files.
  They are gitignored, and the packaging scripts strip them; if a tool trips
  over them, run `find . -name '._*' -not -path './target*' -delete`.
- The tests use localhost and host ICE candidates only: no network access,
  STUN or permission prompts are needed.

## Code style

- Format with `cargo fmt --all`. CI runs `cargo fmt --all -- --check`.
- No clippy warnings: CI runs
  `cargo clippy --workspace --all-targets -- -D warnings`. If you cannot build
  the app, at least run it for the core crates:
  `cargo clippy -p mvid-proto -p mvid-mumble -p mvid-plugin -p mvid-engine-abi -p mvid-bridge -p mvid-devserver --all-targets -- -D warnings`.
- Shell scripts: `bash`, `set -euo pipefail`, source `scripts/lib.sh`, and pass
  `shellcheck -x` and `bash -n`.
- Plugin rules: no panics across FFI (every `extern "C"` entry point catches
  unwinds), never block in Mumble callbacks, no media code in the plugin.
- Log with `tracing`. Never log tokens, sealed keys or other secrets.
- Keep the LiveKit crates pinned exactly (`=x.y.z`) and commit `Cargo.lock`.
- New dependencies must have a license allowed by `deny.toml`
  (`cargo deny check`).
- Protocol or IPC changes must stay compatible, or bump the version
  (`IPC_VERSION` in `mvid-proto`) and update `docs/PROTOCOL.md`.

## Pull request checklist

- [ ] One topic per PR, with a clear description and a linked issue if there is one.
- [ ] `cargo fmt --all -- --check` passes.
- [ ] `cargo clippy ... -- -D warnings` passes (workspace, or core crates if you cannot build the app).
- [ ] New behaviour has tests; `cargo test` passes for the crates you touched.
- [ ] `scripts/check-deploy-config.sh` passes if you changed the bridge config or `deploy/`.
- [ ] Docs (`README.md`, `docs/`) updated for user-visible changes.
- [ ] You tested on the platform(s) you changed and said which in the PR (P2P and/or SFU mode, Mumble version).

## Releases (maintainers)

1. Update the version in `[workspace.package]` in `Cargo.toml`.
2. Tag `vX.Y.Z` on `main` and push the tag. `.github/workflows/release.yml`
   builds the plugin bundle, the apps, the bridge and `SHA256SUMS`, and creates
   a draft GitHub release.
3. Check the draft (download and try the artifacts), then publish it.
