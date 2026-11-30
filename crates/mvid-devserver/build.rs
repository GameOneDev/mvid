//! Generates the `MumbleUDP` (voice packet) Rust types from `proto/MumbleUDP.proto`
//! (copied verbatim from mumble-voip/mumble v1.5.857 `src/MumbleUDP.proto`)
//! using prost-build and a vendored `protoc` binary.

use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
    );
    let dir = manifest_dir.join("proto");
    let proto = dir.join("MumbleUDP.proto");
    println!("cargo:rerun-if-changed={}", proto.display());
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var_os("PROTOC").is_none() {
        let protoc = protoc_bin_vendored::protoc_bin_path()
            .expect("protoc-bin-vendored has no protoc binary for this host");
        // SAFETY: build scripts are single-threaded at this point.
        unsafe { std::env::set_var("PROTOC", protoc) };
    }

    prost_build::Config::new()
        .compile_protos(&[&proto], &[&dir])
        .expect("failed to compile MumbleUDP.proto");
}
