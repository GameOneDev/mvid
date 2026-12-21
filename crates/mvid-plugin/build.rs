//! Build script for the plugin cdylib.
//!
//! * macOS: a relocatable install name instead of the absolute path of the
//!   build directory.
//! * macOS: an explicit export list: only the Mumble plugin API (`mumble_*`)
//!   and the optional Swimble Extension ABI entry points (`swimble_plugin_*`)
//!   leave the library (`-exported_symbols_list`).
//! * ELF (Linux, the BSDs): no extra link arguments, exactly as before. rustc
//!   already exports only the `#[no_mangle]` items of a cdylib through its own
//!   anonymous version script; a second `--version-script` would not narrow
//!   that (lld/gold take the union) and GNU ld (bfd) refuses to combine two
//!   anonymous version scripts at all, which would break the stock plugin
//!   build with the system linker (e.g. the linux-arm64 release leg).
//!   `scripts/check-plugin-binary.sh` is the gate on the export list there.
//!
//! No static constructors: nothing here (or in the plugin) registers
//! `__mod_init_func` / `.init_array` code. Loading the library must not run
//! plugin code; Mumble calls the exports.

use std::path::PathBuf;

/// Exported symbol patterns (C names, without the Mach-O underscore).
const EXPORTS: [&str; 2] = ["mumble_*", "swimble_plugin_*"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    if os == "macos" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/libmvid_plugin.dylib");
        let list = out.join("exported_symbols.txt");
        let text: String = EXPORTS.iter().map(|e| format!("_{e}\n")).collect();
        std::fs::write(&list, text).expect("write exported symbols list");
        println!(
            "cargo:rustc-cdylib-link-arg=-Wl,-exported_symbols_list,{}",
            list.display()
        );
    }
}
