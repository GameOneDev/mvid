//! Keep the screen awake while watching video, like other video players.
//!
//! While at least one remote video is on screen (the window is visible and
//! a tile of somebody else's stream is drawn; our own preview does not
//! count) mvid asks the OS not to dim or sleep the display, start the
//! screensaver or lock the session for inactivity:
//!
//! * macOS: an IOKit `PreventUserIdleDisplaySleep` power assertion (what
//!   QuickTime and browsers hold; `pmset -g assertions` lists it).
//! * Windows: a power request (`PowerCreateRequest`) with
//!   `PowerRequestDisplayRequired` + `PowerRequestSystemRequired`; unlike
//!   `SetThreadExecutionState` it is not tied to a thread.
//! * Linux/BSD: `org.freedesktop.ScreenSaver.Inhibit` on the session bus,
//!   or the XDG desktop portal's `Inhibit` (idle) when that is missing
//!   (sandboxes).
//!
//! It is held as soon as remote video shows and released a few seconds
//! after it stops showing ([`RELEASE_DELAY`]), so tiles that change briefly
//! do not make it flap; turning the setting off releases at once. The
//! decision is pure logic ([`Controller`]); the OS calls run on their own
//! thread, so a slow D-Bus never blocks the UI or the runtime. Failures are
//! logged once and never fatal. Headless runs never start this.

use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// How long after the last remote video disappeared the screen may sleep
/// again.
pub const RELEASE_DELAY: Duration = Duration::from_secs(5);

/// After a failed acquire, try again this often while remote video is still
/// on screen (e.g. the Linux session bus was not up yet).
pub const RETRY_DELAY: Duration = Duration::from_secs(30);

/// The reason shown by the OS (e.g. `pmset -g assertions`).
const REASON: &str = "mvid: watching video";

/// What to do with the OS inhibitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Acquire,
    Release,
}

/// Result of one [`Controller::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Step {
    /// Change to make now, if any.
    pub action: Option<Action>,
    /// Call [`Controller::step`] again at this time (pending release).
    pub wake_at: Option<Instant>,
}

/// Decides when the inhibitor is held: at once when remote video shows
/// (and the setting is on), [`Controller::delay`] after it stopped showing,
/// at once when the setting is turned off.
#[derive(Debug)]
pub struct Controller {
    delay: Duration,
    held: bool,
    release_at: Option<Instant>,
}

impl Controller {
    pub fn new(delay: Duration) -> Self {
        Self {
            delay,
            held: false,
            release_at: None,
        }
    }

    /// Whether the inhibitor is (meant to be) held.
    pub fn held(&self) -> bool {
        self.held
    }

    /// The current inputs: remote video on screen, setting on, and the time.
    pub fn step(&mut self, watching: bool, enabled: bool, now: Instant) -> Step {
        if !enabled {
            self.release_at = None;
            return Step {
                action: self.release_now(),
                wake_at: None,
            };
        }
        if watching {
            self.release_at = None;
            if self.held {
                return Step::default();
            }
            self.held = true;
            return Step {
                action: Some(Action::Acquire),
                wake_at: None,
            };
        }
        if !self.held {
            return Step::default();
        }
        let at = *self.release_at.get_or_insert(now + self.delay);
        if now >= at {
            self.release_at = None;
            Step {
                action: self.release_now(),
                wake_at: None,
            }
        } else {
            Step {
                action: None,
                wake_at: Some(at),
            }
        }
    }

    /// Quitting: release without delay.
    pub fn release_now(&mut self) -> Option<Action> {
        self.release_at = None;
        std::mem::take(&mut self.held).then_some(Action::Release)
    }
}

/// One OS mechanism that keeps the display awake.
pub trait Backend {
    /// Name for the logs.
    fn name(&self) -> &'static str;
    /// Start keeping the display awake.
    fn acquire(&mut self) -> Result<(), String>;
    /// Stop keeping it awake (only called after a successful acquire).
    fn release(&mut self) -> Result<(), String>;
}

/// Applies [`Action`]s to a [`Backend`], logging each kind of failure once.
pub struct Holder<B: Backend> {
    backend: B,
    active: bool,
    /// The last action asked for was [`Action::Acquire`].
    wanted: bool,
    acquire_failed: bool,
    release_failed: bool,
}

impl<B: Backend> Holder<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            active: false,
            wanted: false,
            acquire_failed: false,
            release_failed: false,
        }
    }

    /// Whether the OS inhibitor is actually held.
    pub fn active(&self) -> bool {
        self.active
    }

    /// Acquire was asked for but failed: worth retrying later.
    pub fn needs_retry(&self) -> bool {
        self.wanted && !self.active
    }

    pub fn apply(&mut self, action: Action) {
        self.wanted = action == Action::Acquire;
        match action {
            Action::Acquire if !self.active => match self.backend.acquire() {
                Ok(()) => {
                    self.active = true;
                    tracing::info!(backend = self.backend.name(), "keeping the screen awake");
                }
                Err(e) => {
                    if !std::mem::replace(&mut self.acquire_failed, true) {
                        tracing::warn!(
                            backend = self.backend.name(),
                            error = %e,
                            "cannot keep the screen awake while watching"
                        );
                    }
                }
            },
            Action::Release if self.active => {
                self.active = false;
                // Before `release`: a backend may name what it holds.
                let name = self.backend.name();
                match self.backend.release() {
                    Ok(()) => tracing::info!(backend = name, "screen may sleep again"),
                    Err(e) => {
                        if !std::mem::replace(&mut self.release_failed, true) {
                            tracing::warn!(
                                backend = name,
                                error = %e,
                                "cannot release the keep-awake request"
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl<B: Backend> Drop for Holder<B> {
    fn drop(&mut self) {
        self.apply(Action::Release);
    }
}

/// Running keep-awake machinery; dropping it releases the inhibitor and
/// stops its thread.
pub struct KeepAwake {
    task: tokio::task::JoinHandle<()>,
    /// To the backend thread; `None` = release and stop.
    tx: std_mpsc::Sender<Option<Action>>,
    thread: Option<JoinHandle<()>>,
}

/// Start keeping the screen awake whenever `watching` (remote video on
/// screen, see [`crate::media::FrameStore::remote_shown`]) and `enabled`
/// (the setting) are both true. Needs a Tokio runtime.
pub fn spawn(watching: watch::Receiver<bool>, enabled: watch::Receiver<bool>) -> KeepAwake {
    let (tx, rx) = std_mpsc::channel::<Option<Action>>();
    let thread = std::thread::Builder::new()
        .name("mvid-keep-awake".into())
        .spawn(move || run(rx, Holder::new(platform::backend()), RETRY_DELAY))
        .map_err(|e| tracing::warn!(error = %e, "keep-awake thread not started"))
        .ok();
    let task = tokio::spawn(drive(watching, enabled, tx.clone(), RELEASE_DELAY));
    KeepAwake { task, tx, thread }
}

/// The backend thread: apply actions until told to stop. Blocks until the
/// next change (no polling), except that a failed acquire is retried every
/// `retry` while it is still wanted.
fn run<B: Backend>(rx: std_mpsc::Receiver<Option<Action>>, mut holder: Holder<B>, retry: Duration) {
    loop {
        let next = if holder.needs_retry() {
            match rx.recv_timeout(retry) {
                Err(std_mpsc::RecvTimeoutError::Timeout) => Some(Action::Acquire),
                Ok(Some(a)) => Some(a),
                Ok(None) | Err(std_mpsc::RecvTimeoutError::Disconnected) => None,
            }
        } else {
            rx.recv().ok().flatten()
        };
        match next {
            Some(a) => holder.apply(a),
            // Quit (or every sender gone): `holder` releases on drop.
            None => return,
        }
    }
}

/// Feed input changes to a [`Controller`] and its actions to the backend
/// thread. Wakes only on input changes and for a pending release.
async fn drive(
    mut watching: watch::Receiver<bool>,
    mut enabled: watch::Receiver<bool>,
    tx: std_mpsc::Sender<Option<Action>>,
    delay: Duration,
) {
    let mut ctl = Controller::new(delay);
    let mut watching_open = true;
    let mut enabled_open = true;
    loop {
        // A closed video source means nothing is watched any more.
        let w = watching_open && *watching.borrow_and_update();
        let e = *enabled.borrow_and_update();
        let step = ctl.step(w, e, Instant::now());
        if let Some(a) = step.action
            && tx.send(Some(a)).is_err()
        {
            return;
        }
        if !watching_open && !ctl.held() {
            return;
        }
        let wait = async {
            match step.wake_at {
                Some(t) => tokio::time::sleep_until(t.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            r = watching.changed(), if watching_open => watching_open = r.is_ok(),
            r = enabled.changed(), if enabled_open => enabled_open = r.is_ok(),
            () = wait => {}
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self.tx.send(None);
        if let Some(t) = self.thread.take() {
            // Wait briefly for the release; never hang on exit if the OS
            // call is stuck (the OS drops it with the process anyway).
            let deadline = Instant::now() + Duration::from_secs(1);
            while !t.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

// ------------------------------------------------------------------ macOS

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;

    type CFStringRef = *const c_void;
    type IOPMAssertionID = u32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            level: u32,
            name: CFStringRef,
            id: *mut IOPMAssertionID,
        ) -> i32;
        fn IOPMAssertionRelease(id: IOPMAssertionID) -> i32;
    }

    /// An owned CFString.
    struct CfString(CFStringRef);

    impl CfString {
        fn new(s: &str) -> Option<Self> {
            // SAFETY: valid UTF-8 bytes of the given length, default allocator.
            let r = unsafe {
                CFStringCreateWithBytes(
                    std::ptr::null(),
                    s.as_ptr(),
                    s.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                    0,
                )
            };
            (!r.is_null()).then_some(Self(r))
        }
    }

    impl Drop for CfString {
        fn drop(&mut self) {
            // SAFETY: created by us, released once.
            unsafe { CFRelease(self.0) }
        }
    }

    /// `PreventUserIdleDisplaySleep` power assertion.
    pub struct IoPm {
        id: Option<IOPMAssertionID>,
    }

    impl super::Backend for IoPm {
        fn name(&self) -> &'static str {
            "IOPMAssertion"
        }

        fn acquire(&mut self) -> Result<(), String> {
            if self.id.is_some() {
                return Ok(());
            }
            let kind = CfString::new("PreventUserIdleDisplaySleep").ok_or("CFString failed")?;
            let name = CfString::new(super::REASON).ok_or("CFString failed")?;
            let mut id: IOPMAssertionID = 0;
            // SAFETY: valid CFStrings for the call's duration, valid out pointer.
            let r = unsafe {
                IOPMAssertionCreateWithName(kind.0, K_IOPM_ASSERTION_LEVEL_ON, name.0, &mut id)
            };
            if r != 0 {
                return Err(format!("IOPMAssertionCreateWithName returned {r:#x}"));
            }
            self.id = Some(id);
            Ok(())
        }

        fn release(&mut self) -> Result<(), String> {
            let Some(id) = self.id.take() else {
                return Ok(());
            };
            // SAFETY: an assertion id we created and have not released.
            let r = unsafe { IOPMAssertionRelease(id) };
            if r != 0 {
                return Err(format!("IOPMAssertionRelease returned {r:#x}"));
            }
            Ok(())
        }
    }

    pub fn backend() -> IoPm {
        IoPm { id: None }
    }
}

// ---------------------------------------------------------------- Windows

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::c_void;

    type Handle = *mut c_void;

    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;
    const POWER_REQUEST_CONTEXT_SIMPLE_STRING: u32 = 0x1;
    /// `POWER_REQUEST_TYPE` values.
    const POWER_REQUEST_DISPLAY_REQUIRED: i32 = 0;
    const POWER_REQUEST_SYSTEM_REQUIRED: i32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Detailed {
        localized_reason_module: *mut c_void,
        localized_reason_id: u32,
        reason_string_count: u32,
        reason_strings: *mut *mut u16,
    }

    #[repr(C)]
    union Reason {
        detailed: Detailed,
        simple_reason_string: *mut u16,
    }

    /// `REASON_CONTEXT`.
    #[repr(C)]
    struct ReasonContext {
        version: u32,
        flags: u32,
        reason: Reason,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PowerCreateRequest(context: *const ReasonContext) -> Handle;
        fn PowerSetRequest(request: Handle, request_type: i32) -> i32;
        fn PowerClearRequest(request: Handle, request_type: i32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetLastError() -> u32;
    }

    /// A power request with display and system required set.
    pub struct PowerRequest {
        handle: Option<Handle>,
        /// UTF-16 reason, kept alive as long as the request.
        reason: Vec<u16>,
    }

    // SAFETY: a power request handle is a kernel handle, usable from any thread.
    unsafe impl Send for PowerRequest {}

    impl super::Backend for PowerRequest {
        fn name(&self) -> &'static str {
            "PowerRequest"
        }

        fn acquire(&mut self) -> Result<(), String> {
            if self.handle.is_some() {
                return Ok(());
            }
            let ctx = ReasonContext {
                version: POWER_REQUEST_CONTEXT_VERSION,
                flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                reason: Reason {
                    simple_reason_string: self.reason.as_mut_ptr(),
                },
            };
            // SAFETY: valid REASON_CONTEXT with a NUL-terminated wide string.
            let h = unsafe { PowerCreateRequest(&ctx) };
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                // SAFETY: plain FFI call.
                return Err(format!("PowerCreateRequest failed ({})", unsafe {
                    GetLastError()
                }));
            }
            // SAFETY: `h` is a valid power request handle.
            let ok = unsafe {
                PowerSetRequest(h, POWER_REQUEST_DISPLAY_REQUIRED) != 0
                    && PowerSetRequest(h, POWER_REQUEST_SYSTEM_REQUIRED) != 0
            };
            if !ok {
                // SAFETY: as above; the handle is closed exactly once.
                let err = unsafe { GetLastError() };
                unsafe {
                    PowerClearRequest(h, POWER_REQUEST_DISPLAY_REQUIRED);
                    CloseHandle(h);
                }
                return Err(format!("PowerSetRequest failed ({err})"));
            }
            self.handle = Some(h);
            Ok(())
        }

        fn release(&mut self) -> Result<(), String> {
            let Some(h) = self.handle.take() else {
                return Ok(());
            };
            // SAFETY: our handle; closed exactly once.
            unsafe {
                PowerClearRequest(h, POWER_REQUEST_DISPLAY_REQUIRED);
                PowerClearRequest(h, POWER_REQUEST_SYSTEM_REQUIRED);
                if CloseHandle(h) == 0 {
                    return Err(format!("CloseHandle failed ({})", GetLastError()));
                }
            }
            Ok(())
        }
    }

    pub fn backend() -> PowerRequest {
        PowerRequest {
            handle: None,
            reason: super::REASON.encode_utf16().chain([0]).collect(),
        }
    }
}

// ------------------------------------------------------ Linux / other unix

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use std::collections::HashMap;

    use zbus::blocking::Connection;
    use zbus::zvariant::{OwnedObjectPath, Value};

    const APP: &str = "mvid";

    enum Held {
        /// `org.freedesktop.ScreenSaver` cookie.
        ScreenSaver(u32),
        /// XDG desktop portal request handle.
        Portal(OwnedObjectPath),
    }

    /// `org.freedesktop.ScreenSaver.Inhibit`, else the portal's `Inhibit`.
    /// The session bus connection stays open while inhibited: the screen
    /// saver drops an inhibition when its client disconnects.
    pub struct DbusInhibit {
        conn: Option<Connection>,
        held: Option<Held>,
    }

    impl DbusInhibit {
        fn conn(&mut self) -> Result<&Connection, String> {
            if self.conn.is_none() {
                let c = Connection::session().map_err(|e| format!("session bus: {e}"))?;
                self.conn = Some(c);
            }
            Ok(self.conn.as_ref().expect("just set"))
        }

        fn screensaver(c: &Connection) -> zbus::Result<u32> {
            c.call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "Inhibit",
                &(APP, super::REASON),
            )?
            .body()
            .deserialize::<u32>()
        }

        fn portal(c: &Connection) -> zbus::Result<OwnedObjectPath> {
            let mut options: HashMap<&str, Value<'_>> = HashMap::new();
            options.insert("reason", Value::from(super::REASON));
            // Flags: 8 = inhibit idle (screensaver, lock, display sleep).
            c.call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Inhibit"),
                "Inhibit",
                &("", 8u32, options),
            )?
            .body()
            .deserialize::<OwnedObjectPath>()
        }
    }

    impl super::Backend for DbusInhibit {
        fn name(&self) -> &'static str {
            match self.held {
                Some(Held::Portal(_)) => "XDG portal Inhibit",
                _ => "org.freedesktop.ScreenSaver",
            }
        }

        fn acquire(&mut self) -> Result<(), String> {
            if self.held.is_some() {
                return Ok(());
            }
            let c = self.conn()?;
            let held = match Self::screensaver(c) {
                Ok(cookie) => Held::ScreenSaver(cookie),
                Err(e1) => match Self::portal(c) {
                    Ok(handle) => Held::Portal(handle),
                    Err(e2) => {
                        // Maybe the bus went away: reconnect next time.
                        self.conn = None;
                        return Err(format!("ScreenSaver.Inhibit: {e1}; portal Inhibit: {e2}"));
                    }
                },
            };
            self.held = Some(held);
            Ok(())
        }

        fn release(&mut self) -> Result<(), String> {
            let Some(held) = self.held.take() else {
                return Ok(());
            };
            let Some(c) = &self.conn else {
                return Ok(());
            };
            let r = match &held {
                Held::ScreenSaver(cookie) => c.call_method(
                    Some("org.freedesktop.ScreenSaver"),
                    "/org/freedesktop/ScreenSaver",
                    Some("org.freedesktop.ScreenSaver"),
                    "UnInhibit",
                    &(*cookie,),
                ),
                Held::Portal(handle) => c.call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    handle.as_ref(),
                    Some("org.freedesktop.portal.Request"),
                    "Close",
                    &(),
                ),
            };
            if let Err(e) = r {
                // Dropping the connection ends the inhibition anyway.
                self.conn = None;
                return Err(e.to_string());
            }
            Ok(())
        }
    }

    pub fn backend() -> DbusInhibit {
        DbusInhibit {
            conn: None,
            held: None,
        }
    }
}

// ------------------------------------------------------------------ other

#[cfg(not(any(unix, target_os = "windows")))]
mod platform {
    /// No known mechanism on this platform.
    pub struct Unsupported;

    impl super::Backend for Unsupported {
        fn name(&self) -> &'static str {
            "none"
        }

        fn acquire(&mut self) -> Result<(), String> {
            Err("not supported on this platform".into())
        }

        fn release(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    pub fn backend() -> Unsupported {
        Unsupported
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const D: Duration = Duration::from_secs(5);

    #[test]
    fn acquires_at_once_and_releases_after_the_delay() {
        let t0 = Instant::now();
        let mut c = Controller::new(D);
        assert_eq!(c.step(false, true, t0), Step::default());
        let s = c.step(true, true, t0);
        assert_eq!(s.action, Some(Action::Acquire));
        assert_eq!(s.wake_at, None);
        // Still watching: nothing new.
        assert_eq!(c.step(true, true, t0 + D), Step::default());
        // Stopped: release is scheduled, not done.
        let t1 = t0 + Duration::from_secs(10);
        let s = c.step(false, true, t1);
        assert_eq!(s.action, None);
        assert_eq!(s.wake_at, Some(t1 + D));
        // An earlier wake-up (other input change) keeps the same deadline.
        let s = c.step(false, true, t1 + Duration::from_secs(2));
        assert_eq!(s.wake_at, Some(t1 + D));
        let s = c.step(false, true, t1 + D);
        assert_eq!(s.action, Some(Action::Release));
        assert!(!c.held());
        assert_eq!(c.step(false, true, t1 + D * 2), Step::default());
    }

    #[test]
    fn brief_gaps_do_not_flap() {
        let t0 = Instant::now();
        let mut c = Controller::new(D);
        assert_eq!(c.step(true, true, t0).action, Some(Action::Acquire));
        assert!(c.step(false, true, t0).wake_at.is_some());
        // Back within the delay: kept, no new acquire, no pending release.
        assert_eq!(c.step(true, true, t0 + D / 2), Step::default());
        assert!(c.held());
        // A later gap starts a fresh delay.
        let t1 = t0 + D * 3;
        assert_eq!(c.step(false, true, t1).wake_at, Some(t1 + D));
    }

    #[test]
    fn setting_off_releases_at_once_and_blocks_acquire() {
        let t0 = Instant::now();
        let mut c = Controller::new(D);
        assert_eq!(c.step(true, false, t0), Step::default());
        assert_eq!(c.step(true, true, t0).action, Some(Action::Acquire));
        let s = c.step(true, false, t0);
        assert_eq!(s.action, Some(Action::Release));
        assert_eq!(s.wake_at, None);
        assert_eq!(c.step(true, true, t0).action, Some(Action::Acquire));
        assert_eq!(c.release_now(), Some(Action::Release));
        assert_eq!(c.release_now(), None);
    }

    #[derive(Clone, Default)]
    struct Fake {
        calls: Arc<Mutex<Vec<&'static str>>>,
        fail_acquire: bool,
    }

    impl Backend for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn acquire(&mut self) -> Result<(), String> {
            self.calls.lock().unwrap().push("acquire");
            if self.fail_acquire {
                Err("nope".into())
            } else {
                Ok(())
            }
        }
        fn release(&mut self) -> Result<(), String> {
            self.calls.lock().unwrap().push("release");
            Ok(())
        }
    }

    #[test]
    fn holder_applies_once_and_releases_on_drop() {
        let fake = Fake::default();
        let calls = fake.calls.clone();
        let mut h = Holder::new(fake);
        h.apply(Action::Release); // not held: nothing
        h.apply(Action::Acquire);
        h.apply(Action::Acquire); // already held
        assert!(h.active());
        h.apply(Action::Release);
        h.apply(Action::Acquire);
        drop(h);
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["acquire", "release", "acquire", "release"]
        );
    }

    #[test]
    fn failed_acquire_is_not_fatal_and_never_released() {
        let fake = Fake {
            fail_acquire: true,
            ..Default::default()
        };
        let calls = fake.calls.clone();
        let mut h = Holder::new(fake);
        h.apply(Action::Acquire);
        assert!(!h.active());
        h.apply(Action::Release);
        h.apply(Action::Acquire);
        drop(h);
        assert_eq!(*calls.lock().unwrap(), vec!["acquire", "acquire"]);
    }

    /// Fails the first `fail_first` acquires.
    struct Flaky {
        calls: Arc<Mutex<Vec<&'static str>>>,
        fail_first: usize,
        name: &'static str,
    }

    impl Backend for Flaky {
        fn name(&self) -> &'static str {
            self.name
        }
        fn acquire(&mut self) -> Result<(), String> {
            self.calls.lock().unwrap().push("acquire");
            if self.fail_first > 0 {
                self.fail_first -= 1;
                return Err("not yet".into());
            }
            self.name = "held";
            Ok(())
        }
        fn release(&mut self) -> Result<(), String> {
            self.calls.lock().unwrap().push(self.name);
            self.name = "idle";
            Ok(())
        }
    }

    #[test]
    fn failed_acquire_is_retried_while_wanted() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let holder = Holder::new(Flaky {
            calls: calls.clone(),
            fail_first: 2,
            name: "idle",
        });
        assert!(!holder.needs_retry());
        let (tx, rx) = std_mpsc::channel();
        let t = std::thread::spawn(move || run(rx, holder, Duration::from_millis(20)));
        tx.send(Some(Action::Acquire)).unwrap();
        // Two failures, then held: no more retries (slow CI runners stretch
        // the sleeps, so wait for the third attempt instead of a fixed time).
        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.lock().unwrap().len() < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(*calls.lock().unwrap(), vec!["acquire"; 3]);
        tx.send(None).unwrap();
        t.join().unwrap();
        // Released on stop, by the backend that held it.
        assert_eq!(calls.lock().unwrap().last(), Some(&"held"));
    }

    #[test]
    fn no_retry_once_released() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut h = Holder::new(Flaky {
            calls: calls.clone(),
            fail_first: usize::MAX,
            name: "idle",
        });
        h.apply(Action::Acquire);
        assert!(h.needs_retry());
        h.apply(Action::Release);
        assert!(!h.needs_retry());
        drop(h);
        assert_eq!(*calls.lock().unwrap(), vec!["acquire"]);
    }

    #[tokio::test]
    async fn driver_follows_inputs_with_the_delay() {
        let delay = Duration::from_millis(150);
        let (w_tx, w_rx) = watch::channel(false);
        let (e_tx, e_rx) = watch::channel(true);
        let (tx, rx) = std_mpsc::channel();
        let task = tokio::spawn(drive(w_rx, e_rx, tx, delay));
        let settle = || tokio::time::sleep(Duration::from_millis(30));
        settle().await;
        assert!(rx.try_recv().is_err());
        w_tx.send_replace(true);
        settle().await;
        assert_eq!(rx.try_recv(), Ok(Some(Action::Acquire)));
        w_tx.send_replace(false);
        settle().await;
        assert!(rx.try_recv().is_err(), "released before the delay");
        tokio::time::sleep(delay).await;
        assert_eq!(rx.try_recv(), Ok(Some(Action::Release)));
        w_tx.send_replace(true);
        settle().await;
        assert_eq!(rx.try_recv(), Ok(Some(Action::Acquire)));
        e_tx.send_replace(false);
        settle().await;
        assert_eq!(rx.try_recv(), Ok(Some(Action::Release)));
        // The video source going away releases (after the delay) and ends.
        e_tx.send_replace(true);
        settle().await;
        assert_eq!(rx.try_recv(), Ok(Some(Action::Acquire)));
        drop(w_tx);
        tokio::time::sleep(delay + Duration::from_millis(50)).await;
        assert_eq!(rx.try_recv(), Ok(Some(Action::Release)));
        assert!(task.is_finished());
    }
}
