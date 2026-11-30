//! Answers to Mumble's plugin updater (`mumble_hasUpdate` /
//! `mumble_getUpdateDownloadURL`), docs/design/auto-update.md §3.
//!
//! Mumble calls these only when the user turned on "Automatically download
//! and install plugin updates", possibly without `mumble_init` (plugin not
//! enabled), from a `QtConcurrent` worker thread. So nothing here touches the
//! worker, the plugin state or Mumble's API table.
//!
//! The check runs on one short-lived thread (DNS has no timeout) and is
//! waited for at most [`CHECK_TIMEOUT`]. If it is late, the answer is "no
//! update" and the library is pinned, since the thread still runs code from
//! this image.

use std::ffi::{CString, c_void};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mvid_proto::release::{self, Version};

use crate::ffi::MumbleStringWrapper;
use crate::https::{self, HttpError};

/// Longest `mumble_hasUpdate` blocks (wall clock, whole check).
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// A finished check is reused this long.
pub const CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// Fetches a URL before a deadline (production: [`https::get`]).
pub type Fetcher = Arc<dyn Fn(&str, Instant) -> Result<Vec<u8>, HttpError> + Send + Sync>;

struct Cache {
    at: Instant,
    url: Option<String>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
/// Strings handed to Mumble with `needsReleasing` (as addresses).
static OWNED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn lock<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `mumble_hasUpdate`: whether a newer plugin release exists.
pub fn has_update() -> bool {
    has_update_with(CHECK_TIMEOUT, Arc::new(https::get))
}

/// [`has_update`] with an injected fetcher and timeout.
pub(crate) fn has_update_with(timeout: Duration, fetch: Fetcher) -> bool {
    if let Some(c) = lock(&CACHE).as_ref()
        && c.at.elapsed() < CACHE_TTL
    {
        return c.url.is_some();
    }
    let url = run_check(timeout, fetch);
    let found = url.is_some();
    *lock(&CACHE) = Some(Cache {
        at: Instant::now(),
        url,
    });
    found
}

fn run_check(timeout: Duration, fetch: Fetcher) -> Option<String> {
    let Ok(current) = Version::parse(env!("CARGO_PKG_VERSION")) else {
        return None;
    };
    let (tx, rx) = mpsc::channel();
    let started = std::thread::Builder::new()
        .name("mvid-update-check".into())
        .spawn(move || {
            let deadline = Instant::now() + timeout;
            let url = check_with(&current, &|u| fetch(u, deadline));
            let _ = tx.send(url);
        });
    if let Err(e) = started {
        tracing::info!(error = %e, "update check thread not started");
        return None;
    }
    match rx.recv_timeout(timeout) {
        Ok(url) => url,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // The thread still executes code from this library.
            let pinned = crate::util::pin_library();
            tracing::info!(pinned, "update check timed out");
            None
        }
        // The thread panicked (or ended without an answer).
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
    }
}

/// The check itself: the download URL of a newer plugin, if any.
pub(crate) fn check_with(
    current: &Version,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, HttpError>,
) -> Option<String> {
    let body = match fetch(release::API_LATEST) {
        Ok(b) => b,
        Err(e) => {
            tracing::info!(error = %e, "update check failed");
            return None;
        }
    };
    let rel = match release::parse_release(&body) {
        Ok(r) => r,
        Err(e) => {
            tracing::info!(error = %e, "update check: unusable release");
            return None;
        }
    };
    // `/releases/latest` never returns prereleases; skip any anyway.
    if rel.is_prerelease() || !release::is_newer(current, &rel.version, false) {
        tracing::debug!(latest = %rel.version, "plugin is up to date");
        return None;
    }
    let name = release::plugin_asset_name(&rel.version);
    let asset = release::find_asset(&rel, release::DOWNLOAD_BASE, &name)?;
    tracing::info!(latest = %rel.version, "plugin update available");
    Some(release::expected_download_url(
        release::DOWNLOAD_BASE,
        &rel.tag,
        &asset.name,
    ))
}

/// `mumble_getUpdateDownloadURL`: the URL found by the last check (an owned
/// string Mumble releases), or an empty static string. Never checks itself.
pub fn download_url_wrapper() -> MumbleStringWrapper {
    let url = lock(&CACHE).as_ref().and_then(|c| c.url.clone());
    let Some(c) = url.and_then(|u| CString::new(u).ok()) else {
        return MumbleStringWrapper {
            data: c"".as_ptr(),
            size: 0,
            needsReleasing: false,
        };
    };
    let size = c.as_bytes().len();
    let data = c.into_raw();
    lock(&OWNED).push(data as usize);
    MumbleStringWrapper {
        data,
        size,
        needsReleasing: true,
    }
}

/// `mumble_releaseResource`: frees `ptr` only if we handed it out (and only
/// once); anything else is ignored.
pub fn release(ptr: *const c_void) {
    if ptr.is_null() {
        return;
    }
    let owned = {
        let mut o = lock(&OWNED);
        match o.iter().position(|p| *p == ptr as usize) {
            Some(i) => {
                o.swap_remove(i);
                true
            }
            None => false,
        }
    };
    if owned {
        // SAFETY: the pointer came from `CString::into_raw` in
        // `download_url_wrapper` and was removed from OWNED, so it is freed
        // exactly once.
        drop(unsafe { CString::from_raw(ptr as *mut std::ffi::c_char) });
    }
}

/// Tests: serialize access to the process-wide cache.
#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Tests: set the cache as if a check had found `url`.
#[cfg(test)]
pub(crate) fn set_cache_for_test(url: Option<&str>) {
    *lock(&CACHE) = Some(Cache {
        at: Instant::now(),
        url: url.map(str::to_string),
    });
}

#[cfg(test)]
pub(crate) fn clear_cache_for_test() {
    *lock(&CACHE) = None;
}

#[cfg(test)]
pub(crate) fn owned_count_for_test() -> usize {
    lock(&OWNED).len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    pub(crate) fn release_json(ver: &str, pre: bool, with_asset: bool) -> Vec<u8> {
        let asset = if with_asset {
            format!(
                r#"{{"name": "mvid-{ver}.mumble_plugin", "size": 10,
                   "browser_download_url": "https://github.com/GameOneDev/mvid/releases/download/v{ver}/mvid-{ver}.mumble_plugin"}}"#
            )
        } else {
            String::new()
        };
        format!(
            r#"{{"tag_name": "v{ver}", "draft": false, "prerelease": {pre},
                "html_url": "https://github.com/GameOneDev/mvid/releases/tag/v{ver}",
                "assets": [{asset}]}}"#
        )
        .into_bytes()
    }

    #[test]
    fn check_finds_a_newer_plugin() {
        let seen = Mutex::new(Vec::new());
        let fetch = |u: &str| {
            seen.lock().unwrap().push(u.to_string());
            Ok(release_json("0.3.0", false, true))
        };
        assert_eq!(
            check_with(&v("0.2.0"), &fetch).as_deref(),
            Some(
                "https://github.com/GameOneDev/mvid/releases/download/v0.3.0/mvid-0.3.0.mumble_plugin"
            )
        );
        assert_eq!(*seen.lock().unwrap(), vec![release::API_LATEST.to_string()]);
        // A prerelease plugin is offered the final version.
        assert!(check_with(&v("0.3.0-rc.1"), &fetch).is_some());
    }

    #[test]
    fn check_finds_nothing() {
        let same = |_: &str| Ok(release_json("0.2.0", false, true));
        assert_eq!(check_with(&v("0.2.0"), &same), None);
        let older = |_: &str| Ok(release_json("0.1.0", false, true));
        assert_eq!(check_with(&v("0.2.0"), &older), None);
        let pre = |_: &str| Ok(release_json("0.3.0", true, true));
        assert_eq!(check_with(&v("0.2.0"), &pre), None);
        let pre2 = |_: &str| Ok(release_json("0.3.0-rc.1", false, true));
        assert_eq!(check_with(&v("0.2.0"), &pre2), None);
        let no_asset = |_: &str| Ok(release_json("0.3.0", false, false));
        assert_eq!(check_with(&v("0.2.0"), &no_asset), None);
        let err = |_: &str| Err(HttpError::Timeout);
        assert_eq!(check_with(&v("0.2.0"), &err), None);
        let junk = |_: &str| Ok(b"<html>".to_vec());
        assert_eq!(check_with(&v("0.2.0"), &junk), None);
    }

    #[test]
    fn has_update_caches_and_bounds_the_wait() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_cache_for_test();
        let calls = Arc::new(Mutex::new(0));
        let c = calls.clone();
        let fetch: Fetcher = Arc::new(move |_, _| {
            *c.lock().unwrap() += 1;
            Ok(release_json("999.0.0", false, true))
        });
        assert!(has_update_with(Duration::from_secs(5), fetch.clone()));
        assert!(has_update_with(Duration::from_secs(5), fetch));
        assert_eq!(*calls.lock().unwrap(), 1, "second call uses the cache");

        // Slow fetcher: false within the bound.
        clear_cache_for_test();
        let slow: Fetcher = Arc::new(|_, _| {
            std::thread::sleep(Duration::from_millis(800));
            Ok(release_json("999.0.0", false, true))
        });
        let t = Instant::now();
        assert!(!has_update_with(Duration::from_millis(100), slow));
        assert!(t.elapsed() < Duration::from_millis(600));

        // A panicking fetcher: false, no panic here.
        clear_cache_for_test();
        let boom: Fetcher = Arc::new(|_, _| panic!("fetch exploded"));
        assert!(!has_update_with(Duration::from_secs(5), boom));
        clear_cache_for_test();
    }

    #[test]
    fn wrapper_and_release() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_cache_for_test();
        let w = download_url_wrapper();
        assert!(!w.needsReleasing);
        assert_eq!(w.size, 0);

        let url =
            "https://github.com/GameOneDev/mvid/releases/download/v9.0.0/mvid-9.0.0.mumble_plugin";
        set_cache_for_test(Some(url));
        let before = owned_count_for_test();
        let w = download_url_wrapper();
        assert!(w.needsReleasing);
        assert_eq!(w.size, url.len());
        // SAFETY: `size` bytes at `data`, owned until released.
        let s = unsafe { std::slice::from_raw_parts(w.data as *const u8, w.size) };
        assert_eq!(s, url.as_bytes());
        assert_eq!(owned_count_for_test(), before + 1);
        release(w.data as *const c_void);
        assert_eq!(owned_count_for_test(), before);
        // Second release and foreign pointers are ignored.
        release(w.data as *const c_void);
        let foreign = c"static";
        release(foreign.as_ptr() as *const c_void);
        release(std::ptr::null());
        assert_eq!(owned_count_for_test(), before);
        clear_cache_for_test();
    }
}
