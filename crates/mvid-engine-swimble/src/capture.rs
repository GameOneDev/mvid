//! Swimble's "mvid: sharing [Stop]" chip while mvid captures on its own.
//!
//! Capture v1 is mvid's own code running inside Swimble (libwebrtc's
//! ScreenCaptureKit picker, nokhwa for cameras, the Core Audio process tap),
//! so Swimble does not know about it; `swimble.capture`'s
//! `declare_capture_active` shows the chip anyway: `screen` while the screen
//! is shared, `audio` while its computer audio is, `camera` for the camera.
//! The chip's [Stop] arrives as `SWIMBLE_EV_CAPTURE_ENDED` with id 0 and
//! `{"reason","id"}` for each declared activity.
//!
//! The excluded process for computer audio is Swimble itself: the plugin
//! worker runs inside Swimble, so the PID its `Welcome` reports (the one the
//! controller leaves out of whole-system audio) is Swimble's, and the
//! engine's own process is the same one.

use mvid_app::core::{UiCommand, ViewModel};
use mvid_proto::StreamKind;
use serde_json::{Value, json};

use crate::host::HostError;

pub trait ChipHost {
    fn declare(&self, json: &str, active: bool) -> Result<(), HostError>;
}

impl ChipHost for crate::host::HostApi {
    fn declare(&self, json: &str, active: bool) -> Result<(), HostError> {
        self.declare_capture_active(json, active)
    }
}

/// (id, kind, label) of each activity.
const ACTIVITIES: [(&str, &str, &str); 3] = [
    ("screen", "screen", "Screen"),
    ("screen_audio", "audio", "Computer audio"),
    ("camera", "camera", "Camera"),
];

#[derive(Default)]
pub struct CaptureChip {
    declared: [bool; 3],
}

fn active(vm: &ViewModel) -> [bool; 3] {
    [
        vm.sharing_screen,
        vm.sharing_screen && vm.screen_audio,
        vm.sharing_camera,
    ]
}

impl CaptureChip {
    pub fn new() -> Self {
        Self::default()
    }

    fn set(&mut self, host: &dyn ChipHost, i: usize, on: bool) {
        if self.declared[i] == on {
            return;
        }
        self.declared[i] = on;
        let (id, kind, label) = ACTIVITIES[i];
        let j = json!({"id": id, "kind": kind, "label": label}).to_string();
        if let Err(e) = host.declare(&j, on) {
            tracing::debug!(id, on, error = %e, "declare_capture_active");
        }
    }

    /// Declare what `vm` shares.
    pub fn sync(&mut self, host: &dyn ChipHost, vm: &ViewModel) {
        for (i, on) in active(vm).into_iter().enumerate() {
            self.set(host, i, on);
        }
    }

    /// Hide every chip (engine stop).
    pub fn clear(&mut self, host: &dyn ChipHost) {
        for i in 0..ACTIVITIES.len() {
            self.set(host, i, false);
        }
    }

    /// `SWIMBLE_EV_CAPTURE_ENDED` with id 0 (the chip's [Stop]).
    pub fn on_stop(&mut self, json: &str) -> Option<UiCommand> {
        let v: Value = serde_json::from_str(json).ok()?;
        let i = ACTIVITIES
            .iter()
            .position(|(id, _, _)| Some(*id) == v.get("id").and_then(Value::as_str))?;
        // The host has hidden the chip.
        self.declared[i] = false;
        Some(match i {
            2 => UiCommand::Stop(StreamKind::Camera),
            _ => UiCommand::Stop(StreamKind::Screen),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Rec(RefCell<Vec<(String, bool)>>);
    impl ChipHost for Rec {
        fn declare(&self, json: &str, active: bool) -> Result<(), HostError> {
            self.0.borrow_mut().push((json.to_owned(), active));
            Ok(())
        }
    }

    #[test]
    fn chips_follow_sharing_and_stop_maps_to_commands() {
        let host = Rec::default();
        let mut chip = CaptureChip::new();
        let mut vm = ViewModel {
            sharing_screen: true,
            screen_audio: true,
            ..Default::default()
        };
        chip.sync(&host, &vm);
        chip.sync(&host, &vm);
        {
            let calls = host.0.borrow();
            assert_eq!(calls.len(), 2);
            assert!(calls[0].0.contains("\"kind\":\"screen\"") && calls[0].1);
            assert!(calls[1].0.contains("\"kind\":\"audio\"") && calls[1].1);
        }
        assert_eq!(
            chip.on_stop(r#"{"reason":"user","id":"screen"}"#),
            Some(UiCommand::Stop(StreamKind::Screen))
        );
        vm.sharing_screen = false;
        chip.sync(&host, &vm);
        // "screen" was hidden by the host already; only audio is undeclared.
        assert_eq!(host.0.borrow().len(), 3);
        assert!(!host.0.borrow()[2].1);
        vm.sharing_camera = true;
        chip.sync(&host, &vm);
        chip.clear(&host);
        assert_eq!(host.0.borrow().len(), 5);
        assert_eq!(chip.on_stop("{}"), None);
    }
}
