//! Session-lock entry state. It only ever reports `Unlocked` for an
//! `authenticated` result of the attempt it started itself.

use crate::pam::Input;
use serde_json::{Value, json};
use zeroize::Zeroizing;

const ENTRY_LIMIT: usize = 4096;

// Full capacity up front: growing would free an unzeroized copy of the secret.
fn empty_entry() -> Zeroizing<String> {
    Zeroizing::new(String::with_capacity(ENTRY_LIMIT))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Key {
    Text(String),
    Backspace,
    Clear,
    Submit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Entry,
    Authenticating,
    Unlocked,
}

pub struct LockModel {
    session: String,
    entry: Zeroizing<String>,
    pending: Option<Zeroizing<String>>,
    attempt: Option<String>,
    prompt: Option<String>,
    requests: u64,
    pub phase: Phase,
    pub message: String,
}

impl LockModel {
    pub fn new(session: String) -> Self {
        Self {
            session,
            entry: empty_entry(),
            pending: None,
            attempt: None,
            prompt: None,
            requests: 0,
            phase: Phase::Entry,
            message: String::new(),
        }
    }

    /// Characters entered, for the masked display only.
    pub fn entered(&self) -> usize {
        self.entry.chars().count()
    }

    pub fn key(&mut self, key: Key) -> Option<Input> {
        if self.phase == Phase::Unlocked {
            return None;
        }
        match key {
            Key::Text(text) => {
                let text = Zeroizing::new(text);
                if !text.chars().any(char::is_control)
                    && self.entry.len() + text.len() <= ENTRY_LIMIT
                {
                    self.entry.push_str(&text);
                }
                None
            }
            Key::Backspace => {
                self.entry.pop();
                None
            }
            Key::Clear => {
                self.entry = empty_entry();
                None
            }
            Key::Submit => self.submit(),
        }
    }

    fn submit(&mut self) -> Option<Input> {
        // Until the attempt answers, a second request would only be refused as busy.
        if self.phase == Phase::Authenticating && self.prompt.is_none() {
            return None;
        }
        match (self.attempt.clone(), self.prompt.take()) {
            (Some(attempt), Some(prompt_id)) => Some(Input::Reply {
                session: self.session.clone(),
                attempt,
                prompt_id,
                value: self.take_entry().to_string(),
            }),
            (Some(_), None) => None,
            (None, _) if self.entry.is_empty() => None,
            (None, _) => {
                self.requests += 1;
                self.pending = Some(self.take_entry());
                self.phase = Phase::Authenticating;
                self.message = "Checking…".into();
                Some(Input::Authenticate {
                    session: self.session.clone(),
                    request_id: format!("lock-{}", self.requests),
                })
            }
        }
    }

    pub fn event(&mut self, event: &Value) -> Option<Input> {
        let field = |name: &str| event.get(name).and_then(Value::as_str);
        if field("session").is_some_and(|s| s != self.session) {
            return None;
        }
        match field("type") {
            Some("started") if field("request_id") == Some(&format!("lock-{}", self.requests)) => {
                self.attempt = field("attempt").map(str::to_owned);
                None
            }
            Some("prompt") if self.current(field("attempt")) => {
                let text = field("text").unwrap_or_default();
                if event.get("response_required") != Some(&Value::Bool(true)) {
                    self.message = text.chars().take(200).collect();
                    return None;
                }
                let prompt = field("prompt_id")?.to_owned();
                match self.pending.take() {
                    Some(secret) => Some(Input::Reply {
                        session: self.session.clone(),
                        attempt: self.attempt.clone()?,
                        prompt_id: prompt,
                        value: secret.to_string(),
                    }),
                    None => {
                        self.prompt = Some(prompt);
                        self.message = text.chars().take(200).collect();
                        None
                    }
                }
            }
            Some("result") if self.current(field("attempt")) => {
                self.attempt = None;
                self.prompt = None;
                self.pending = None;
                if field("status") == Some("authenticated") {
                    self.phase = Phase::Unlocked;
                    self.message.clear();
                } else {
                    self.phase = Phase::Entry;
                    self.message = match field("status") {
                        Some("denied") => "Wrong password".into(),
                        Some("account_denied") => "Account not permitted".into(),
                        Some("timeout") => "Timed out; try again".into(),
                        _ => "Authentication failed".into(),
                    };
                }
                None
            }
            Some("command_rejected")
                if self.phase == Phase::Authenticating && self.attempt.is_none() =>
            {
                self.pending = None;
                self.phase = Phase::Entry;
                self.message = "Authentication busy; try again".into();
                None
            }
            _ => None,
        }
    }

    fn take_entry(&mut self) -> Zeroizing<String> {
        std::mem::replace(&mut self.entry, empty_entry())
    }

    fn current(&self, attempt: Option<&str>) -> bool {
        attempt.is_some() && self.attempt.as_deref() == attempt
    }

    /// Scene nodes for one output of logical `width` x `height`.
    pub fn scene(&self, width: f32, height: f32, clock: &str) -> Vec<Value> {
        let lin = |c: [f32; 4]| [c[0].powf(2.2), c[1].powf(2.2), c[2].powf(2.2), c[3]];
        let bg = lin([0.07, 0.09, 0.07, 1.0]);
        let bark = lin([0.29, 0.19, 0.12, 1.0]);
        let ink = lin([0.93, 0.89, 0.80, 1.0]);
        let muted = lin([0.66, 0.62, 0.55, 1.0]);
        let (cx, cy) = (width / 2.0, height / 2.0);
        let field_w = 420.0f32.min(width - 40.0).max(80.0);
        let dots: String = "•".repeat(self.entered().min(32));
        let shown = match self.phase {
            Phase::Authenticating if self.prompt.is_none() => "Checking…".to_owned(),
            _ if dots.is_empty() => "Type your password".to_owned(),
            _ => dots,
        };
        vec![
            json!({"key":"bg","kind":"rect","order":0,"bounds":[0, 0, width, height],"color":bg}),
            json!({"key":"clock","kind":"text","order":1,"bounds":[cx - clock.chars().count() as f32 * 26.0, cy - 190.0, 600, 110],"text":clock,"font_size":84,"color":ink}),
            json!({"key":"field","kind":"rect","order":1,"bounds":[cx - field_w / 2.0, cy - 24.0, field_w, 48],"color":bark}),
            json!({"key":"entry","kind":"text","order":2,"bounds":[cx - field_w / 2.0 + 16.0, cy - 12.0, field_w - 32.0, 28],"text":shown,"font_size":18,"color":ink}),
            json!({"key":"message","kind":"text","order":1,"bounds":[cx - field_w / 2.0, cy + 40.0, field_w, 24],"text":self.message,"font_size":14,"color":muted}),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(model: &mut LockModel, text: &str) {
        assert!(model.key(Key::Text(text.into())).is_none());
    }
    fn started(model: &mut LockModel) {
        model.event(&json!({"type":"started","session":"s","attempt":"a1","request_id":"lock-1"}));
    }

    #[test]
    fn only_its_own_authenticated_attempt_unlocks() {
        let mut model = LockModel::new("s".into());
        model
            .event(&json!({"type":"result","session":"s","attempt":"a1","status":"authenticated"}));
        assert_eq!(
            model.phase,
            Phase::Entry,
            "a result before any attempt is ignored"
        );
        typed(&mut model, "hunter2");
        assert!(matches!(
            model.key(Key::Submit),
            Some(Input::Authenticate { .. })
        ));
        started(&mut model);
        model.event(
            &json!({"type":"result","session":"other","attempt":"a1","status":"authenticated"}),
        );
        model
            .event(&json!({"type":"result","session":"s","attempt":"a2","status":"authenticated"}));
        assert_eq!(
            model.phase,
            Phase::Authenticating,
            "foreign sessions and attempts are ignored"
        );
        model
            .event(&json!({"type":"result","session":"s","attempt":"a1","status":"authenticated"}));
        assert_eq!(model.phase, Phase::Unlocked);
    }

    #[test]
    fn the_typed_secret_answers_the_first_prompt_once() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "pw");
        model.key(Key::Submit);
        assert_eq!(model.entered(), 0, "submitting clears the field");
        started(&mut model);
        let reply = model.event(&json!({"type":"prompt","session":"s","attempt":"a1","prompt_id":"p1","style":"echo_off","text":"Password:","response_required":true}));
        assert!(
            matches!(&reply, Some(Input::Reply { value, prompt_id, .. }) if value == "pw" && prompt_id == "p1")
        );
        let again = model.event(&json!({"type":"prompt","session":"s","attempt":"a1","prompt_id":"p2","style":"echo_off","text":"Token:","response_required":true}));
        assert!(again.is_none(), "a second prompt waits for new entry");
        assert_eq!(model.message, "Token:");
        typed(&mut model, "123");
        assert!(
            matches!(&model.key(Key::Submit), Some(Input::Reply { value, prompt_id, .. }) if value == "123" && prompt_id == "p2")
        );
    }

    #[test]
    fn a_second_submit_waits_for_the_running_attempt() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "one");
        assert!(model.key(Key::Submit).is_some());
        typed(&mut model, "two");
        assert!(model.key(Key::Submit).is_none());
        assert_eq!(model.entered(), 3, "the waiting entry is kept");
        started(&mut model);
        let reply = model.event(&json!({"type":"prompt","session":"s","attempt":"a1","prompt_id":"p1","style":"echo_off","text":"Password:","response_required":true}));
        assert!(matches!(&reply, Some(Input::Reply { value, .. }) if value == "one"));
    }

    #[test]
    fn failure_returns_to_entry_and_says_why() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "bad");
        model.key(Key::Submit);
        started(&mut model);
        model.event(&json!({"type":"result","session":"s","attempt":"a1","status":"denied"}));
        assert_eq!(model.phase, Phase::Entry);
        assert_eq!(model.message, "Wrong password");
        assert!(
            model.key(Key::Submit).is_none(),
            "an empty field submits nothing"
        );
    }

    #[test]
    fn entry_is_bounded_and_rejects_control_text() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "a\u{7}");
        assert_eq!(model.entered(), 0);
        typed(&mut model, &"x".repeat(ENTRY_LIMIT));
        typed(&mut model, "y");
        assert_eq!(model.entered(), ENTRY_LIMIT);
        model.key(Key::Clear);
        assert_eq!(model.entered(), 0);
    }

    #[test]
    fn the_scene_never_contains_the_secret() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "s3cret");
        let text = serde_json::to_string(&model.scene(1920.0, 1080.0, "12:00")).unwrap_or_default();
        assert!(!text.contains("s3cret"));
        assert!(text.contains("••••••"));
    }
}
