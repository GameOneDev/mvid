//! macOS: receive `mvid://` URLs.
//!
//! LaunchServices does not put URLs in argv: `open "mvid://…"`, a clicked
//! chat-log link and `open -a mvid.app "mvid://…"` deliver them as a
//! `kInternetEventClass`/`kAEGetURL` Apple Event, to a running instance as
//! well as to one it starts. We install a handler for that event and hand
//! each URL to the controller (same path as a forwarded second launch).
//!
//! The handler is (re)installed when `NSApplicationWillFinishLaunching` is
//! posted, which is where AppKit expects custom handlers so that they replace
//! its defaults and still see the URL that launched the app. We cannot set
//! an application delegate (winit/eframe owns application start-up), but a
//! notification observer needs none.

use std::panic::AssertUnwindSafe;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSNotification, NSNotificationCenter, NSString,
};
use tokio::sync::mpsc;

/// `'GURL'`: both `kInternetEventClass` and `kAEGetURL`.
const K_GURL: u32 = u32::from_be_bytes(*b"GURL");
/// `'----'`: `keyDirectObject`.
const KEY_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

pub struct Ivars {
    tx: mpsc::UnboundedSender<String>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct UrlEventHandler;

    impl UrlEventHandler {
        #[unsafe(method(handleGetURLEvent:withReplyEvent:))]
        fn handle_get_url(
            &self,
            event: Option<&NSAppleEventDescriptor>,
            _reply: Option<&NSAppleEventDescriptor>,
        ) {
            // Never unwind into AppKit.
            let r = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let Some(event) = event else { return };
                // SAFETY: paramDescriptorForKeyword: takes an AEKeyword
                // (FourCharCode, u32) and returns a descriptor or nil.
                let desc: Option<Retained<NSAppleEventDescriptor>> =
                    unsafe { msg_send![event, paramDescriptorForKeyword: KEY_DIRECT_OBJECT] };
                if let Some(url) = desc.and_then(|d| d.stringValue()) {
                    let url = url.to_string();
                    tracing::info!("received URL from macOS");
                    let _ = self.ivars().tx.send(url);
                }
            }));
            if r.is_err() {
                tracing::error!("panic in URL event handler");
            }
        }

        #[unsafe(method(applicationWillFinishLaunching:))]
        fn will_finish_launching(&self, _note: Option<&NSNotification>) {
            self.register();
        }
    }
);

impl UrlEventHandler {
    fn new(mtm: MainThreadMarker, tx: mpsc::UnboundedSender<String>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars { tx });
        // SAFETY: plain NSObject init.
        unsafe { msg_send![super(this), init] }
    }

    fn register(&self) {
        let mgr = NSAppleEventManager::sharedAppleEventManager();
        let obj: &AnyObject = self.as_ref();
        // SAFETY: the selector exists on `self` with the signature AppKit
        // calls (two NSAppleEventDescriptor objects); event class and id are
        // FourCharCodes (u32). `self` is kept alive forever (see `install`).
        unsafe {
            let _: () = msg_send![
                &*mgr,
                setEventHandler: obj,
                andSelector: sel!(handleGetURLEvent:withReplyEvent:),
                forEventClass: K_GURL,
                andEventID: K_GURL
            ];
        }
    }
}

/// Install the URL handler. Call on the main thread before the event loop
/// starts. URLs (unvalidated) are sent to `tx`. Returns the handler object
/// (kept alive for the life of the process).
pub fn install(mtm: MainThreadMarker, tx: mpsc::UnboundedSender<String>) -> &'static AnyObject {
    let handler = UrlEventHandler::new(mtm, tx);
    // Covers the case where AppKit is already running.
    handler.register();
    let center = NSNotificationCenter::defaultCenter();
    let name = NSString::from_str("NSApplicationWillFinishLaunchingNotification");
    let obj: &AnyObject = handler.as_ref();
    // SAFETY: the selector exists on the observer and takes one
    // NSNotification; the observer lives forever.
    unsafe {
        center.addObserver_selector_name_object(
            obj,
            sel!(applicationWillFinishLaunching:),
            Some(&name),
            None,
        );
    }
    // The Apple Event manager and the notification center do not retain
    // their targets: keep the handler alive for the life of the process.
    let leaked: &'static UrlEventHandler = Box::leak(Box::new(handler));
    leaked.as_ref()
}
