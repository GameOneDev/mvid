//! The engine through its C exports, against a fake Swimble host (Rust
//! implementations of `SwimbleHostV1` and the services the engine uses, all
//! recording their calls) and a fake plugin worker (the authenticated IPC
//! socket the companion app connects to):
//!
//! 1. start: the engine connects as "the app" (Hello with the token from the
//!    launch URL), renders the settings page, HUD, user menu, decorations,
//!    status chip and viewer window, each a valid `sui/1` document;
//! 2. HUD "Share Screen" → the controller shares (test pattern): the plugin
//!    gets `SetState`, Swimble's sharing chip is declared, our preview goes
//!    to a video surface as I420 frames; hiding the surface pauses them;
//! 3. sharing without a bridge → the P2P consent prompt; answering it
//!    clears it;
//! 4. user menu "Watch screen" for someone who does not share → a
//!    notification; a settings change is saved to Swimble's storage;
//! 5. the chip's [Stop] stops sharing and ends the surface;
//! 6. stop: every tree is cleared, every host buffer released; start works
//!    again after stop (the plugin's disable/enable).
//!
//! One `#[test]`: the engine is process-global.

#![cfg(unix)]

use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use interprocess::local_socket::tokio::{Listener, prelude::*};
use interprocess::local_socket::{GenericNamespaced, ListenerOptions};
use mvid_engine::ffi::*;
use mvid_engine::{
    mvid_engine_abi, mvid_engine_on_host_event, mvid_engine_start, mvid_engine_stop, sui,
};
use mvid_engine_abi::{MVID_ENGINE_ABI_VERSION, MVID_ENGINE_OK, MvidEngineInit};
use mvid_proto::ipc::{
    AppToPlugin, IPC_VERSION, PeerInfo, PluginToApp, TagStatus, decode_line, encode_line,
};
use mvid_proto::launch::LaunchTarget;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

// ------------------------------------------------------------- fake host

#[derive(Default, Debug)]
struct Rec {
    trees: HashMap<String, String>,
    cleared: Vec<String>,
    windows: Vec<String>,
    logs: Vec<String>,
    kv: HashMap<String, Vec<u8>>,
    settings: HashMap<String, String>,
    secrets: HashMap<String, String>,
    prompts: Vec<(u64, String)>,
    cancelled: Vec<u64>,
    notes: Vec<String>,
    surfaces: HashMap<u64, String>,
    ended: Vec<u64>,
    frames: HashMap<u64, u64>,
    chips: Vec<(String, bool)>,
    next_id: u64,
    outstanding_bufs: i64,
}

static REC: Mutex<Option<Rec>> = Mutex::new(None);

fn rec<R>(f: impl FnOnce(&mut Rec) -> R) -> R {
    let mut g = REC.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Rec::default))
}

unsafe fn s(v: SwimbleStr) -> String {
    // SAFETY: the engine passes valid borrowed strings.
    String::from_utf8(unsafe { v.as_bytes() }.to_vec()).unwrap()
}

fn fill(out: *mut SwimbleBuf, bytes: &[u8]) {
    let mut v = bytes.to_vec();
    v.push(0);
    let b: Box<[u8]> = v.into_boxed_slice();
    let len = b.len() - 1;
    let ptr = Box::into_raw(b) as *const u8;
    rec(|r| r.outstanding_bufs += 1);
    // SAFETY: `out` is the engine's out parameter.
    unsafe {
        *out = SwimbleBuf {
            ptr,
            len,
            token: len as u64 + 1,
        }
    };
}

unsafe extern "C" fn release(_h: Host, buf: *mut SwimbleBuf) {
    // SAFETY: a buffer `fill` made (or a zeroed one).
    let b = unsafe { &mut *buf };
    if !b.ptr.is_null() {
        let len = (b.token - 1) as usize + 1;
        // SAFETY: allocated by `fill` with this length.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(b.ptr as *mut u8, len)) });
        rec(|r| r.outstanding_bufs -= 1);
    }
    *b = SwimbleBuf::ZERO;
}

unsafe extern "C" fn log(_h: Host, _level: i32, m: SwimbleStr) {
    let m = unsafe { s(m) };
    rec(|r| r.logs.push(m));
}

unsafe extern "C" fn get_info(_h: Host, out: *mut SwimbleBuf) -> i32 {
    fill(
        out,
        br#"{"app_version":"1.0.0","abi":"1.0","platform":"linux"}"#,
    );
    SWIMBLE_OK
}

unsafe extern "C" fn get_bound(_h: Host, out: *mut i32) -> i32 {
    unsafe { *out = 0 };
    SWIMBLE_OK
}

unsafe extern "C" fn set_tree(_h: Host, slot: SwimbleStr, json: SwimbleStr) -> i32 {
    let (slot, json) = unsafe { (s(slot), s(json)) };
    if let Err(e) = sui::validate(&slot, &json) {
        panic!("invalid tree for {slot}: {e}\n{json}");
    }
    rec(|r| r.trees.insert(slot, json));
    SWIMBLE_OK
}

unsafe extern "C" fn patch_tree(_h: Host, _slot: SwimbleStr, _json: SwimbleStr) -> i32 {
    SWIMBLE_UNSUPPORTED
}

unsafe extern "C" fn clear_tree(_h: Host, slot: SwimbleStr) -> i32 {
    let slot = unsafe { s(slot) };
    rec(|r| {
        r.trees.remove(&slot);
        r.cleared.push(slot);
    });
    SWIMBLE_OK
}

unsafe extern "C" fn open_window(_h: Host, id: SwimbleStr, _o: SwimbleStr) -> i32 {
    let id = unsafe { s(id) };
    rec(|r| r.windows.push(format!("open {id}")));
    SWIMBLE_OK
}

unsafe extern "C" fn close_window(_h: Host, id: SwimbleStr) -> i32 {
    let id = unsafe { s(id) };
    rec(|r| r.windows.push(format!("close {id}")));
    SWIMBLE_OK
}

unsafe extern "C" fn settings_get(_h: Host, key: SwimbleStr, out: *mut SwimbleBuf) -> i32 {
    let key = unsafe { s(key) };
    match rec(|r| r.settings.get(&key).cloned()) {
        Some(v) => {
            fill(out, v.as_bytes());
            SWIMBLE_OK
        }
        None => SWIMBLE_NOT_FOUND,
    }
}

unsafe extern "C" fn settings_set(_h: Host, key: SwimbleStr, v: SwimbleStr) -> i32 {
    let (key, v) = unsafe { (s(key), s(v)) };
    rec(|r| r.settings.insert(key, v));
    SWIMBLE_OK
}

unsafe extern "C" fn get_secret(_h: Host, key: SwimbleStr, out: *mut SwimbleBuf) -> i32 {
    let key = unsafe { s(key) };
    match rec(|r| r.secrets.get(&key).cloned()) {
        Some(v) => {
            fill(out, v.as_bytes());
            SWIMBLE_OK
        }
        None => SWIMBLE_NOT_FOUND,
    }
}

unsafe extern "C" fn set_secret(_h: Host, key: SwimbleStr, v: SwimbleStr) -> i32 {
    let (key, v) = unsafe { (s(key), s(v)) };
    rec(|r| {
        if v.is_empty() {
            r.secrets.remove(&key);
        } else {
            r.secrets.insert(key, v);
        }
    });
    SWIMBLE_OK
}

unsafe extern "C" fn prompt_show(_h: Host, json: SwimbleStr, out: *mut u64) -> i32 {
    let json = unsafe { s(json) };
    let id = rec(|r| {
        r.next_id += 1;
        r.prompts.push((r.next_id, json));
        r.next_id
    });
    unsafe { *out = id };
    SWIMBLE_OK
}

unsafe extern "C" fn prompt_cancel(_h: Host, req: u64) -> i32 {
    rec(|r| r.cancelled.push(req));
    SWIMBLE_OK
}

unsafe extern "C" fn notify_post(_h: Host, json: SwimbleStr) -> i32 {
    let json = unsafe { s(json) };
    rec(|r| r.notes.push(json));
    SWIMBLE_OK
}

unsafe extern "C" fn notify_withdraw(_h: Host, _id: SwimbleStr) -> i32 {
    SWIMBLE_OK
}

unsafe extern "C" fn kv_get(_h: Host, key: SwimbleStr, out: *mut SwimbleBuf) -> i32 {
    let key = unsafe { s(key) };
    match rec(|r| r.kv.get(&key).cloned()) {
        Some(v) => {
            fill(out, &v);
            SWIMBLE_OK
        }
        None => SWIMBLE_NOT_FOUND,
    }
}

unsafe extern "C" fn kv_set(_h: Host, key: SwimbleStr, v: *const u8, len: usize) -> i32 {
    let key = unsafe { s(key) };
    let v = unsafe { std::slice::from_raw_parts(v, len) }.to_vec();
    rec(|r| r.kv.insert(key, v));
    SWIMBLE_OK
}

unsafe extern "C" fn query(_h: Host, out: *mut u64) -> i32 {
    unsafe { *out = (1 << 20) - 1 };
    SWIMBLE_OK
}

unsafe extern "C" fn create_surface(_h: Host, conn: i32, json: SwimbleStr, out: *mut u64) -> i32 {
    let json = unsafe { s(json) };
    assert!(conn == 0 || conn == -1, "conn {conn}");
    serde_json::from_str::<serde_json::Value>(&json).expect("surface json");
    let id = rec(|r| {
        r.next_id += 1;
        r.surfaces.insert(r.next_id, json);
        r.next_id
    });
    unsafe { *out = id };
    SWIMBLE_OK
}

unsafe extern "C" fn push_pixel_buffer(
    _h: Host,
    _surface: u64,
    _pb: *mut c_void,
    _pts: i64,
    _flags: u32,
) -> i32 {
    SWIMBLE_UNSUPPORTED
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn push_i420(
    _h: Host,
    surface: u64,
    y: *const u8,
    u: *const u8,
    v: *const u8,
    sy: i32,
    su: i32,
    sv: i32,
    w: u32,
    h: u32,
    rotation: u32,
    _pts: i64,
) -> i32 {
    assert!(!y.is_null() && !u.is_null() && !v.is_null());
    assert!(sy as u32 >= w && su as u32 >= w.div_ceil(2) && sv as u32 >= w.div_ceil(2));
    assert!(w > 0 && h > 0 && rotation == 0);
    // Touch the last byte of each plane (the planes must be that long).
    unsafe {
        let _ = *y.add(sy as usize * (h as usize - 1) + w as usize - 1);
        let _ = *u.add(su as usize * (h.div_ceil(2) as usize - 1));
    }
    rec(|r| {
        assert!(!r.ended.contains(&surface), "push to an ended surface");
        *r.frames.entry(surface).or_default() += 1;
    });
    SWIMBLE_OK
}

unsafe extern "C" fn update_surface(_h: Host, surface: u64, json: SwimbleStr) -> i32 {
    let json = unsafe { s(json) };
    rec(|r| r.surfaces.insert(surface, json));
    SWIMBLE_OK
}

unsafe extern "C" fn end_surface(_h: Host, surface: u64) -> i32 {
    rec(|r| r.ended.push(surface));
    SWIMBLE_OK
}

unsafe extern "C" fn declare(_h: Host, json: SwimbleStr, active: bool) -> i32 {
    let json = unsafe { s(json) };
    rec(|r| r.chips.push((json, active)));
    SWIMBLE_OK
}

struct Tables {
    core: SwimbleCoreV1,
    connections: SwimbleConnectionsV1,
    ui: SwimbleUiV1,
    settings: SwimbleSettingsV1,
    prompts: SwimblePromptsV1,
    notify: SwimbleNotifyV1,
    storage: SwimbleStorageV1,
    permissions: SwimblePermissionsV1,
    video: SwimbleVideoV1,
    capture: SwimbleCaptureV1,
}

static mut TABLES: Option<&'static Tables> = None;

fn sz<T>() -> u32 {
    std::mem::size_of::<T>() as u32
}

unsafe extern "C" fn get_service(
    _h: Host,
    name: *const c_char,
    _min: u32,
    out_vt: *mut *const c_void,
    out_ver: *mut u32,
) -> i32 {
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_str().unwrap();
    // SAFETY: set once before the engine starts.
    let t = unsafe { TABLES.unwrap() };
    let vt: *const c_void = match name {
        "swimble.core" => (&t.core as *const SwimbleCoreV1).cast(),
        "swimble.connections" => (&t.connections as *const SwimbleConnectionsV1).cast(),
        "swimble.ui" => (&t.ui as *const SwimbleUiV1).cast(),
        "swimble.settings" => (&t.settings as *const SwimbleSettingsV1).cast(),
        "swimble.prompts" => (&t.prompts as *const SwimblePromptsV1).cast(),
        "swimble.notify" => (&t.notify as *const SwimbleNotifyV1).cast(),
        "swimble.storage" => (&t.storage as *const SwimbleStorageV1).cast(),
        "swimble.permissions" => (&t.permissions as *const SwimblePermissionsV1).cast(),
        "swimble.video" => (&t.video as *const SwimbleVideoV1).cast(),
        "swimble.capture" => (&t.capture as *const SwimbleCaptureV1).cast(),
        _ => return SWIMBLE_NOT_FOUND,
    };
    unsafe {
        *out_vt = vt;
        *out_ver = 1;
    }
    SWIMBLE_OK
}

fn host_table() -> &'static SwimbleHostV1 {
    let tables: &'static Tables = Box::leak(Box::new(Tables {
        core: SwimbleCoreV1 {
            struct_size: sz::<SwimbleCoreV1>(),
            get_info: Some(get_info),
            open_url: None,
        },
        connections: SwimbleConnectionsV1 {
            struct_size: sz::<SwimbleConnectionsV1>(),
            get_bound: Some(get_bound),
            get_focused: None,
            list: None,
            title: None,
            request_bind: None,
            get_user: None,
            get_channel: None,
        },
        ui: SwimbleUiV1 {
            struct_size: sz::<SwimbleUiV1>(),
            set_tree: Some(set_tree),
            patch_tree: Some(patch_tree),
            clear_tree: Some(clear_tree),
            open_window: Some(open_window),
            close_window: Some(close_window),
        },
        settings: SwimbleSettingsV1 {
            struct_size: sz::<SwimbleSettingsV1>(),
            register_schema: None,
            get: Some(settings_get),
            set: Some(settings_set),
            get_secret: Some(get_secret),
            set_secret: Some(set_secret),
        },
        prompts: SwimblePromptsV1 {
            struct_size: sz::<SwimblePromptsV1>(),
            show: Some(prompt_show),
            cancel: Some(prompt_cancel),
        },
        notify: SwimbleNotifyV1 {
            struct_size: sz::<SwimbleNotifyV1>(),
            post: Some(notify_post),
            withdraw: Some(notify_withdraw),
        },
        storage: SwimbleStorageV1 {
            struct_size: sz::<SwimbleStorageV1>(),
            kv_get: Some(kv_get),
            kv_set: Some(kv_set),
            kv_delete: None,
            kv_list: None,
        },
        permissions: SwimblePermissionsV1 {
            struct_size: sz::<SwimblePermissionsV1>(),
            query: Some(query),
            request: None,
        },
        video: SwimbleVideoV1 {
            struct_size: sz::<SwimbleVideoV1>(),
            create_surface: Some(create_surface),
            push_pixel_buffer: Some(push_pixel_buffer),
            push_i420: Some(push_i420),
            update_surface: Some(update_surface),
            end_surface: Some(end_surface),
        },
        capture: SwimbleCaptureV1 {
            struct_size: sz::<SwimbleCaptureV1>(),
            start: None,
            stop: None,
            list_devices: None,
            declare_capture_active: Some(declare),
        },
    }));
    // SAFETY: written once, before the engine (the only reader) starts.
    unsafe { TABLES = Some(tables) };
    Box::leak(Box::new(SwimbleHostV1 {
        struct_size: sz::<SwimbleHostV1>(),
        abi: SWIMBLE_EXT_ABI_VERSION,
        host_version: 0x010000,
        plugin_id: 7,
        granted_caps: (1 << 20) - 1,
        get_service: Some(get_service),
        release: Some(release),
        log: Some(log),
    }))
}

fn event(kind: u32, conn: i32, id: u64, value: i64, json: &str) {
    let ev = SwimbleEvent {
        struct_size: std::mem::size_of::<SwimbleEvent>() as u32,
        kind,
        connection: conn,
        reserved: 0,
        id,
        value,
        json: SwimbleStr::new(json),
        data: std::ptr::null(),
        data_len: 0,
    };
    // SAFETY: a valid event for the duration of the call.
    unsafe { mvid_engine_on_host_event((&ev as *const SwimbleEvent).cast()) };
}

fn ui_event(slot: &str, node: &str, value: serde_json::Value, session: Option<u32>) {
    let mut j = serde_json::json!({"slot":slot,"node":node,"action":"click","value":value,
                                   "context":{"conn":0}});
    if let Some(s) = session {
        j["context"]["session"] = s.into();
    }
    event(SWIMBLE_EV_UI, 0, 0, 0, &j.to_string());
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut(&mut Rec) -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if rec(&mut f) {
            return;
        }
        if Instant::now() > end {
            panic!(
                "timed out waiting for {what}: {:#?}",
                rec(|r| format!("{r:?}"))
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ----------------------------------------------------- fake plugin worker

fn peer(session: u32, name: &str, screen: bool, local: bool) -> PeerInfo {
    PeerInfo {
        session,
        name: name.into(),
        hash: format!("{session:040x}"),
        capable: true,
        app: true,
        screen,
        camera: false,
        screen_audio: false,
        is_local: local,
    }
}

/// Serve one engine connection: check its Hello, send the snapshot, report
/// what it sends.
async fn serve(listener: Listener, token: String, seen: mpsc::UnboundedSender<AppToPlugin>) {
    let conn = listener.accept().await.expect("accept");
    let mut w = &conn;
    let mut r = BufReader::new(&conn);
    let mut line = String::new();
    r.read_line(&mut line).await.unwrap();
    match decode_line::<AppToPlugin>(line.trim_end().as_bytes()).unwrap() {
        AppToPlugin::Hello {
            token: t,
            ipc_version,
            ..
        } => {
            assert_eq!(t, token, "the engine authenticates with the launch token");
            assert_eq!(ipc_version, IPC_VERSION);
        }
        m => panic!("expected hello, got {m:?}"),
    }
    let snapshot = [
        PluginToApp::Welcome {
            ipc_version: IPC_VERSION,
            plugin_version: "fake".into(),
            mumble_pid: Some(std::process::id()),
        },
        PluginToApp::Server {
            connected: true,
            server_hash: Some("fakeserver".into()),
            local_session: Some(1),
            local_name: Some("me".into()),
            local_hash: Some(format!("{:040x}", 1)),
        },
        PluginToApp::Channel {
            channel_id: 1,
            channel_name: "Lobby".into(),
            users: vec![
                peer(1, "me", false, true),
                peer(17, "alice", true, false),
                peer(18, "bob", false, false),
            ],
        },
        PluginToApp::RootTag {
            bridge_hash: None,
            status: TagStatus::Read,
        },
    ];
    for m in &snapshot {
        w.write_all(&encode_line(m)).await.unwrap();
    }
    loop {
        line.clear();
        match r.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if let Ok(m) = decode_line::<AppToPlugin>(line.trim_end().as_bytes()) {
            let _ = seen.send(m);
        }
    }
}

fn start_engine(
    rt: &tokio::runtime::Runtime,
    host: &'static SwimbleHostV1,
    n: u32,
) -> mpsc::UnboundedReceiver<AppToPlugin> {
    let name = format!("mvid-engine-test-{}-{n}.sock", std::process::id());
    let listener = {
        let _g = rt.enter();
        ListenerOptions::new()
            .name(name.clone().to_ns_name::<GenericNamespaced>().unwrap())
            .create_tokio()
            .unwrap()
    };
    let token = format!("token-{n}");
    let (tx, rx) = mpsc::unbounded_channel();
    rt.spawn(serve(listener, token.clone(), tx));
    let url = LaunchTarget {
        ipc: name,
        token,
        watch: None,
    }
    .to_url();
    let url = CString::new(url).unwrap();
    let version = CString::new("0.1.0").unwrap();
    let init = MvidEngineInit {
        struct_size: MvidEngineInit::SIZE,
        abi: MVID_ENGINE_ABI_VERSION,
        launch_url: url.as_ptr(),
        host: (host as *const SwimbleHostV1).cast(),
        host_pid: std::process::id(),
        plugin_id: 7,
        plugin_version: version.as_ptr(),
    };
    let t = Instant::now();
    // SAFETY: a valid init; strings outlive the call.
    assert_eq!(unsafe { mvid_engine_start(&init) }, MVID_ENGINE_OK);
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "start must not block"
    );
    // SAFETY: as above.
    assert_eq!(
        unsafe { mvid_engine_start(&init) },
        mvid_engine_abi::MVID_ENGINE_ERR_RUNNING
    );
    rx
}

fn recv_until(
    rt: &tokio::runtime::Runtime,
    rx: &mut mpsc::UnboundedReceiver<AppToPlugin>,
    what: &str,
    mut f: impl FnMut(&AppToPlugin) -> bool,
) {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let m = rx.recv().await.expect("plugin connection closed");
                if f(&m) {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    });
}

/// The node with `id` in a document.
fn node(doc: &str, id: &str) -> Option<serde_json::Value> {
    fn walk(v: &serde_json::Value, id: &str) -> Option<serde_json::Value> {
        if v.get("id").and_then(|i| i.as_str()) == Some(id) {
            return Some(v.clone());
        }
        for c in v
            .get("children")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(n) = walk(c, id) {
                return Some(n);
            }
        }
        None
    }
    let v: serde_json::Value = serde_json::from_str(doc).ok()?;
    walk(&v["root"], id)
}

fn tree(slot: &str) -> Option<String> {
    rec(|r| r.trees.get(slot).cloned())
}

#[test]
fn engine_in_a_fake_swimble() {
    // SAFETY: before any engine thread starts.
    unsafe { std::env::set_var("MVID_ENGINE_TEST_PATTERN", "1") };
    assert_eq!(mvid_engine_abi(), MVID_ENGINE_ABI_VERSION);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let host = host_table();

    // 1. Start: connects as the app and renders the UI.
    let mut from_engine = start_engine(&rt, host, 1);
    wait_for("the UI", 20, |r| {
        r.trees.contains_key("hud:0")
            && r.trees
                .get("hud:0")
                .is_some_and(|t| t.contains("Share Screen"))
            && r.trees.contains_key("settings")
            && r.trees
                .get("user_menu")
                .is_some_and(|t| t.contains("Watch screen"))
            && r.trees.contains_key("user_decoration")
            && r.trees.contains_key("status")
            && r.trees.contains_key("window:viewer")
    });
    let settings = tree("settings").unwrap();
    for needle in [
        "Video quality",
        "Share computer audio",
        "Extra buffering",
        "Most direct viewers",
        "Help relay streams",
        "Max resolution",
        "STUN servers",
        "Log level",
    ] {
        assert!(settings.contains(needle), "settings lack {needle:?}");
    }
    assert!(
        tree("user_decoration").unwrap().contains("\"for\":17"),
        "alice is marked as sharing"
    );
    assert!(
        rec(|r| r.logs.iter().any(|l| l.contains("synthetic audio device"))),
        "no platform audio device: {:?}",
        rec(|r| r.logs.clone())
    );

    // 2. Share via the HUD: plugin state, chip, preview surface.
    ui_event("hud:0", "share.screen", serde_json::Value::Null, None);
    recv_until(&rt, &mut from_engine, "SetState screen", |m| {
        matches!(m, AppToPlugin::SetState { screen: true, .. })
    });
    wait_for("preview frames on a surface", 20, |r| {
        r.frames.values().any(|n| *n >= 3)
            && r.chips
                .iter()
                .any(|(j, on)| *on && j.contains("\"screen\""))
    });
    let (surface, json) = rec(|r| {
        let (id, j) = r.surfaces.iter().next().unwrap();
        (*id, j.clone())
    });
    assert!(json.contains("You · screen"), "{json}");
    wait_for("the viewer tile and HUD stop", 10, |r| {
        r.trees
            .get("window:viewer")
            .is_some_and(|t| t.contains(&format!("\"surface_id\":{surface}")))
            && r.trees
                .get("hud:0")
                .is_some_and(|t| t.contains("Stop Screen"))
            && r.trees.get("status").is_some_and(|t| t.contains("Live"))
    });

    // Hidden surface: our preview is not pushed.
    event(
        SWIMBLE_EV_SURFACE_VISIBILITY,
        0,
        surface,
        0,
        r#"{"visible":false}"#,
    );
    std::thread::sleep(Duration::from_millis(300));
    let before = rec(|r| r.frames[&surface]);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(rec(|r| r.frames[&surface]), before, "hidden: paused");
    event(
        SWIMBLE_EV_SURFACE_VISIBILITY,
        0,
        surface,
        1,
        r#"{"visible":true}"#,
    );
    wait_for("frames again", 10, |r| r.frames[&surface] > before);

    // 3. Sharing without a bridge asks about direct connections.
    wait_for("the P2P prompt", 15, |r| {
        r.prompts
            .iter()
            .any(|(_, j)| j.contains("Connect directly?"))
    });
    let req = rec(|r| r.prompts.last().unwrap().0);
    event(
        SWIMBLE_EV_PROMPT_RESULT,
        -1,
        req,
        0,
        r#"{"button":"once","fields":{}}"#,
    );
    wait_for("consent shown in the settings", 10, |r| {
        r.trees
            .get("settings")
            .is_some_and(|t| t.contains("Allowed on this server"))
    });
    assert_eq!(rec(|r| r.prompts.len()), 1, "asked once");

    // 4. Menu click for a user who does not share; a settings change.
    ui_event(
        "user_menu",
        "watch.screen",
        serde_json::Value::Null,
        Some(18),
    );
    wait_for("the notification", 10, |r| {
        r.notes.iter().any(|n| n.contains("bob is not sharing"))
    });
    event(
        SWIMBLE_EV_UI,
        -1,
        0,
        0,
        r#"{"slot":"settings","node":"p2p.max_viewers","action":"change","value":5}"#,
    );
    wait_for("saved settings", 10, |r| {
        r.kv.get("config.toml")
            .is_some_and(|v| String::from_utf8_lossy(v).contains("p2p_max_viewers = 5"))
    });

    // 5. The chip's [Stop].
    event(
        SWIMBLE_EV_CAPTURE_ENDED,
        -1,
        0,
        0,
        r#"{"reason":"user","id":"screen"}"#,
    );
    recv_until(&rt, &mut from_engine, "SetState off", |m| {
        matches!(m, AppToPlugin::SetState { screen: false, .. })
    });
    wait_for("surface ended", 10, |r| r.ended.contains(&surface));

    // 6. Stop: everything removed; buffers released.
    assert_eq!(mvid_engine_stop(3000), MVID_ENGINE_OK);
    assert!(!mvid_engine::engine::is_running());
    rec(|r| {
        assert!(r.trees.is_empty(), "trees left: {:?}", r.trees.keys());
        assert!(r.cleared.contains(&"settings".to_string()));
        assert_eq!(r.outstanding_bufs, 0, "every host buffer released");
    });
    recv_until(&rt, &mut from_engine, "Bye", |m| {
        matches!(m, AppToPlugin::Bye)
    });
    assert_eq!(mvid_engine_stop(100), MVID_ENGINE_OK, "stop twice");

    // Start again after stop (disable/enable): settings come back.
    rec(|r| r.cleared.clear());
    let _from_engine = start_engine(&rt, host, 2);
    wait_for("the UI again", 20, |r| {
        r.trees.get("settings").is_some_and(|t| {
            node(t, "p2p.max_viewers").is_some_and(|n| n["value"] == serde_json::json!(5))
        })
    });
    assert_eq!(mvid_engine_stop(3000), MVID_ENGINE_OK);
    rec(|r| {
        assert!(r.trees.is_empty());
        assert_eq!(r.outstanding_bufs, 0);
    });
}
