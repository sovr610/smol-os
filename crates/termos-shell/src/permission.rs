// SPDX-License-Identifier: GPL-3.0-or-later
//! What an agent CLI's hook says when the CLI asks for a permission
//! (`agent.ask`), and the questions of sessions that are in no pane.
//!
//! The server can keep such a request until the user has answered it in the
//! command center. Whatever else happens, the hook hears that there is no
//! answer from here, and the CLI asks by itself: nothing is ever allowed
//! without a person's key or click.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Deserialize;
use termos_core::agents::{
    Act, Agents, Answer, Asks, Key, Kind, Question, QuestionId, Row, Seat, State,
};
use termos_core::app::Launcher;
use termos_core::redact::title;

use crate::attention::{AgentEvent, EventKind};

/// The longest a request is kept, whatever its hook says: both CLIs end a
/// hook after ten minutes.
const LONGEST: Duration = Duration::from_secs(600);

/// How a CLI that asks for a permission waits for its hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Hold {
    /// Its own question is on its screen meanwhile; the first answer counts.
    Beside,
    /// It asks only when the hook has ended without an answer. So it is held
    /// only while the user is not at that pane.
    First,
}

/// What the CLI wants to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum What {
    Permission,
    Question,
    Plan,
}

/// One request of a hook.
#[derive(Clone, Deserialize)]
pub struct Ask {
    /// `None`: a session in the background.
    #[serde(default)]
    pub pane: Option<u64>,
    pub cli: String,
    #[serde(default)]
    pub conversation: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// The CLI's process.
    #[serde(default)]
    pub pid: Option<u32>,
    /// What it wants, in a few words, for its mark: "wants to use Bash".
    pub message: String,
    pub what: What,
    /// All of it: the command, the change.
    pub text: String,
    /// What else there is to know, each under a name.
    #[serde(default)]
    pub more: Vec<(String, String)>,
    /// `None`: it is only shown, and answered where the agent is.
    #[serde(default)]
    pub hold: Option<Hold>,
    /// How long the hook waits, in seconds.
    #[serde(default)]
    pub timeout: f64,
}

impl std::fmt::Debug for Ask {
    // What an agent asks can quote anything: not in logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ask")
            .field("pane", &self.pane)
            .field("cli", &self.cli)
            .field("account", &self.account)
            .field("what", &self.what)
            .field("hold", &self.hold)
            .finish_non_exhaustive()
    }
}

impl Ask {
    pub(crate) fn question(&self) -> Question {
        let kind = match self.what {
            What::Permission => Asks::Permission,
            What::Question => Asks::Question,
            What::Plan => Asks::Plan,
        };
        let question = Question::new(kind, &self.text);
        let more = self.more.iter();
        // The names are short words of the hook; nothing says so but its word.
        more.fold(question, |q, (label, text)| q.with(&title(label), text))
    }

    /// What the user is told of one that has no pane to mark.
    pub(crate) fn notice(&self) -> String {
        let (who, what) = (title(&self.cli), title(&self.message));
        format!("{who} in the background needs you: {what} (command center)")
    }

    pub(crate) fn limit(&self) -> Duration {
        Duration::try_from_secs_f64(self.timeout)
            .unwrap_or_default()
            .min(LONGEST)
    }

    /// The mark it leaves on its pane, as any question does.
    pub(crate) fn event(&self, pane: u64) -> AgentEvent {
        AgentEvent {
            pane,
            cli: self.cli.clone(),
            kind: EventKind::NeedsYou,
            message: self.message.clone(),
            conversation: self.conversation.clone(),
            account: self.account.clone(),
            cwd: self.cwd.clone(),
            said: None,
            pid: self.pid,
            of_subagent: false,
            reminder: false,
        }
    }
}

/// Writes an answer down before it is given: whom it is for, what it is
/// about, and that a person gave it in a window of TermOS.
pub(crate) fn note(
    launcher: Option<&dyn Launcher>,
    row: &Row,
    answer: Answer,
) -> Result<(), String> {
    match launcher {
        Some(l) => l.note_answer(row, answer),
        None => Err("TermOS has nowhere to write the answer down".to_owned()),
    }
}

/// The open questions of Claude Code's sessions in the background. They are in
/// no pane, so no desktop has them.
pub(crate) struct Background {
    seat: Seat,
    rows: Vec<Row>,
}

impl Background {
    /// `tell` brings the user's answers to the server's loop.
    pub(crate) fn new(agents: &Agents, tell: impl Fn(Act) -> bool + Send + Sync + 'static) -> Self {
        Self {
            seat: agents.seat_with(tell),
            rows: Vec::new(),
        }
    }

    fn write(&self) {
        self.seat.set(self.rows.clone());
    }

    /// A session asks, and its hook waits. `None`: this is not one that can be
    /// answered from here.
    pub(crate) fn asks(&mut self, ask: &Ask) -> Option<QuestionId> {
        // Only what is on its own screen meanwhile: here nobody can go to the
        // session to be asked there.
        let question = ask.question();
        if ask.hold != Some(Hold::Beside) || question.cut() {
            return None;
        }
        let now = Instant::now();
        let mut row = Row::new(Key::fresh(), Kind::Background, &ask.cli, State::Asks, now);
        row.account.clone_from(&ask.account);
        row.conversation.clone_from(&ask.conversation);
        row.folder.clone_from(&ask.cwd);
        row.pid = ask.pid;
        let question = question.answerable(now.checked_add(ask.limit()));
        let id = question.id();
        row.question = Some(question);
        self.rows.push(row);
        self.write();
        Some(id)
    }

    pub(crate) fn held(&self) -> impl Iterator<Item = QuestionId> + '_ {
        let questions = self.rows.iter().filter_map(|r| r.question.as_ref());
        questions.map(Question::id)
    }

    /// The user's answer: whether it can be given.
    pub(crate) fn answered(
        &mut self,
        id: QuestionId,
        answer: Answer,
        launcher: Option<&dyn Launcher>,
    ) -> Result<(), String> {
        let is_it = |r: &Row| r.question.as_ref().is_some_and(|q| q.id() == id);
        let Some(at) = self.rows.iter().position(is_it) else {
            return Err("that session no longer waited for your answer".to_owned());
        };
        let row = self.rows.remove(at);
        self.write();
        match note(launcher, &row, answer) {
            Err(why) if answer == Answer::Allow => Err(format!(
                "nothing was allowed ({why}): answer in the session itself"
            )),
            _ => Ok(()),
        }
    }

    /// The conversation goes on, or nobody waits for these answers any more.
    pub(crate) fn over(&mut self, is_over: impl Fn(&Row) -> bool) {
        let before = self.rows.len();
        self.rows.retain(|r| !is_over(r));
        if self.rows.len() != before {
            self.write();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Who sends it is a program: its words are data.
    #[test]
    fn what_a_hook_says_is_one_clean_line_and_no_log() {
        let ask: Ask = serde_json::from_value(json!({
            "cli": "claude", "message": "wants to\n\u{1b}[2Juse \u{202e}Bash", "what": "permission",
            "text": "make", "more": [["a\nb", "c"]], "timeout": 1e30,
        }))
        .expect("a request");
        assert_eq!(
            ask.notice(),
            "claude in the background needs you: wants to [2Juse Bash (command center)"
        );
        assert_eq!(ask.question().more()[0].0, "a b");
        assert_eq!(ask.limit(), Duration::ZERO, "no time that there is");
        let ask = Ask {
            timeout: 1e9,
            ..ask
        };
        assert_eq!(ask.limit(), LONGEST);
        let debug = format!("{ask:?} {:?}", ask.event(3));
        assert!(
            !debug.contains("make") && !debug.contains("wants"),
            "{debug}"
        );
    }
}
