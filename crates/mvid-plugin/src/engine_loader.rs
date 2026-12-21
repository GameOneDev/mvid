//! Finding and loading the Swimble-only video engine
//! (`swimble/libmvid_engine.dylib`, C ABI in `crates/mvid-engine-abi`).
//!
//! Only used when Swimble attached the plugin ([`crate::swimble`]); stock
//! Mumble never gets here, so the plugin itself never loads libwebrtc.
//!
//! * Location: `MVID_ENGINE=<path>` (development), else
//!   `<bundle_dir>/swimble/<lib>` with `bundle_dir` from `swimble.core`
//!   `get_info` (the extracted bundle root), else relative to this library's
//!   own image (`dladdr`): `../swimble/<lib>` (the installed bundle layout:
//!   `<root>/macos/libmvid_plugin.dylib` next to
//!   `<root>/swimble/libmvid_engine.dylib`, see
//!   `scripts/package-plugin.sh` and Swimble's `plugin_host/bundle.rs`), then
//!   `swimble/<lib>` beside it. `MVID_ENGINE=0` switches native video off.
//! * Loading: `dlopen(RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE)`; the image is
//!   never unloaded (disable/re-enable reuses it, and stray engine threads can
//!   never outlive their code). Then `mvid_engine_abi()` must report the same
//!   major as `mvid_engine_abi::MVID_ENGINE_ABI_VERSION`.
//! * One libwebrtc per process: on macOS the engine is refused when the
//!   Objective-C class `RTCPeerConnectionFactory` already exists (another
//!   copy of WebRTC is loaded; two copies clash at runtime), unless that copy
//!   is our own engine from an earlier enable.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mvid_engine_abi as abi;

/// Environment variable overriding the engine location (`0`/`off` disables).
pub const ENGINE_ENV: &str = "MVID_ENGINE";
/// Bundle subdirectory holding the `<swimble>` components.
pub const ENGINE_DIR: &str = "swimble";

/// Why the engine is not used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoadError {
    /// `MVID_ENGINE=0`.
    #[error("native video is switched off ({ENGINE_ENV}=0)")]
    Disabled,
    /// No engine library in any candidate location.
    #[error(
        "the video engine ({ENGINE_DIR}/{}) is not installed",
        engine_file_name()
    )]
    NotFound(Vec<PathBuf>),
    /// `dlopen` failed.
    #[error("the video engine could not be loaded: {0}")]
    Open(String),
    /// A required export is missing.
    #[error("the video engine lacks {0}")]
    MissingSymbol(&'static str),
    /// Incompatible engine ABI.
    #[error("the video engine has ABI {}.{}, this plugin needs {}.x", abi::abi_major_of(*.found), abi::abi_minor_of(*.found), abi::MVID_ENGINE_ABI_MAJOR)]
    Abi {
        /// What `mvid_engine_abi()` returned.
        found: u32,
    },
    /// Another libwebrtc is already loaded in this process.
    #[error("another copy of WebRTC is already loaded in this process")]
    ForeignWebRtc,
    /// `mvid_engine_start` failed.
    #[error("the video engine did not start (status {0})")]
    Start(i32),
    /// The worker has no IPC endpoint for the engine to connect to.
    #[error("the plugin's local IPC endpoint is unavailable")]
    NoIpc,
    /// Swimble has not granted a capability the engine cannot work without
    /// (the user can switch capabilities off in Swimble's settings).
    #[error("Swimble has not granted the {0} permission")]
    CapsNotGranted(&'static str),
    /// No dynamic loading on this platform.
    #[error("native video is not supported on this platform")]
    Unsupported,
}

/// File name of the engine library on this platform
/// (`libmvid_engine.dylib`, `libmvid_engine.so`, `mvid_engine.dll`).
pub fn engine_file_name() -> String {
    format!(
        "{}mvid_engine{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

/// Candidate engine paths, most specific first: the bundle root reported by
/// Swimble, then relative to the plugin library's own file.
pub fn candidates(bundle_dir: Option<&Path>, plugin_image: Option<&Path>) -> Vec<PathBuf> {
    let name = engine_file_name();
    let mut v = Vec::new();
    if let Some(b) = bundle_dir.filter(|b| !b.as_os_str().is_empty()) {
        v.push(b.join(ENGINE_DIR).join(&name));
    }
    if let Some(dir) = plugin_image.and_then(Path::parent) {
        if let Some(root) = dir.parent() {
            v.push(root.join(ENGINE_DIR).join(&name));
        }
        v.push(dir.join(ENGINE_DIR).join(&name));
    }
    v.dedup();
    v
}

/// Pick the engine file: `override_` (the [`ENGINE_ENV`] value) first, else
/// the first existing [`candidates`] entry.
pub fn locate(
    override_: Option<&str>,
    bundle_dir: Option<&Path>,
    plugin_image: Option<&Path>,
) -> Result<PathBuf, LoadError> {
    if let Some(v) = override_.map(str::trim).filter(|v| !v.is_empty()) {
        if matches!(
            v.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        ) {
            return Err(LoadError::Disabled);
        }
        let p = PathBuf::from(v);
        return if p.is_file() {
            Ok(p)
        } else {
            Err(LoadError::NotFound(vec![p]))
        };
    }
    let all = candidates(bundle_dir, plugin_image);
    all.iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or(LoadError::NotFound(all))
}

/// Path of the image this code was loaded from (the plugin library, or the
/// test executable), via `dladdr`.
#[cfg(unix)]
pub fn plugin_image_path() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: dladdr only inspects the address of one of our own functions;
    // the returned name is a NUL-terminated string owned by the loader.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        let addr = plugin_image_path as *const () as *const c_void;
        if libc::dladdr(addr, &mut info) == 0 || info.dli_fname.is_null() {
            return None;
        }
        let bytes = std::ffi::CStr::from_ptr(info.dli_fname).to_bytes();
        let p = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
        // A bare name (main executable on some loaders) says nothing useful.
        p.is_absolute().then_some(p)
    }
}

/// Path of the image this code was loaded from (not available here).
#[cfg(not(unix))]
pub fn plugin_image_path() -> Option<PathBuf> {
    None
}

/// A loaded, ABI-checked engine (its image stays mapped forever).
#[derive(Clone, Copy)]
pub struct Engine {
    abi: u32,
    start: abi::mvid_engine_start_fn,
    on_host_event: abi::mvid_engine_on_host_event_fn,
    stop: abi::mvid_engine_stop_fn,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("abi", &format_args!("{:#x}", self.abi))
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// `mvid_engine_abi()` of the loaded engine.
    pub fn abi(&self) -> u32 {
        self.abi
    }

    /// `mvid_engine_start` (asynchronous by contract).
    pub fn start(&self, init: &abi::MvidEngineInit) -> Result<(), LoadError> {
        // SAFETY: `init` is a valid MvidEngineInit for the call; the engine
        // implements the header's contract.
        match unsafe { (self.start)(init) } {
            abi::MVID_ENGINE_OK => Ok(()),
            s => Err(LoadError::Start(s)),
        }
    }

    /// `mvid_engine_on_host_event`.
    ///
    /// # Safety
    /// `event` is the `const SwimbleEvent *` the host passed to
    /// `on_host_event`, still within that call.
    pub unsafe fn on_host_event(&self, event: *const c_void) {
        // SAFETY: see the function docs.
        unsafe { (self.on_host_event)(event) }
    }

    /// `mvid_engine_stop`; whether the engine stopped within `timeout`.
    pub fn stop(&self, timeout: Duration) -> bool {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: plain call into the engine.
        unsafe { (self.stop)(ms) == abi::MVID_ENGINE_OK }
    }
}

/// Load and check the engine at `path`.
#[cfg(unix)]
pub fn load(path: &Path) -> Result<Engine, LoadError> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| LoadError::Open("path contains a NUL byte".into()))?;
    // SAFETY: dlopen/dlsym/dlerror with a valid NUL-terminated path; the
    // handle is deliberately leaked (RTLD_NODELETE: never unloaded).
    unsafe {
        let already = libc::dlopen(
            c_path.as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NOLOAD,
        );
        if already.is_null() && foreign_webrtc_loaded() {
            return Err(LoadError::ForeignWebRtc);
        }
        let h = libc::dlopen(
            c_path.as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
        );
        if !already.is_null() {
            // Drop the probe's reference; `h` keeps one.
            libc::dlclose(already);
        }
        if h.is_null() {
            return Err(LoadError::Open(dl_error()));
        }
        let sym = |name: &'static std::ffi::CStr| {
            let p = libc::dlsym(h, name.as_ptr());
            if p.is_null() {
                Err(LoadError::MissingSymbol(
                    name.to_str().unwrap_or("an export"),
                ))
            } else {
                Ok(p)
            }
        };
        let abi_fn: abi::mvid_engine_abi_fn = std::mem::transmute(sym(abi::SYM_ABI)?);
        let start: abi::mvid_engine_start_fn = std::mem::transmute(sym(abi::SYM_START)?);
        let on_host_event: abi::mvid_engine_on_host_event_fn =
            std::mem::transmute(sym(abi::SYM_ON_HOST_EVENT)?);
        let stop: abi::mvid_engine_stop_fn = std::mem::transmute(sym(abi::SYM_STOP)?);
        let found = abi_fn();
        if !abi::compatible(found) {
            return Err(LoadError::Abi { found });
        }
        Ok(Engine {
            abi: found,
            start,
            on_host_event,
            stop,
        })
    }
}

/// Load and check the engine at `path` (no engine on this platform).
#[cfg(not(unix))]
pub fn load(_path: &Path) -> Result<Engine, LoadError> {
    Err(LoadError::Unsupported)
}

#[cfg(unix)]
unsafe fn dl_error() -> String {
    // SAFETY: dlerror returns NULL or a NUL-terminated thread-local string.
    unsafe {
        let e = libc::dlerror();
        if e.is_null() {
            "unknown error".into()
        } else {
            std::ffi::CStr::from_ptr(e).to_string_lossy().into_owned()
        }
    }
}

/// Whether WebRTC's Objective-C classes are already registered in this
/// process (another libwebrtc copy is loaded). Uses `objc_getClass` through
/// `dlsym`, so the plugin does not link libobjc.
#[cfg(target_os = "macos")]
fn foreign_webrtc_loaded() -> bool {
    type GetClass = unsafe extern "C" fn(*const std::ffi::c_char) -> *mut c_void;
    // SAFETY: objc_getClass has this signature and only looks the class up.
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, c"objc_getClass".as_ptr());
        if f.is_null() {
            return false;
        }
        let get_class: GetClass = std::mem::transmute(f);
        !get_class(c"RTCPeerConnectionFactory".as_ptr()).is_null()
    }
}

/// WebRTC only registers Objective-C classes on Apple platforms.
#[cfg(all(unix, not(target_os = "macos")))]
fn foreign_webrtc_loaded() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_name_per_platform() {
        let n = engine_file_name();
        if cfg!(target_os = "macos") {
            assert_eq!(n, "libmvid_engine.dylib");
        } else if cfg!(windows) {
            assert_eq!(n, "mvid_engine.dll");
        } else {
            assert_eq!(n, "libmvid_engine.so");
        }
    }

    #[test]
    fn candidate_order_matches_the_bundle_layout() {
        let n = engine_file_name();
        let root = Path::new("/plugins/mvid/0.1.0");
        let lib = root.join("macos").join("libmvid_plugin.dylib");
        assert_eq!(
            candidates(Some(root), Some(&lib)),
            vec![
                root.join("swimble").join(&n),
                root.join("macos").join("swimble").join(&n),
            ],
            "bundle_dir and ../swimble coincide (deduplicated)"
        );
        assert_eq!(
            candidates(None, Some(&lib)),
            vec![
                root.join("swimble").join(&n),
                root.join("macos").join("swimble").join(&n),
            ]
        );
        assert_eq!(
            candidates(Some(Path::new("")), None),
            Vec::<PathBuf>::new(),
            "empty bundle_dir (host could not tell) is ignored"
        );
    }

    #[test]
    fn locate_rules() {
        let dir = std::env::temp_dir().join(format!("mvid-engine-locate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lib_dir = dir.join("macos");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let lib = lib_dir.join("libmvid_plugin.dylib");

        for off in ["0", "off", " OFF ", "false"] {
            assert_eq!(
                locate(Some(off), Some(&dir), Some(&lib)),
                Err(LoadError::Disabled)
            );
        }
        assert!(matches!(
            locate(None, Some(&dir), Some(&lib)),
            Err(LoadError::NotFound(c)) if c.len() == 2
        ));
        assert!(matches!(
            locate(Some("/nonexistent/engine"), Some(&dir), Some(&lib)),
            Err(LoadError::NotFound(c)) if c == vec![PathBuf::from("/nonexistent/engine")]
        ));

        let engine = dir.join("swimble").join(engine_file_name());
        std::fs::create_dir_all(engine.parent().unwrap()).unwrap();
        std::fs::write(&engine, b"x").unwrap();
        assert_eq!(locate(None, Some(&dir), None), Ok(engine.clone()));
        assert_eq!(
            locate(None, None, Some(&lib)),
            Ok(engine.clone()),
            "dladdr fallback"
        );
        assert_eq!(locate(Some(""), None, Some(&lib)), Ok(engine.clone()));
        assert_eq!(
            locate(Some(engine.to_str().unwrap()), None, None),
            Ok(engine.clone())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_messages_read_well() {
        assert_eq!(
            LoadError::Abi { found: 2 << 16 }.to_string(),
            "the video engine has ABI 2.0, this plugin needs 1.x"
        );
        assert!(
            LoadError::NotFound(vec![])
                .to_string()
                .contains(&format!("swimble/{}", engine_file_name()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn loading_garbage_fails_cleanly() {
        let dir = std::env::temp_dir().join(format!("mvid-engine-garbage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(engine_file_name());
        std::fs::write(&p, b"not a library").unwrap();
        assert!(matches!(load(&p), Err(LoadError::Open(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn own_image_is_found() {
        // The test executable here; libmvid_plugin.* in a real host.
        if let Some(p) = plugin_image_path() {
            assert!(p.is_absolute());
        }
    }
}
