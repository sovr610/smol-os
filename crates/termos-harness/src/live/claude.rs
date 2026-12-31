// SPDX-License-Identifier: GPL-3.0-or-later
//! Claude Code on `--input-format stream-json --replay-user-messages`, as
//! 2.1.358 does it (`.github/scripts/trial-live`):
//!
//! - A message that comes during a turn is read after the tool that runs then, in
//!   the same turn. When the turn ends first, it begins another one by itself.
//! - Each message comes back, marked `isReplay`, when it is read.
//! - It ends when its input has ended and nothing is left to do.

use serde_json::{Value, json};

use super::{MessageId, Step, as_line};
use crate::events::{self, Event};

/// The options that make it listen.
pub const LISTENS: &[&str] = &["--input-format", "stream-json", "--replay-user-messages"];

pub struct Talk {
    prompt: String,
    /// Sent and not read yet: the message's own id there. The prompt has none
    /// of ours.
    waiting: Vec<(String, Option<MessageId>)>,
    /// The turns that ended while one of the user's messages was not read.
    unread: usize,
    /// Its input has ended.
    over: bool,
    stopping: bool,
}

/// How many turns may end before a message of the user's comes back: the one at
/// work, and the one that it should have begun.
const MOST_UNREAD: usize = 1;

/// The task and the user's messages: for no log.
impl std::fmt::Debug for Talk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Talk")
            .field("waiting", &self.waiting.len())
            .field("over", &self.over)
            .finish_non_exhaustive()
    }
}

impl Talk {
    pub fn new(prompt: String) -> Self {
        Self {
            prompt,
            waiting: Vec::new(),
            unread: 0,
            over: false,
            stopping: false,
        }
    }

    fn message(&mut self, id: Option<MessageId>, text: &str) -> String {
        let name = uuid();
        self.waiting.push((name.clone(), id));
        as_line(&json!({
            "type": "user",
            "message": { "role": "user", "content": text },
            "parent_tool_use_id": null,
            "uuid": name,
        }))
    }

    pub fn begin(&mut self) -> String {
        let prompt = std::mem::take(&mut self.prompt);
        self.message(None, &prompt)
    }

    pub fn say(&mut self, id: MessageId, text: &str) -> Vec<String> {
        if self.over || self.stopping {
            return Vec::new();
        }
        vec![self.message(Some(id), text)]
    }

    pub fn interrupt(&mut self) -> Vec<String> {
        if self.over || std::mem::replace(&mut self.stopping, true) {
            return Vec::new();
        }
        vec![as_line(&json!({
            "type": "control_request",
            "request_id": "termos-stop",
            "request": { "subtype": "interrupt" },
        }))]
    }

    pub fn line(&mut self, line: &str) -> Step {
        let mut step = Step::default();
        let v = serde_json::from_str::<Value>(line.trim()).unwrap_or(Value::Null);
        if v["isReplay"] == true {
            let name = v["uuid"].as_str().unwrap_or_default();
            if let Some(at) = self.waiting.iter().position(|(n, _)| n == name) {
                step.read.extend(self.waiting.remove(at).1);
                self.unread = 0;
            }
            return step;
        }
        step.events = events::claude_line(line);
        let ended = |e: &Event| matches!(e, Event::Result { .. });
        if !self.over && step.events.iter().any(ended) {
            // Of an interrupted one it does not read what is left. Nor does one
            // that failed before it read anything: another turn would fail too.
            let failed = |e: &Event| matches!(e, Event::Result { error: true, .. });
            // It has answered its task, so it has read it, whether it says so or
            // not. One that no longer says what it reads must not be waited for:
            // of the user's messages it had another turn.
            self.waiting.retain(|(_, id)| id.is_some());
            self.unread += 1;
            self.over = self.stopping
                || self.waiting.is_empty()
                || self.unread > MOST_UNREAD
                || step.events.iter().any(failed);
            step.over = self.over;
        }
        step
    }
}

/// A random name in the form that it takes.
fn uuid() -> String {
    let mut b = [0u8; 16];
    // Only to tell messages apart.
    if getrandom::fill(&mut b).is_err() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        b = n.to_be_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(line: &str) -> Value {
        serde_json::from_str(line).expect("JSON")
    }

    fn replay(of: &Value) -> String {
        let mut v = of.clone();
        v["isReplay"] = true.into();
        v.to_string()
    }

    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.1,"session_id":"s"}"#;

    #[test]
    fn a_message_is_read_when_it_comes_back() {
        let mut t = Talk::new("the task".into());
        let first = sent(&t.begin());
        assert_eq!(first["message"]["content"], "the task");
        assert_eq!(first["uuid"].as_str().map(str::len), Some(36));
        assert!(t.line(&replay(&first)).read.is_empty(), "not the user's");
        let more = t.say(7, "to the left");
        let second = sent(&more[0]);
        // The turn ended before it came: Claude Code begins another one.
        assert!(!t.line(RESULT).over);
        assert_eq!(t.line(&replay(&second)).read, [7]);
        let step = t.line(RESULT);
        assert!(step.over && step.events.len() == 1);
        assert!(t.say(8, "too late").is_empty());
    }

    /// One that no longer says what it reads: its input ends all the same.
    #[test]
    fn it_ends_without_the_echo_too() {
        let mut t = Talk::new("the task".into());
        t.begin();
        assert!(t.line(RESULT).over);
        let mut t = Talk::new("the task".into());
        t.begin();
        t.say(1, "more");
        assert!(!t.line(RESULT).over, "it can come in the next turn");
        assert!(t.line(RESULT).over);
        assert!(!format!("{t:?}").contains("more"));
    }

    #[test]
    fn it_ends_after_an_interrupt_and_after_an_error() {
        let mut t = Talk::new("x".into());
        let first = sent(&t.begin());
        t.line(&replay(&first));
        t.say(1, "never read");
        assert_eq!(sent(&t.interrupt()[0])["request"]["subtype"], "interrupt");
        assert!(t.interrupt().is_empty(), "once");
        let failed = r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#;
        let step = t.line(failed);
        assert!(step.over && step.read.is_empty());

        let mut t = Talk::new("x".into());
        t.begin();
        assert!(t.line(failed).over, "a session that is not there");
    }
}
