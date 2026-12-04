//! The controller's questions as Swimble prompts (`swimble.prompts`):
//!
//! * **Direct connections (P2P consent)**: "Connect this time" / "Always
//!   allow" / "Cancel" (and "Stop sharing" while sharing), as the companion
//!   app's dialog, naming who is involved and who learns the IP address.
//! * **Video bridge trust (TOFU)**: "Trust" / "Not now".
//! * **Relaying**, asked once the first time a stream is watched directly.
//!
//! Swimble shows at most one prompt per plugin and a few per minute, so one
//! is shown at a time, in the companion app's order (watch requests from
//! others first: they expire). A prompt the controller no longer asks
//! (answered elsewhere, expired) is cancelled. A refused `show` (rate limit,
//! busy) is retried by [`Prompts::sync`] on the next view model or tick.
//! Dismissing a sheet counts as the cautious answer (Cancel / Not now / No).

use mvid_app::core::{P2pAnswer, P2pPrompt, UiCommand, ViewModel};
use mvid_app::p2p::WatchState;
use mvid_app::trust::TofuPrompt;
use mvid_proto::StreamKind;
use serde_json::{Value, json};

use crate::host::HostError;

/// The prompt calls the engine needs (the host, or a test double).
pub trait PromptHost {
    fn show(&self, json: &str) -> Result<u64, HostError>;
    fn cancel(&self, request: u64) -> Result<(), HostError>;
}

impl PromptHost for crate::host::HostApi {
    fn show(&self, json: &str) -> Result<u64, HostError> {
        self.prompt_show(json)
    }
    fn cancel(&self, request: u64) -> Result<(), HostError> {
        self.prompt_cancel(request)
    }
}

/// What a prompt asks.
#[derive(Clone, Debug, PartialEq)]
pub enum Question {
    P2p(P2pPrompt),
    Tofu(TofuPrompt),
    Relay,
}

impl Question {
    /// Same question (a P2P prompt that gained a reason is still the same:
    /// its answer covers everything).
    fn same(&self, other: &Question) -> bool {
        match (self, other) {
            (Question::P2p(_), Question::P2p(_)) | (Question::Relay, Question::Relay) => true,
            (Question::Tofu(a), Question::Tofu(b)) => a == b,
            _ => false,
        }
    }
}

struct Shown {
    request: u64,
    question: Question,
    /// We cancelled it; ignore its result.
    cancelled: bool,
}

/// The one prompt on screen, if any.
#[derive(Default)]
pub struct Prompts {
    shown: Option<Shown>,
    /// Answered, but the controller may not have caught up yet: not asked
    /// again while it is still in the view model.
    answered: Option<Question>,
    /// The last refusal, for the log (once per kind of refusal).
    last_error: Option<HostError>,
}

/// Whether to ask about relaying (the companion app's rule).
fn should_ask_relay(vm: &ViewModel) -> bool {
    !vm.config.p2p_relay_asked
        && vm.watches.iter().any(|(key, state)| {
            matches!(state, WatchState::Connected) && !vm.sfu_watching.contains(key)
        })
}

/// What the controller asks now, most urgent first.
pub fn wanted(vm: &ViewModel) -> Option<Question> {
    let p2p_first = vm
        .p2p_prompt
        .as_ref()
        .is_some_and(|p| !p.viewers.is_empty());
    match (&vm.tofu, &vm.p2p_prompt) {
        (_, Some(p)) if p2p_first => Some(Question::P2p(p.clone())),
        (Some(t), _) => Some(Question::Tofu(t.clone())),
        (None, Some(p)) => Some(Question::P2p(p.clone())),
        (None, None) => should_ask_relay(vm).then_some(Question::Relay),
    }
}

fn kind(k: StreamKind) -> &'static str {
    k.as_str()
}

/// The sheet for `q`.
pub fn prompt_json(vm: &ViewModel, q: &Question) -> Value {
    match q {
        Question::P2p(p) => {
            let mut lines = Vec::new();
            for (s, k) in &p.watch {
                lines.push(format!(
                    "To watch {}'s {}, mvid has to connect directly to their computer.",
                    vm.user_name(*s),
                    kind(*k)
                ));
            }
            for (s, k) in &p.viewers {
                lines.push(format!(
                    "{} wants to watch your {}. They would connect directly to your computer.",
                    vm.user_name(*s),
                    kind(*k)
                ));
            }
            if p.sharing && p.viewers.is_empty() {
                lines.push(
                    "You are sharing without a video bridge: people who watch connect \
                     directly to your computer."
                        .into(),
                );
            }
            lines.push(
                "A direct connection shows the other person your IP address (roughly where \
                 you are and which provider you use)."
                    .into(),
            );
            let cap = vm.config.relay_capacity();
            if cap > 0 {
                lines.push(format!(
                    "While you watch directly, mvid may pass the stream on to up to {cap} \
                     others in this channel; they see your IP address too."
                ));
            }
            if !p.ice_hosts.is_empty() {
                lines.push(format!(
                    "To find a way through, mvid also contacts {}, which sees your public IP \
                     address too.",
                    p.ice_hosts.join(", ")
                ));
            }
            lines.push(
                "\"Connect this time\" allows direct connections on this server until Swimble \
                 quits; \"Always allow\" remembers it for every server."
                    .into(),
            );
            let mut buttons = vec![
                json!({"id":"once","label":"Connect this time","role":"default"}),
                json!({"id":"always","label":"Always allow"}),
                json!({"id":"cancel","label":"Cancel","role":"cancel"}),
            ];
            if (vm.sharing_screen || vm.sharing_camera) && (p.sharing || !p.viewers.is_empty()) {
                buttons.push(json!({"id":"stop","label":"Stop sharing","role":"destructive"}));
            }
            json!({"title":"Connect directly?","message":lines.join("\n\n"),"buttons":buttons})
        }
        Question::Tofu(t) => json!({
            "title": "Video bridge found",
            "message": format!(
                "Mumble user \"{}\" announced video bridge {} ({}). Trust it for this \
                 server?\n\nAnyone on the server can announce a bridge; only trust it if \
                 you know this user runs the server's bridge. Video then goes through this \
                 server's bridge instead of direct connections.\n\n{}",
                t.from_name,
                mvid_app::core::short_hash(&t.bridge_hash),
                t.url,
                t.bridge_hash
            ),
            "buttons": [
                {"id":"trust","label":"Trust","role":"default"},
                {"id":"not_now","label":"Not now","role":"cancel"}
            ]
        }),
        Question::Relay => json!({
            "title": "Help others watch this stream?",
            "message": "When the person sharing has no free places for direct viewers, mvid \
                can pass the stream you watch on to others in this channel. They then see \
                your IP address, and it uses some of your upload. You can change this later \
                in Settings › Plugins › mvid.",
            "buttons": [
                {"id":"yes","label":"Yes, help","role":"default"},
                {"id":"no","label":"No","role":"cancel"}
            ]
        }),
    }
}

/// The commands for an answer to `q`: the button's id, or `None` when the
/// sheet was dismissed.
pub fn answer(vm: &ViewModel, q: &Question, button: Option<&str>) -> Vec<UiCommand> {
    match q {
        Question::P2p(_) => match button {
            Some("once") => vec![UiCommand::AnswerP2p(P2pAnswer::Once)],
            Some("always") => vec![UiCommand::AnswerP2p(P2pAnswer::Always)],
            Some("stop") => vec![
                UiCommand::Stop(StreamKind::Screen),
                UiCommand::Stop(StreamKind::Camera),
                UiCommand::AnswerP2p(P2pAnswer::Cancel),
            ],
            _ => vec![UiCommand::AnswerP2p(P2pAnswer::Cancel)],
        },
        Question::Tofu(t) => vec![UiCommand::AnswerTofu {
            prompt: t.clone(),
            trust: button == Some("trust"),
        }],
        Question::Relay => vec![UiCommand::SetRelay {
            enabled: button == Some("yes"),
            capacity: vm.config.p2p_relay_capacity,
        }],
    }
}

impl Prompts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Show, keep or cancel the prompt for `vm`.
    pub fn sync(&mut self, host: &dyn PromptHost, vm: &ViewModel) {
        let want = wanted(vm);
        if let Some(a) = &self.answered
            && !want.as_ref().is_some_and(|w| w.same(a))
        {
            self.answered = None;
        }
        if let Some(s) = &mut self.shown {
            let still = want.as_ref().is_some_and(|w| w.same(&s.question));
            if !still && !s.cancelled {
                s.cancelled = true;
                if let Err(e) = host.cancel(s.request) {
                    tracing::debug!(error = %e, "prompt cancel");
                    self.shown = None;
                }
            }
            return;
        }
        let Some(q) = want else { return };
        if self.answered.as_ref().is_some_and(|a| a.same(&q)) {
            return;
        }
        match host.show(&prompt_json(vm, &q).to_string()) {
            Ok(request) => {
                self.last_error = None;
                self.shown = Some(Shown {
                    request,
                    question: q,
                    cancelled: false,
                });
            }
            Err(e) => {
                if self.last_error != Some(e) {
                    tracing::warn!(error = %e, "could not show a prompt (retrying)");
                }
                self.last_error = Some(e);
            }
        }
    }

    /// `SWIMBLE_EV_PROMPT_RESULT` (`json`: `{"button","fields"}` or
    /// `{"cancelled":true}`): the commands to send.
    pub fn on_result(&mut self, vm: &ViewModel, request: u64, json: &str) -> Vec<UiCommand> {
        let Some(s) = self.shown.take_if(|s| s.request == request) else {
            return Vec::new();
        };
        if s.cancelled {
            return Vec::new();
        }
        let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        let button = v.get("button").and_then(Value::as_str);
        self.answered = Some(s.question.clone());
        answer(vm, &s.question, button)
    }

    /// The request of the prompt on screen (engine stop cancels it).
    pub fn take_shown(&mut self) -> Option<u64> {
        self.shown.take().map(|s| s.request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Rec {
        calls: RefCell<Vec<String>>,
        limited: RefCell<bool>,
    }

    impl PromptHost for Rec {
        fn show(&self, json: &str) -> Result<u64, HostError> {
            if *self.limited.borrow() {
                return Err(HostError(crate::ffi::SWIMBLE_RATE_LIMITED));
            }
            let mut c = self.calls.borrow_mut();
            c.push(format!("show {json}"));
            Ok(c.len() as u64)
        }
        fn cancel(&self, request: u64) -> Result<(), HostError> {
            self.calls.borrow_mut().push(format!("cancel {request}"));
            Ok(())
        }
    }

    fn tofu() -> TofuPrompt {
        TofuPrompt {
            server_hash: "s".into(),
            bridge_hash: "ab".repeat(20),
            url: "https://bridge.example".into(),
            from_name: "admin".into(),
        }
    }

    #[test]
    fn tofu_prompt_answer_and_no_repeat() {
        let host = Rec::default();
        let mut p = Prompts::new();
        let mut vm = ViewModel {
            tofu: Some(tofu()),
            ..Default::default()
        };
        *host.limited.borrow_mut() = true;
        p.sync(&host, &vm);
        assert!(host.calls.borrow().is_empty(), "rate limited");
        *host.limited.borrow_mut() = false;
        p.sync(&host, &vm);
        assert!(host.calls.borrow()[0].contains("Video bridge found"));
        p.sync(&host, &vm);
        assert_eq!(host.calls.borrow().len(), 1, "one at a time");
        assert_eq!(
            p.on_result(&vm, 1, r#"{"button":"trust","fields":{}}"#),
            vec![UiCommand::AnswerTofu {
                prompt: tofu(),
                trust: true
            }]
        );
        // The controller has not caught up yet: not asked again.
        p.sync(&host, &vm);
        assert_eq!(host.calls.borrow().len(), 1);
        vm.tofu = None;
        p.sync(&host, &vm);
        assert_eq!(host.calls.borrow().len(), 1);
    }

    #[test]
    fn p2p_prompt_cancelled_when_withdrawn_and_dismiss_is_cancel() {
        let host = Rec::default();
        let mut p = Prompts::new();
        let mut vm = ViewModel {
            p2p_prompt: Some(P2pPrompt {
                watch: vec![(17, StreamKind::Screen)],
                ..Default::default()
            }),
            ..Default::default()
        };
        p.sync(&host, &vm);
        assert!(host.calls.borrow()[0].contains("Connect directly?"));
        assert!(host.calls.borrow()[0].contains("#17's screen"));
        vm.p2p_prompt = None;
        p.sync(&host, &vm);
        assert_eq!(host.calls.borrow()[1], "cancel 1");
        assert!(p.on_result(&vm, 1, r#"{"cancelled":true}"#).is_empty());

        vm.p2p_prompt = Some(P2pPrompt {
            sharing: true,
            ..Default::default()
        });
        p.sync(&host, &vm);
        assert_eq!(
            p.on_result(&vm, 3, r#"{"cancelled":true}"#),
            vec![UiCommand::AnswerP2p(P2pAnswer::Cancel)]
        );
    }
}
