//! Build script for the engine cdylib (`swimble/libmvid_engine.dylib`).
//!
//! * macOS: `-ObjC`, as for mvid-app (`crates/mvid-app/build.rs`): libwebrtc's
//!   Objective-C codec factories live in categories inside a static library;
//!   without it the linker drops them and the engine aborts with
//!   "unrecognized selector" when the factory is created. Also a relocatable
//!   install name.
//! * macOS (the shipped engine): an explicit export list: only the four
//!   `mvid_engine_*` entry points (`mvid_engine.h`) leave the library
//!   (`-exported_symbols_list`). Everything libwebrtc, libyuv, BoringSSL etc.
//!   define stays local, so nothing in Swimble can bind to it (and it to
//!   nothing in Swimble: the plugin loads us with RTLD_LOCAL).
//! * ELF (Linux test/measurement builds only): no extra link arguments.
//!   rustc's own anonymous version script already decides the exports; a
//!   second `--version-script` would not narrow them (lld/gold take the
//!   union, so the cxx bridge's `cxxbridge1$*` symbols stay exported) and GNU
//!   ld (bfd) refuses to combine two anonymous version scripts. The Linux .so
//!   therefore also exports `cxxbridge1$*`; `scripts/build-engine.sh` checks
//!   that the four `mvid_engine_*` entry points are present.

use std::path::PathBuf;

/// Exported symbol patterns (C names, without the Mach-O underscore).
const EXPORTS: [&str; 1] = ["mvid_engine_*"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    if os == "macos" || os == "ios" {
        println!("cargo:rustc-link-arg=-ObjC");
    }
    if os == "macos" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/libmvid_engine.dylib");
        let list = out.join("exported_symbols.txt");
        let text: String = EXPORTS.iter().map(|e| format!("_{e}\n")).collect();
        std::fs::write(&list, text).expect("write exported symbols list");
        println!(
            "cargo:rustc-cdylib-link-arg=-Wl,-exported_symbols_list,{}",
            list.display()
        );
    }
}
