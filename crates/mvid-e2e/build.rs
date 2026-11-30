//! Build script: linker flags required by the prebuilt libwebrtc that the
//! `mvid-app` dev-dependency links into the P2P media test (same as
//! `crates/mvid-app/build.rs`; `cargo:rustc-link-arg` only applies to the
//! package that emits it).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" || target_os == "ios" {
        // libwebrtc's Objective-C codec factories live in categories inside a
        // static library; without -ObjC the linker drops them and the process
        // aborts with "unrecognized selector" when the factory is created.
        println!("cargo:rustc-link-arg=-ObjC");
    }
}
