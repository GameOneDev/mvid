//! The Swimble handshake through the real exports, driven by a fake
//! `SwimbleHostV1` (Rust) and a fake engine (a tiny C library built against
//! `mvid_engine.h` with the system C compiler):
//!
//! 1. stock Mumble: no attach → today's path (discovery file, no host calls);
//! 2. attach → init with the engine missing → companion-app fallback with the
//!    settings page, then shutdown clears it;
//! 3. attach → init with a fake engine → it gets the worker's launch URL
//!    (which authenticates as "the app"), events are forwarded, shutdown
//!    stops it, and no discovery file is written;
//! 4. engine with a different ABI major, an engine whose start fails, and
//!    `ui`/`video` not granted (engine never started) → fallback; an engine
//!    that starts but never connects → the watchdog stops it and falls back.
//!
//! One `#[test]`: the plugin's state is process-global, and the environment
//! (log file, discovery directory) is set before any thread starts.

#![cfg(unix)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use mvid_plugin::exports::{self, Mode};
use mvid_plugin::ffi_swimble::*;
use mvid_plugin::swimble::{self, REQUESTED_CAPS};

// ------------------------------------------------------------- fake host

#[derive(Default)]
struct HostLog {
    bundle_dir: String,
    trees: Vec<(String, String)>,
    cleared: Vec<String>,
    logs: Vec<String>,
    services: Vec<String>,
    outstanding_bufs: i64,
    /// Capabilities the user switched off (`swimble.permissions` `query`
    /// reports `SWIMBLE_CAP_ALL_V1 & !revoked`).
    revoked: u64,
}

static HOST_LOG: Mutex<Option<HostLog>> = Mutex::new(None);

fn with_log<R>(f: impl FnOnce(&mut HostLog) -> R) -> R {
    let mut g = HOST_LOG.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HostLog::default))
}

unsafe fn s(v: SwimbleStr) -> String {
    // SAFETY: the plugin passes valid borrowed strings.
    String::from_utf8(unsafe { v.as_bytes() }.to_vec()).unwrap()
}

unsafe extern "C" fn get_service(
    host: *const c_void,
    name: *const c_char,
    _min: u32,
    out_vt: *mut *const c_void,
    out_ver: *mut u32,
) -> i32 {
    assert_eq!(
        host,
        (&raw const HOST).cast(),
        "always the original pointer"
    );
    // SAFETY: NUL-terminated name, valid out pointers.
    let name = unsafe { CStr::from_ptr(name) }.to_str().unwrap().to_owned();
    with_log(|l| l.services.push(name.clone()));
    let vt: *const c_void = match name.as_str() {
        "swimble.core" => (&raw const CORE).cast(),
        "swimble.ui" => (&raw const UI).cast(),
        "swimble.permissions" => (&raw const PERMISSIONS).cast(),
        _ => return SWIMBLE_NOT_FOUND,
    };
    // SAFETY: valid out pointers.
    unsafe {
        *out_vt = vt;
        *out_ver = 1;
    }
    SWIMBLE_OK
}

unsafe extern "C" fn release(_host: *const c_void, buf: *mut SwimbleBuf) {
    // SAFETY: a buffer handed out by `get_info` (CString::into_raw) or zeroed.
    unsafe {
        if !(*buf).ptr.is_null() {
            drop(CString::from_raw((*buf).ptr as *mut c_char));
            with_log(|l| l.outstanding_bufs -= 1);
        }
        *buf = SwimbleBuf::ZERO;
    }
}

unsafe extern "C" fn log(_host: *const c_void, _level: i32, msg: SwimbleStr) {
    // SAFETY: borrowed string.
    let m = unsafe { s(msg) };
    with_log(|l| l.logs.push(m));
}

unsafe extern "C" fn get_info(_host: *const c_void, out: *mut SwimbleBuf) -> i32 {
    let dir = with_log(|l| l.bundle_dir.clone());
    let json = format!(
        r#"{{"app_version":"1.4.0","abi":"1.0","bundle_dir":{},"data_dir":"/tmp/x","plugin_key":"k","plugin_id":7,"platform":"linux"}}"#,
        swimble::json_string(&dir)
    );
    let len = json.len();
    let p = CString::new(json).unwrap().into_raw();
    with_log(|l| l.outstanding_bufs += 1);
    // SAFETY: valid out pointer.
    unsafe {
        *out = SwimbleBuf {
            ptr: p as *const u8,
            len,
            token: 1,
        };
    }
    SWIMBLE_OK
}

unsafe extern "C" fn set_tree(_host: *const c_void, slot: SwimbleStr, json: SwimbleStr) -> i32 {
    // SAFETY: borrowed strings.
    let (slot, json) = unsafe { (s(slot), s(json)) };
    with_log(|l| l.trees.push((slot, json)));
    SWIMBLE_OK
}

unsafe extern "C" fn clear_tree(_host: *const c_void, slot: SwimbleStr) -> i32 {
    // SAFETY: borrowed string.
    let slot = unsafe { s(slot) };
    with_log(|l| l.cleared.push(slot));
    SWIMBLE_OK
}

unsafe extern "C" fn query(_host: *const c_void, out: *mut u64) -> i32 {
    let granted = SWIMBLE_CAP_ALL_V1 & !with_log(|l| l.revoked);
    // SAFETY: valid out pointer.
    unsafe { *out = granted };
    SWIMBLE_OK
}

static PERMISSIONS: SwimblePermissionsV1 = SwimblePermissionsV1 {
    struct_size: std::mem::size_of::<SwimblePermissionsV1>() as u32,
    query: Some(query),
    request: None,
};

static CORE: SwimbleCoreV1 = SwimbleCoreV1 {
    struct_size: std::mem::size_of::<SwimbleCoreV1>() as u32,
    get_info: Some(get_info),
    open_url: None,
};

static UI: SwimbleUiV1 = SwimbleUiV1 {
    struct_size: std::mem::size_of::<SwimbleUiV1>() as u32,
    set_tree: Some(set_tree),
    patch_tree: None,
    clear_tree: Some(clear_tree),
    open_window: None,
    close_window: None,
};

static HOST: SwimbleHostV1 = SwimbleHostV1 {
    struct_size: std::mem::size_of::<SwimbleHostV1>() as u32,
    abi: SWIMBLE_EXT_ABI_VERSION,
    host_version: (1 << 16) | (4 << 8),
    plugin_id: 7,
    granted_caps: SWIMBLE_CAP_ALL_V1,
    get_service: Some(get_service),
    release: Some(release),
    log: Some(log),
};

/// Swimble's enable sequence, step 4: returns the filled plugin table.
fn attach() -> SwimblePluginV1 {
    assert_eq!(
        swimble::swimble_plugin_abi_version(),
        SWIMBLE_EXT_ABI_VERSION
    );
    let mut out = SwimblePluginV1 {
        // The host zeroes the table and offers a larger size (a newer minor).
        struct_size: std::mem::size_of::<SwimblePluginV1>() as u32 + 64,
        abi: 0,
        requested_caps: 0,
        user_data: std::ptr::null_mut(),
        on_host_event: None,
        on_detach: None,
    };
    let services_before = with_log(|l| l.services.len());
    // SAFETY: valid tables.
    let st = unsafe { swimble::swimble_plugin_attach(&HOST, &mut out) };
    assert_eq!(st, SWIMBLE_OK);
    assert_eq!(
        out.struct_size as usize,
        std::mem::size_of::<SwimblePluginV1>()
    );
    assert_eq!(out.abi, SWIMBLE_EXT_ABI_VERSION);
    assert_eq!(out.requested_caps, REQUESTED_CAPS);
    assert_eq!(out.requested_caps & SWIMBLE_CAP_MULTI_CONNECTION, 0);
    assert!(out.on_host_event.is_some() && out.on_detach.is_some());
    assert!(swimble::attached_host().is_some());
    assert_eq!(
        with_log(|l| l.services.len()),
        services_before,
        "attach calls no service"
    );
    out
}

fn detach(p: &SwimblePluginV1) {
    // SAFETY: the plugin's own callback.
    unsafe { (p.on_detach.unwrap())(p.user_data) };
    assert!(swimble::attached_host().is_none());
}

fn event(p: &SwimblePluginV1, kind: u32) {
    let json = "{}";
    let ev = SwimbleEvent {
        struct_size: std::mem::size_of::<SwimbleEvent>() as u32,
        kind,
        connection: -1,
        reserved: 0,
        id: 0,
        value: 1,
        json: SwimbleStr::new(json),
        data: std::ptr::null(),
        data_len: 0,
    };
    // SAFETY: the plugin's own callback with a valid event.
    unsafe { (p.on_host_event.unwrap())(p.user_data, &ev) };
}

// ------------------------------------------------------------ fake engine

const FAKE_ENGINE: &str = r#"
#include <stdlib.h>
#include <string.h>
#include "mvid_engine.h"
#ifndef FAKE_ABI
#define FAKE_ABI MVID_ENGINE_ABI_VERSION
#endif
static int starts, stops, events, running, fail_start;
static unsigned last_kind, last_pid, last_plugin_id;
static const void *last_host;
static char url[1024], version[64];
uint32_t mvid_engine_abi(void) { return FAKE_ABI; }
int32_t mvid_engine_start(const MvidEngineInit *init) {
    if (!init || init->struct_size < sizeof(MvidEngineInit)) return MVID_ENGINE_ERR_ABI;
    if (fail_start) return MVID_ENGINE_ERR_INTERNAL;
    if (running) return MVID_ENGINE_ERR_RUNNING;
    running = 1; starts++;
    strncpy(url, init->launch_url, sizeof url - 1);
    strncpy(version, init->plugin_version, sizeof version - 1);
    last_host = init->host; last_pid = init->host_pid; last_plugin_id = init->plugin_id;
    return MVID_ENGINE_OK;
}
void mvid_engine_on_host_event(const struct SwimbleEvent *ev) {
    events++; last_kind = ((const uint32_t *) ev)[1];
}
int32_t mvid_engine_stop(uint32_t timeout_ms) { (void) timeout_ms; if (running) stops++; running = 0; return MVID_ENGINE_OK; }
int fake_starts(void) { return starts; }
int fake_stops(void) { return stops; }
int fake_events(void) { return events; }
unsigned fake_last_kind(void) { return last_kind; }
unsigned fake_last_pid(void) { return last_pid; }
unsigned fake_last_plugin_id(void) { return last_plugin_id; }
const void *fake_last_host(void) { return last_host; }
const char *fake_url(void) { return url; }
const char *fake_version(void) { return version; }
void fake_set_fail_start(int v) { fail_start = v; }
"#;

/// Build the fake engine into `<bundle>/swimble/`; `None` without a compiler.
fn build_engine(bundle: &Path, defines: &[&str]) -> Option<PathBuf> {
    let src_dir = bundle.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let src = src_dir.join("fake_engine.c");
    std::fs::write(&src, FAKE_ENGINE).unwrap();
    let out = bundle
        .join("swimble")
        .join(mvid_plugin::engine_loader::engine_file_name());
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let mut cmd = Command::new(&cc);
    cmd.args(["-shared", "-fPIC", "-std=c11", "-Wall", "-Werror", "-I"])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../mvid-engine-abi"));
    for d in defines {
        cmd.arg(format!("-D{d}"));
    }
    if cfg!(target_os = "macos") {
        cmd.arg("-dynamiclib");
    }
    let status = cmd.arg(&src).arg("-o").arg(&out).status();
    match status {
        Ok(st) => {
            assert!(st.success(), "building the fake engine failed");
            Some(out)
        }
        Err(_) => {
            eprintln!("note: no C compiler ({cc}); skipping the fake-engine cases");
            None
        }
    }
}

struct FakeEngine {
    handle: *mut c_void,
}

impl FakeEngine {
    /// The engine the plugin loaded (RTLD_NOLOAD: must already be mapped).
    fn loaded(path: &Path) -> FakeEngine {
        let c = CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: plain dlopen of an already loaded library.
        let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
        assert!(!handle.is_null(), "the plugin loaded the engine");
        FakeEngine { handle }
    }

    fn sym(&self, name: &CStr) -> *mut c_void {
        // SAFETY: valid handle and name.
        let p = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
        assert!(!p.is_null(), "{name:?}");
        p
    }

    fn int(&self, name: &CStr) -> i64 {
        // SAFETY: the fake engine's getters return int/unsigned.
        unsafe {
            let f: unsafe extern "C" fn() -> u32 = std::mem::transmute(self.sym(name));
            i64::from(f() as i32)
        }
    }

    fn ptr(&self, name: &CStr) -> *const c_void {
        // SAFETY: a getter returning a pointer.
        unsafe {
            let f: unsafe extern "C" fn() -> *const c_void = std::mem::transmute(self.sym(name));
            f()
        }
    }

    fn string(&self, name: &CStr) -> String {
        // SAFETY: a getter returning a NUL-terminated static buffer.
        unsafe { CStr::from_ptr(self.ptr(name).cast()) }
            .to_string_lossy()
            .into_owned()
    }

    fn set_fail_start(&self, v: i32) {
        // SAFETY: setter with this signature.
        unsafe {
            let f: unsafe extern "C" fn(i32) =
                std::mem::transmute(self.sym(c"fake_set_fail_start"));
            f(v)
        }
    }
}

// ------------------------------------------------------------------ test

fn discovery_files(dir: &Path) -> Vec<PathBuf> {
    match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "url"))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Authenticate on the worker's socket like the companion app (and the
/// engine) would, and return the `Welcome`'s pid.
fn hello_as_app(url: &str) -> Option<u32> {
    use interprocess::local_socket::prelude::*;
    use interprocess::local_socket::{GenericNamespaced, Stream};
    use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, PluginToApp, decode_line, encode_line};
    let target = mvid_proto::launch::LaunchTarget::parse_url(url).expect("launch URL parses");
    let name = target
        .ipc
        .as_str()
        .to_ns_name::<GenericNamespaced>()
        .unwrap();
    let mut conn = Stream::connect(name).expect("connect to the worker");
    conn.write_all(&encode_line(&AppToPlugin::Hello {
        ipc_version: IPC_VERSION,
        token: target.token.clone(),
        app_version: "fake-engine".into(),
        caps: mvid_proto::Caps {
            p2p: true,
            sfu: true,
            codecs: vec!["vp8".into()],
        },
    }))
    .unwrap();
    let mut line = String::new();
    BufReader::new(&mut conn).read_line(&mut line).unwrap();
    match decode_line::<PluginToApp>(line.trim_end().as_bytes()).ok()? {
        PluginToApp::Welcome { mumble_pid, .. } => mumble_pid,
        _ => None,
    }
}

#[test]
fn swimble_attach_init_shutdown() {
    let root = std::env::temp_dir().join(format!("mvid-swimble-host-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let run = root.join("run");
    std::fs::create_dir_all(&run).unwrap();
    // SAFETY: no other thread runs yet in this single-test binary.
    unsafe {
        std::env::set_var("MVID_LOG_FILE", root.join("plugin.log"));
        std::env::set_var("XDG_RUNTIME_DIR", &run);
        std::env::set_var("HOME", &root);
        std::env::set_var("USER", format!("swimbletest{}", std::process::id()));
        std::env::set_var("MVID_AUTOSTART", "0");
        std::env::remove_var(mvid_plugin::engine_loader::ENGINE_ENV);
    }
    let discovery_dir = mvid_plugin::discovery::default_dir().expect("discovery dir");

    // 1. Stock Mumble: attach is never called.
    assert!(swimble::attached_host().is_none());
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(exports::current_mode(), Some(Mode::Mumble)));
    assert_eq!(
        discovery_files(&discovery_dir).len(),
        1,
        "discovery file as today"
    );
    exports::mumble_shutdown();
    assert!(exports::current_mode().is_none());
    assert!(discovery_files(&discovery_dir).is_empty());
    assert!(
        with_log(|l| l.services.is_empty() && l.logs.is_empty() && l.trees.is_empty()),
        "no host calls without attach"
    );

    // 2. Swimble, engine missing: fallback page, today's path.
    let empty_bundle = root.join("bundle-empty");
    std::fs::create_dir_all(&empty_bundle).unwrap();
    with_log(|l| l.bundle_dir = empty_bundle.to_string_lossy().into_owned());
    let p = attach();
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(
        exports::current_mode(),
        Some(Mode::SwimbleFallback { .. })
    ));
    let (slot, tree) = with_log(|l| l.trees.last().cloned()).expect("fallback page");
    assert_eq!(slot, "settings");
    assert!(
        tree.contains("Native video unavailable: the video engine"),
        "{tree}"
    );
    assert!(tree.contains("using the mvid companion app"), "{tree}");
    assert!(with_log(|l| l
        .logs
        .iter()
        .any(|m| m.contains("native video unavailable"))));
    assert_eq!(
        discovery_files(&discovery_dir).len(),
        1,
        "companion-app path"
    );
    event(&p, 9); // no engine: dropped
    exports::mumble_shutdown();
    assert_eq!(with_log(|l| l.cleared.clone()), vec!["settings".to_owned()]);
    assert!(discovery_files(&discovery_dir).is_empty());
    detach(&p);
    assert_eq!(with_log(|l| l.outstanding_bufs), 0, "every buffer released");

    // 3. Swimble with the (fake) engine.
    let bundle = root.join("bundle");
    let Some(engine_path) = build_engine(&bundle, &[]) else {
        return;
    };
    with_log(|l| {
        l.bundle_dir = bundle.to_string_lossy().into_owned();
        l.trees.clear();
        l.cleared.clear();
    });
    let p = attach();
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(
        exports::current_mode(),
        Some(Mode::SwimbleEngine { .. })
    ));
    let fake = FakeEngine::loaded(&engine_path);
    assert_eq!(fake.int(c"fake_starts"), 1);
    assert_eq!(fake.ptr(c"fake_last_host"), (&raw const HOST).cast());
    assert_eq!(fake.int(c"fake_last_pid"), i64::from(std::process::id()));
    assert_eq!(fake.int(c"fake_last_plugin_id"), 7);
    assert_eq!(fake.string(c"fake_version"), env!("CARGO_PKG_VERSION"));
    assert!(
        discovery_files(&discovery_dir).is_empty(),
        "no discovery file"
    );
    assert!(with_log(|l| l.trees.is_empty()), "the engine owns the UI");
    let url = fake.string(c"fake_url");
    assert!(url.starts_with("mvid://"), "{url}");
    assert_eq!(
        hello_as_app(&url),
        Some(std::process::id()),
        "the URL authenticates"
    );
    event(&p, 3);
    event(&p, 18);
    assert_eq!(fake.int(c"fake_events"), 2);
    assert_eq!(fake.int(c"fake_last_kind"), 18);
    exports::mumble_shutdown();
    assert_eq!(fake.int(c"fake_stops"), 1, "engine stopped on shutdown");
    event(&p, 3);
    assert_eq!(
        fake.int(c"fake_events"),
        2,
        "nothing forwarded after shutdown"
    );
    detach(&p);

    // Re-enable reuses the (never unloaded) engine image.
    let p = attach();
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(
        exports::current_mode(),
        Some(Mode::SwimbleEngine { .. })
    ));
    assert_eq!(fake.int(c"fake_starts"), 2);
    exports::mumble_shutdown();
    detach(&p);

    // The user switched the plugin's capabilities off: the engine would
    // show nothing, so it is not started and the companion app takes over.
    with_log(|l| l.revoked = SWIMBLE_CAP_ALL_V1);
    let p = attach();
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(
        exports::current_mode(),
        Some(Mode::SwimbleFallback { .. })
    ));
    assert_eq!(fake.int(c"fake_starts"), 2, "engine not started");
    assert!(with_log(|l| l
        .logs
        .iter()
        .any(|m| m.contains("not granted the ui and video permission"))));
    assert_eq!(discovery_files(&discovery_dir).len(), 1);
    exports::mumble_shutdown();
    detach(&p);
    // Only `video` revoked.
    with_log(|l| l.revoked = SWIMBLE_CAP_VIDEO);
    let p = attach();
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(
        exports::current_mode(),
        Some(Mode::SwimbleFallback { .. })
    ));
    assert_eq!(fake.int(c"fake_starts"), 2, "engine not started");
    let (_, tree) = with_log(|l| l.trees.last().cloned()).unwrap();
    assert!(tree.contains("not granted the video permission"), "{tree}");
    exports::mumble_shutdown();
    detach(&p);
    with_log(|l| l.revoked = 0);

    // Engine start fails: fallback.
    fake.set_fail_start(1);
    let p = attach();
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(
        exports::current_mode(),
        Some(Mode::SwimbleFallback { .. })
    ));
    let (_, tree) = with_log(|l| l.trees.last().cloned()).unwrap();
    assert!(tree.contains("did not start"), "{tree}");
    assert_eq!(discovery_files(&discovery_dir).len(), 1);
    exports::mumble_shutdown();
    detach(&p);
    fake.set_fail_start(0);

    // The engine starts but never connects (no runtime, IPC refused, a
    // panic): the watchdog stops it and switches to the companion app.
    // SAFETY: the plugin's threads only read the environment at init.
    unsafe { std::env::set_var(exports::ENGINE_CONNECT_GRACE_ENV, "300") };
    let stops = fake.int(c"fake_stops");
    let p = attach();
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(
        exports::current_mode(),
        Some(Mode::SwimbleEngine { .. })
    ));
    assert!(discovery_files(&discovery_dir).is_empty());
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !matches!(exports::current_mode(), Some(Mode::SwimbleFallback { .. })) {
        assert!(std::time::Instant::now() < until, "watchdog fell back");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fake.int(c"fake_stops"), stops + 1, "engine stopped");
    let (_, tree) = with_log(|l| l.trees.last().cloned()).unwrap();
    assert!(tree.contains("did not connect"), "{tree}");
    assert_eq!(discovery_files(&discovery_dir).len(), 1, "companion app");
    exports::mumble_shutdown();
    assert!(discovery_files(&discovery_dir).is_empty());
    detach(&p);
    // SAFETY: as above.
    unsafe { std::env::remove_var(exports::ENGINE_CONNECT_GRACE_ENV) };

    // 4. Engine with another ABI major: fallback.
    let other = root.join("bundle-abi2");
    build_engine(&other, &["FAKE_ABI=0x20000u"]).unwrap();
    with_log(|l| l.bundle_dir = other.to_string_lossy().into_owned());
    let p = attach();
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(
        exports::current_mode(),
        Some(Mode::SwimbleFallback { .. })
    ));
    let (_, tree) = with_log(|l| l.trees.last().cloned()).unwrap();
    assert!(tree.contains("ABI 2.0"), "{tree}");
    exports::mumble_shutdown();
    detach(&p);

    // Back in stock Mumble (no attach on this enable): today's path again.
    assert_eq!(exports::mumble_init(7), mvid_plugin::ffi::MUMBLE_STATUS_OK);
    assert!(matches!(exports::current_mode(), Some(Mode::Mumble)));
    exports::mumble_shutdown();

    std::thread::sleep(Duration::from_millis(10));
    let _ = std::fs::remove_dir_all(&root);
}
