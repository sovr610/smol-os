// SPDX-License-Identifier: GPL-3.0-or-later
//! What the user answered to Claude Code and Codex in the command center, in
//! an audit log of its own for each run of the server (`answers-<id>`).
//!
//! An answer is written down before it is given: what cannot be written down
//! is not allowed. TermOS's own agent keeps its answers in its session's log.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use termos_ai::audit::{self, AuditLog};
use termos_core::agents::{Answer, Asks, Question, Row};
use termos_core::journal::{self, Journal};

/// The longest question that is written down whole.
const WHOLE: usize = 4000;

pub(crate) struct Answers {
    state_dir: PathBuf,
    journal: Arc<Journal>,
    /// Opened with the first answer.
    log: Mutex<Option<AuditLog>>,
}

/// Who was answered: `claude (account work, session main, pane %3, …)`.
fn whom(row: &Row) -> String {
    let mut known = Vec::new();
    if let Some(a) = &row.account {
        known.push(format!("account {a}"));
    }
    match &row.place {
        Some(p) => known.push(format!("session {}, pane {}", p.session, p.pane)),
        None => known.push("in the background".to_owned()),
    }
    if let Some(c) = &row.conversation {
        known.push(format!("conversation {c}"));
    }
    if let Some(f) = &row.folder {
        known.push(format!("folder {}", f.display()));
    }
    format!("{} ({})", row.who, known.join(", "))
}

/// The entry for an answer. The question's texts are masked already.
fn entry(row: &Row, answer: Answer) -> String {
    let about = row.question.as_ref().map(Question::kind);
    let word = match answer {
        Answer::Allow if about == Some(Asks::Address) => "allowed for that window",
        Answer::Allow => "allowed once",
        Answer::Always => "allowed from now on in that project",
        Answer::Deny => "denied",
    };
    let mut asked = String::new();
    if let Some(q) = &row.question {
        asked.push_str(q.text());
        for (label, text) in q.more() {
            asked.push_str(&format!("\n{label}: {text}"));
        }
    }
    let left = asked.chars().count().saturating_sub(WHOLE);
    let mut shown: String = asked.chars().take(WHOLE).collect();
    if left > 0 {
        shown.push_str(&format!(" … ({left} more characters)"));
    }
    let shown = shown.replace('\n', " \u{23ce} ");
    format!(
        "{word} by the user in the command center, for {}: {shown}",
        whom(row)
    )
}

impl Answers {
    pub(crate) fn new(state_dir: PathBuf, journal: Arc<Journal>) -> Self {
        Self {
            state_dir,
            journal,
            log: Mutex::new(None),
        }
    }

    pub(crate) fn note(&self, row: &Row, answer: Answer) -> Result<(), String> {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        // After an error a new one begins: this one may end in half a line.
        let mut now = match log.take() {
            Some(l) => l,
            None => {
                let id = format!("answers-{}", termos_ai::history::new_id());
                AuditLog::open(&audit::dir(&self.state_dir), &id)
                    .map_err(|e| format!("no audit log: {e}"))?
            }
        };
        let text = entry(row, answer);
        now.append(audit::Event::Note { text })
            .map_err(|e| format!("the audit log cannot be written: {e}"))?;
        *log = Some(now);
        // Without what was asked: the history never has that.
        let word = match answer {
            Answer::Allow | Answer::Always => "allowed",
            Answer::Deny => "denied",
        };
        self.journal.record(journal::Event::Action {
            what: format!("{word} what {} asked", row.who),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use termos_core::agents::{Key, Kind, Place, State};
    use termos_core::ids::PaneId;

    fn row() -> Row {
        let mut r = Row::new(
            Key::fresh(),
            Kind::Cli,
            "claude",
            State::Asks,
            Instant::now(),
        );
        r.account = Some("work".into());
        r.conversation = Some("c1".into());
        r.place = Some(Place {
            session: "main".into(),
            pane: PaneId(3),
        });
        r.folder = Some("/w/app".into());
        let key = format!("ghp_{}", "a1B2c3D4".repeat(5));
        let asked = Question::new(Asks::Permission, &format!("make\necho {key}"));
        r.question = Some(asked.with("runs outside the sandbox", ""));
        r
    }

    #[test]
    fn an_answer_says_to_whom_and_what() {
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = Arc::new(Journal::new(dir.path(), 7));
        let answers = Answers::new(dir.path().to_owned(), Arc::clone(&journal));
        assert!(audit::list(&audit::dir(dir.path())).is_empty());
        answers.note(&row(), Answer::Allow).expect("written");
        answers.note(&row(), Answer::Deny).expect("written");
        let logs = audit::list(&audit::dir(dir.path()));
        assert_eq!(logs.len(), 1, "one for each run");
        assert_eq!(audit::verify(&logs[0]).expect("verifies").entries, 2);
        let text = std::fs::read_to_string(&logs[0]).expect("read");
        assert!(!text.contains("a1B2"), "{text}");
        let entries = audit::read(&logs[0]).expect("entries");
        let notes: Vec<&str> = entries
            .iter()
            .map(|e| match &e.event {
                audit::Event::Note { text } => text.as_str(),
                other => panic!("an older TermOS cannot read {other:?}"),
            })
            .collect();
        let whom = "claude (account work, session main, pane %3, conversation c1, folder /w/app)";
        assert_eq!(
            notes,
            [
                format!(
                    "allowed once by the user in the command center, for {whom}: make \u{23ce} echo [redacted] \u{23ce} runs outside the sandbox: "
                ),
                format!(
                    "denied by the user in the command center, for {whom}: make \u{23ce} echo [redacted] \u{23ce} runs outside the sandbox: "
                ),
            ]
        );
        let done: Vec<String> = journal
            .read(0)
            .into_iter()
            .filter_map(|r| match r.event {
                journal::Event::Action { what } => Some(what),
                _ => None,
            })
            .collect();
        assert_eq!(
            done,
            ["allowed what claude asked", "denied what claude asked"]
        );
        // For how long an address is allowed.
        let mut reach = row();
        reach.question = Some(Question::new(Asks::Address, "Claude Code wants to reach x"));
        for (answer, word) in [
            (Answer::Allow, "allowed for that window by"),
            (Answer::Always, "allowed from now on in that project by"),
        ] {
            assert!(entry(&reach, answer).starts_with(word));
        }
        // A long question is cut, and says so.
        let mut long = row();
        long.question = Some(Question::new(Asks::Permission, &"x ".repeat(WHOLE)));
        assert!(entry(&long, Answer::Deny).contains("(3999 more characters)"));
    }

    /// Nowhere to write: the caller hears of it, and allows nothing.
    #[test]
    fn what_cannot_be_written_down_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("file");
        std::fs::write(&file, "").expect("write");
        let journal = Arc::new(Journal::new(dir.path(), 7));
        let answers = Answers::new(file, journal);
        assert!(answers.note(&row(), Answer::Allow).is_err());
    }
}
