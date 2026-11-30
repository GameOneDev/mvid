//! Generates `MumbleProto` Rust types from the vendored `Mumble.proto` using
//! prost-build and a vendored `protoc` binary (no system protoc required).

use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
    );
    let vendor = manifest_dir.join("../../vendor/mumble");
    let proto = vendor.join("Mumble.proto");
    println!("cargo:rerun-if-changed={}", proto.display());
    println!("cargo:rerun-if-changed=build.rs");

    // Prefer the vendored protoc for portability; allow an explicit override.
    if std::env::var_os("PROTOC").is_none() {
        let protoc = protoc_bin_vendored::protoc_bin_path()
            .expect("protoc-bin-vendored has no protoc binary for this host");
        // SAFETY: build scripts are single-threaded at this point.
        unsafe { std::env::set_var("PROTOC", protoc) };
    }

    let mut config = prost_build::Config::new();
    config
        .compile_protos(&[&proto], &[&vendor])
        .expect("failed to compile Mumble.proto");
}
