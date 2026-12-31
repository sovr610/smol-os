// SPDX-License-Identifier: GPL-3.0-or-later
//! Talking with a CLI while it works (M12e, D-176): what is written to it, and
//! what its lines mean. Nothing here starts a program or waits: a [`Talk`] is
//! told what came and says what to send, so that recorded sessions can be played
//! to it.
//!
//! - [`Talk::Once`]: the prompt, and the end of its input. As before M12e, and
//!   the way back where a version does not speak the others.
//! - [`Talk::Claude`]: `claude -p --input-format stream-json` ([`claude`]).
//! - [`Talk::Codex`]: `codex app-server` ([`codex`]).

pub mod claude;
pub mod codex;

use termos_core::agents::{Asks, Question};

use crate::events::{self, Event};

/// Names a message of the user, for as long as its task is there.
pub type MessageId = u64;

/// Something that the agent wants to do and may not without the user.
#[derive(Debug, Clone, PartialEq)]
pub struct Wish {
    /// By which the CLI knows it.
    pub key: String,
    /// All that is asked, and what else there is to know. `None`: it cannot be
    /// shown whole, so nobody may allow it.
    pub shown: Option<Shown>,
}

/// What a person is asked to judge.
#[derive(Clone, PartialEq, Eq)]
pub struct Shown {
    pub text: String,
    pub more: Vec<(String, String)>,
}

/// It quotes what an agent wrote: for no log.
impl std::fmt::Debug for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shown").finish_non_exhaustive()
    }
}

impl Shown {
    /// The question for the command center, open until then. `None`: not all of
    /// it can be read there.
    pub fn question(&self, until: Option<std::time::Instant>) -> Option<Question> {
        let new = Question::new(Asks::Permission, &self.text).answerable(until);
        let q = self.more.iter().fold(new, |q, (l, t)| q.with(l, t));
        q.can_answer().then_some(q)
    }
}

/// What came of a line.
#[derive(Default, PartialEq)]
pub struct Step {
    pub events: Vec<Event>,
    /// Lines to write to it.
    pub send: Vec<String>,
    pub wishes: Vec<Wish>,
    /// Wishes that are over without an answer.
    pub gone: Vec<String>,
    /// Messages that the model has read now.
    pub read: Vec<MessageId>,
    /// All is said and done: its input can end.
    pub over: bool,
    /// It does not speak this: why. Nothing was done.
    pub cannot: Option<String>,
    /// The session to go on in is not there. It speaks, but not of that.
    pub lost: bool,
}

/// It has what is sent, the user's words among it: for no log.
impl std::fmt::Debug for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Step")
            .field("events", &self.events.len())
            .field("sends", &self.send.len())
            .field("wishes", &self.wishes)
            .field("read", &self.read)
            .field("over", &self.over)
            .field("cannot", &self.cannot)
            .field("lost", &self.lost)
            .finish_non_exhaustive()
    }
}

/// One conversation with a CLI.
pub enum Talk {
    /// The text, and how its lines are read.
    Once(String, fn(&str) -> Vec<Event>),
    Claude(claude::Talk),
    Codex(Box<codex::Talk>),
}

impl std::fmt::Debug for Talk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Once(..) => "Once",
            Self::Claude(_) => "Claude",
            Self::Codex(_) => "Codex",
        })
    }
}

impl Talk {
    /// A talk with Codex.
    pub fn codex(wanted: codex::Wanted) -> Self {
        Self::Codex(Box::new(codex::Talk::new(wanted)))
    }

    /// Whether messages and answers can be sent to it.
    pub fn is_live(&self) -> bool {
        !matches!(self, Self::Once(..))
    }

    /// What is written first.
    pub fn begin(&mut self) -> String {
        match self {
            Self::Once(prompt, _) => std::mem::take(prompt),
            Self::Claude(t) => t.begin(),
            Self::Codex(t) => t.begin(),
        }
    }

    /// It printed `line`.
    pub fn line(&mut self, line: &str) -> Step {
        match self {
            Self::Once(_, parse) => Step {
                events: parse(line),
                ..Step::default()
            },
            Self::Claude(t) => t.line(line),
            Self::Codex(t) => t.line(line),
        }
    }

    /// The user tells it something. Lines to write; it is read when a
    /// [`Step::read`] says so.
    pub fn say(&mut self, id: MessageId, text: &str) -> Vec<String> {
        match self {
            Self::Once(..) => Vec::new(),
            Self::Claude(t) => t.say(id, text),
            Self::Codex(t) => t.say(id, text),
        }
    }

    /// The answer to a [`Wish`]. (Claude Code gets it another way:
    /// [`crate::asks`].)
    pub fn answer(&mut self, key: &str, allow: bool) -> Vec<String> {
        match self {
            Self::Once(..) | Self::Claude(_) => Vec::new(),
            Self::Codex(t) => t.answer(key, allow),
        }
    }

    /// Asks it to end what it does. Its session can be gone on with then.
    pub fn interrupt(&mut self) -> Vec<String> {
        match self {
            Self::Once(..) => Vec::new(),
            Self::Claude(t) => t.interrupt(),
            Self::Codex(t) => t.interrupt(),
        }
    }
}

/// `value` as a line of the CLIs' input.
fn as_line(value: &serde_json::Value) -> String {
    format!("{value}\n")
}

/// [`Talk::Once`] for either CLI.
pub fn once(claude: bool, prompt: String) -> Talk {
    let parse = if claude {
        events::claude_line
    } else {
        events::codex_line
    };
    Talk::Once(prompt, parse)
}
