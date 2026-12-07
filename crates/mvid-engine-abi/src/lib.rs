//! `#[repr(C)]` mirror of [`mvid_engine.h`](../mvid_engine.h): the C ABI
//! between `mvid-plugin` and the Swimble-only video engine
//! (`swimble/libmvid_engine.dylib`).
//!
//! The header is the contract; this crate is what both Rust sides use. It has
//! no dependencies so the plugin stays small. The tests compile a C program
//! against the header and compare every size, offset and constant (skipped
//! with a notice when no C compiler is available).
//!
//! The `host` and `event` pointers are `*const c_void` here: they are the
//! Swimble Extension ABI's `SwimbleHostV1` / `SwimbleEvent`
//! (`vendor/swimble/swimble_plugin.h`), which each side mirrors itself.

#![allow(non_camel_case_types)]

use std::ffi::{CStr, c_char, c_void};

/// `MVID_ENGINE_ABI_MAJOR`.
pub const MVID_ENGINE_ABI_MAJOR: u32 = 1;
/// `MVID_ENGINE_ABI_MINOR`.
pub const MVID_ENGINE_ABI_MINOR: u32 = 0;
/// `MVID_ENGINE_ABI_VERSION`: major in the high 16 bits, minor in the low 16.
pub const MVID_ENGINE_ABI_VERSION: u32 = (MVID_ENGINE_ABI_MAJOR << 16) | MVID_ENGINE_ABI_MINOR;

/// Major part of a packed ABI version.
pub const fn abi_major_of(v: u32) -> u32 {
    v >> 16
}

/// Minor part of a packed ABI version.
pub const fn abi_minor_of(v: u32) -> u32 {
    v & 0xFFFF
}

/// `MVID_ENGINE_OK`.
pub const MVID_ENGINE_OK: i32 = 0;
/// `MVID_ENGINE_ERR_ABI`: unknown major or a too small `struct_size`.
pub const MVID_ENGINE_ERR_ABI: i32 = -1;
/// `MVID_ENGINE_ERR_INVALID_ARG`: NULL or malformed argument.
pub const MVID_ENGINE_ERR_INVALID_ARG: i32 = -2;
/// `MVID_ENGINE_ERR_RUNNING`: start while running.
pub const MVID_ENGINE_ERR_RUNNING: i32 = -3;
/// `MVID_ENGINE_ERR_INTERNAL`: the engine could not start.
pub const MVID_ENGINE_ERR_INTERNAL: i32 = -4;
/// `MVID_ENGINE_ERR_TIMEOUT`: stop left threads running (detached).
pub const MVID_ENGINE_ERR_TIMEOUT: i32 = -5;

/// Arguments of `mvid_engine_start` (see the header for each field).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MvidEngineInit {
    /// `sizeof(MvidEngineInit)` as compiled into the caller.
    pub struct_size: u32,
    /// [`MVID_ENGINE_ABI_VERSION`] of the caller.
    pub abi: u32,
    /// NUL-terminated launch URL (`mvid_proto::launch::LaunchTarget::to_url`).
    pub launch_url: *const c_char,
    /// `const SwimbleHostV1 *` (process lifetime).
    pub host: *const c_void,
    /// PID of the host process.
    pub host_pid: u32,
    /// Mumble plugin id.
    pub plugin_id: u32,
    /// NUL-terminated plugin version.
    pub plugin_version: *const c_char,
}

impl MvidEngineInit {
    /// `struct_size` of this build.
    pub const SIZE: u32 = std::mem::size_of::<Self>() as u32;
}

/// `mvid_engine_abi_fn`.
pub type mvid_engine_abi_fn = unsafe extern "C" fn() -> u32;
/// `mvid_engine_start_fn`.
pub type mvid_engine_start_fn = unsafe extern "C" fn(init: *const MvidEngineInit) -> i32;
/// `mvid_engine_on_host_event_fn` (`event` is a `const SwimbleEvent *`).
pub type mvid_engine_on_host_event_fn = unsafe extern "C" fn(event: *const c_void);
/// `mvid_engine_stop_fn`.
pub type mvid_engine_stop_fn = unsafe extern "C" fn(timeout_ms: u32) -> i32;

/// Exported symbol names, for `dlsym`.
pub const SYM_ABI: &CStr = c"mvid_engine_abi";
/// See [`SYM_ABI`].
pub const SYM_START: &CStr = c"mvid_engine_start";
/// See [`SYM_ABI`].
pub const SYM_ON_HOST_EVENT: &CStr = c"mvid_engine_on_host_event";
/// See [`SYM_ABI`].
pub const SYM_STOP: &CStr = c"mvid_engine_stop";
/// Every symbol the engine exports (and nothing else should be exported).
pub const EXPORTS: [&CStr; 4] = [SYM_ABI, SYM_START, SYM_ON_HOST_EVENT, SYM_STOP];

/// Whether an engine reporting `engine_abi` can be driven by this build.
pub const fn compatible(engine_abi: u32) -> bool {
    abi_major_of(engine_abi) == MVID_ENGINE_ABI_MAJOR
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::mem::{offset_of, size_of};
    use std::path::Path;
    use std::process::Command;

    const C_PROGRAM: &str = r##"
#include <stdio.h>
#include "mvid_engine.h"
#define S(T) printf(#T " %zu\n", sizeof(T));
#define O(T, f) printf(#T "." #f " %zu\n", offsetof(T, f));
#define C(c) printf("#" #c " %lld\n", (long long) (c));
int main(void) {
    S(MvidEngineInit)
    O(MvidEngineInit, struct_size) O(MvidEngineInit, abi) O(MvidEngineInit, launch_url)
    O(MvidEngineInit, host) O(MvidEngineInit, host_pid) O(MvidEngineInit, plugin_id)
    O(MvidEngineInit, plugin_version)
    C(MVID_ENGINE_ABI_VERSION) C(MVID_ENGINE_OK) C(MVID_ENGINE_ERR_ABI)
    C(MVID_ENGINE_ERR_INVALID_ARG) C(MVID_ENGINE_ERR_RUNNING) C(MVID_ENGINE_ERR_INTERNAL)
    C(MVID_ENGINE_ERR_TIMEOUT)
    mvid_engine_abi_fn a = 0; mvid_engine_start_fn b = 0;
    mvid_engine_on_host_event_fn c = 0; mvid_engine_stop_fn d = 0;
    (void) a; (void) b; (void) c; (void) d;
    return 0;
}
"##;

    /// Compile and run `C_PROGRAM`; `None` (with a notice) without a C compiler.
    fn c_layout() -> Option<BTreeMap<String, i64>> {
        let dir =
            std::env::temp_dir().join(format!("mvid-engine-abi-layout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("layout.c");
        let exe = dir.join("layout");
        std::fs::write(&src, C_PROGRAM).unwrap();
        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
        let status = Command::new(&cc)
            .arg("-std=c11")
            .arg("-Wall")
            .arg("-Werror")
            .arg("-I")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")))
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .status();
        let Ok(status) = status else {
            eprintln!("note: no C compiler ({cc}); skipping the mvid_engine.h layout check");
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        };
        assert!(status.success(), "compiling the layout program failed");
        let out = Command::new(&exe).output().expect("run layout program");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success());
        Some(
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .filter_map(|l| {
                    let (k, v) = l.rsplit_once(' ')?;
                    Some((k.to_owned(), v.parse().ok()?))
                })
                .collect(),
        )
    }

    #[test]
    fn layout_matches_the_header() {
        let Some(c) = c_layout() else { return };
        let o = |n: usize| n as i64;
        let rust: BTreeMap<String, i64> = [
            ("MvidEngineInit", o(size_of::<MvidEngineInit>())),
            (
                "MvidEngineInit.struct_size",
                o(offset_of!(MvidEngineInit, struct_size)),
            ),
            ("MvidEngineInit.abi", o(offset_of!(MvidEngineInit, abi))),
            (
                "MvidEngineInit.launch_url",
                o(offset_of!(MvidEngineInit, launch_url)),
            ),
            ("MvidEngineInit.host", o(offset_of!(MvidEngineInit, host))),
            (
                "MvidEngineInit.host_pid",
                o(offset_of!(MvidEngineInit, host_pid)),
            ),
            (
                "MvidEngineInit.plugin_id",
                o(offset_of!(MvidEngineInit, plugin_id)),
            ),
            (
                "MvidEngineInit.plugin_version",
                o(offset_of!(MvidEngineInit, plugin_version)),
            ),
            (
                "#MVID_ENGINE_ABI_VERSION",
                i64::from(MVID_ENGINE_ABI_VERSION),
            ),
            ("#MVID_ENGINE_OK", i64::from(MVID_ENGINE_OK)),
            ("#MVID_ENGINE_ERR_ABI", i64::from(MVID_ENGINE_ERR_ABI)),
            (
                "#MVID_ENGINE_ERR_INVALID_ARG",
                i64::from(MVID_ENGINE_ERR_INVALID_ARG),
            ),
            (
                "#MVID_ENGINE_ERR_RUNNING",
                i64::from(MVID_ENGINE_ERR_RUNNING),
            ),
            (
                "#MVID_ENGINE_ERR_INTERNAL",
                i64::from(MVID_ENGINE_ERR_INTERNAL),
            ),
            (
                "#MVID_ENGINE_ERR_TIMEOUT",
                i64::from(MVID_ENGINE_ERR_TIMEOUT),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        assert_eq!(c, rust);
    }

    #[test]
    fn versions_and_symbols() {
        assert_eq!(abi_major_of(MVID_ENGINE_ABI_VERSION), 1);
        assert_eq!(abi_minor_of(MVID_ENGINE_ABI_VERSION), 0);
        assert!(compatible(MVID_ENGINE_ABI_VERSION));
        assert!(compatible((1 << 16) | 7), "newer minor");
        assert!(!compatible(2 << 16));
        assert!(!compatible(0));
        let header = include_str!("../mvid_engine.h");
        for s in EXPORTS {
            let name = s.to_str().unwrap();
            assert!(
                header.contains(&format!(" {name}(")),
                "{name} is declared in mvid_engine.h"
            );
        }
        assert_eq!(MvidEngineInit::SIZE as usize, size_of::<MvidEngineInit>());
    }
}
