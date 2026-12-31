// SPDX-License-Identifier: GPL-3.0-or-later
//! Conversations kept on disk, to resume them (D-011: agents restore
//! their history, not in-flight tool calls).
//!
//! One JSON file per session in `$XDG_STATE_HOME/termos/agents/`, mode
//! 0600 in a 0700 folder, rewritten atomically after every message. Tool
//! results are stored redacted, as the model saw them. `[agents] history
//! = false` keeps nothing.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::provider::{Message, Role, Usage};

/// The folder of saved conversations.
pub fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("agents")
}

/// A result of a tool that is not sent any more, to save room. It stays in
/// [`Saved::messages`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    /// Which message, and which of its blocks: the ids of calls can repeat.
    pub message: usize,
    pub block: usize,
    /// What is sent in its place, the same each time.
    pub instead: String,
}

/// How long a conversation was after an answer, as its provider counts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Length {
    /// Of so many messages, the first ones.
    pub messages: usize,
    pub tokens: u64,
    /// What the provider left out of them by itself, and did not count.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cleared: u64,
    /// The bytes of the instructions and the tools that were sent with them:
    /// others count for more or for less. 0: it was not kept.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fixed: usize,
}

/// What is sent in place of the older part of a conversation (D-158). That part
/// stays in [`Saved::messages`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// It stands for the messages before this one, which is an answer.
    pub to: usize,
    /// The model's own notes. Empty: it could not write any.
    pub text: String,
    /// The files and commands TermOS had on record, as they are sent.
    pub record: String,
    /// The notes before these are not sent any more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole: bool,
    /// So many messages there were: its place in the window.
    pub made: usize,
    pub model: String,
    /// RFC 3339.
    pub at: String,
}

/// A saved conversation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub version: u32,
    pub id: String,
    pub profile: String,
    pub provider: String,
    pub model: String,
    pub workspace: PathBuf,
    /// RFC 3339.
    pub created: String,
    pub updated: String,
    pub messages: Vec<Message>,
    pub usage: Usage,
    /// The audit log's last hash, so a log cut short shows (D-062).
    pub audit_head: Option<String>,
    /// Nobody talked to it: a harness task, `termos agent ask`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub headless: bool,
    /// The system prompt it was last sent with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The tools it was last sent with ([`crate::provider::tools_hash`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_hash: Option<String>,
    /// The results that are not sent whole, in the order of their places.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shortened: Vec<LeftOut>,
    /// What stands for the older part, in the order it was made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summaries: Vec<Summary>,
    /// The thinking in the messages before this one is not sent: what it was
    /// about is not there any more in the same words.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub thinking_from: usize,
    /// How many tokens the model takes, as far as it was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<u32>,
    /// Without it, it is estimated from the text alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<Length>,
    /// Which of the project's rules the model was told last: a hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<String>,
}

fn is_zero<T: Default + PartialEq>(n: &T) -> bool {
    *n == T::default()
}

impl Saved {
    /// The first thing the user asked.
    pub fn first_words(&self) -> String {
        self.messages
            .iter()
            .find(|m| m.role == Role::User && !m.text().trim().is_empty())
            .map(Message::text)
            .unwrap_or_default()
    }

    /// [`Saved::first_words`] shortened, for lists.
    pub fn title(&self) -> String {
        let first = self.first_words();
        let one_line = first.split_whitespace().collect::<Vec<_>>().join(" ");
        if one_line.chars().count() > 60 {
            format!("{}…", one_line.chars().take(59).collect::<String>())
        } else {
            one_line
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::secrets::write_private(&dir.join(format!("{}.json", self.id)), &json)
    }

    pub fn load(dir: &Path, id: &str) -> std::io::Result<Self> {
        if !valid_id(id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a session id",
            ));
        }
        let bytes = std::fs::read(dir.join(format!("{id}.json")))?;
        let saved: Self = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
        if saved.version != 1 {
            return Err(std::io::Error::other(format!(
                "conversation format {} is newer than this TermOS",
                saved.version
            )));
        }
        Ok(saved)
    }
}

/// Session ids: `YYYYMMDD-HHMMSS-xxxxxx`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// A fresh session id: the time and six random hex digits.
pub fn new_id() -> String {
    let now = jiff::ZonedDateTime::now();
    let mut rnd = [0u8; 3];
    let _ = getrandom::fill(&mut rnd);
    format!(
        "{}-{:02x}{:02x}{:02x}",
        now.strftime("%Y%m%d-%H%M%S"),
        rnd[0],
        rnd[1],
        rnd[2]
    )
}

/// Saved conversations, newest first. Not one whose only message was taken
/// back: nothing was said in it.
pub fn list(dir: &Path) -> Vec<Saved> {
    let mut all: Vec<Saved> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json")?;
            Saved::load(dir, id).ok()
        })
        .filter(|s| !s.first_words().is_empty())
        .collect();
    all.sort_by(|a, b| b.updated.cmp(&a.updated));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file of a TermOS that knew nothing of what was added since.
    #[test]
    fn old_conversations_are_still_read() {
        const ID: &str = "20261102-101500-0a1b2c";
        const FILE: &str = include_str!("../tests/fixtures/history/20261102-101500-0a1b2c.json");
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join(format!("{ID}.json"));
        std::fs::write(&file, FILE).expect("write");
        let old = Saved::load(dir.path(), ID).expect("load");
        assert_eq!(old.title(), "What does add() do?");
        assert_eq!(old.messages.len(), 4);
        assert_eq!((&old.system, &old.tools_hash), (&None, &None));
        assert_eq!((old.thinking_from, old.window), (0, None));
        assert!(old.shortened.is_empty() && !old.headless);
        assert_eq!(old.length, None);
        // Nothing is made up when it is written again.
        old.save(dir.path()).expect("save");
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).expect("json");
        let again = std::fs::read_to_string(&file).expect("read");
        assert_eq!(json(&again), json(FILE));

        assert!(old.summaries.is_empty());

        let new = Saved {
            system: Some("You are a test.".into()),
            tools_hash: Some("ab".into()),
            shortened: vec![LeftOut {
                message: 2,
                block: 0,
                instead: "[left out]".into(),
            }],
            summaries: vec![Summary {
                to: 3,
                text: "Goal: add two numbers.".into(),
                record: "Files you wrote or edited:\n- src/lib.rs".into(),
                whole: true,
                made: 4,
                model: "fixture-model".into(),
                at: "2026-12-27T10:00:00Z".into(),
            }],
            thinking_from: 3,
            window: Some(8192),
            length: Some(Length {
                messages: 4,
                tokens: 260,
                cleared: 90,
                fixed: 7000,
            }),
            ..old
        };
        new.save(dir.path()).expect("save");
        assert_eq!(Saved::load(dir.path(), ID).expect("load"), new);
        // Its messages are all there: a TermOS that knows no summaries reads it
        // as a long conversation.
        let text = std::fs::read_to_string(&file).expect("read");
        assert_eq!(json(&text)["messages"], json(FILE)["messages"]);
        assert_eq!(json(&text)["version"], 1);
    }

    /// The only message of a conversation can be taken back.
    #[test]
    fn one_without_a_word_is_not_listed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rules = crate::provider::Block::Context {
            name: "Rules: AGENTS.md".into(),
            text: "Use tabs.".into(),
        };
        let of = |id: &str, content| Saved {
            version: 1,
            id: id.into(),
            messages: vec![Message {
                role: Role::User,
                content,
            }],
            ..Saved::default()
        };
        of("a", vec![rules.clone()]).save(dir.path()).expect("save");
        let said = Message::user_text("Go").content;
        of("b", [vec![rules], said].concat())
            .save(dir.path())
            .expect("save");
        let listed: Vec<String> = list(dir.path()).into_iter().map(|s| s.id).collect();
        assert_eq!(listed, ["b"]);
        assert!(Saved::load(dir.path(), "a").is_ok());
    }

    #[test]
    fn save_load_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = Saved {
            version: 1,
            id: new_id(),
            profile: "default".into(),
            provider: "p".into(),
            model: "fixture-model".into(),
            workspace: dir.path().to_owned(),
            created: "2026-11-02T10:00:00Z".into(),
            updated: "2026-11-02T10:00:00Z".into(),
            messages: vec![Message::user_text(
                "  fix   the failing test in src/lib.rs, please, it has been broken since yesterday afternoon",
            )],
            ..Saved::default()
        };
        assert!(valid_id(&s.id), "{}", s.id);
        s.save(dir.path()).expect("save");
        assert_eq!(Saved::load(dir.path(), &s.id).expect("load"), s);
        assert_eq!(
            s.title(),
            "fix the failing test in src/lib.rs, please, it has been bro…"
        );
        let mut older = s.clone();
        older.id = "20200101-000000-000000".into();
        older.updated = "2020-01-01T00:00:00Z".into();
        older.save(dir.path()).expect("save");
        let ids: Vec<String> = list(dir.path()).into_iter().map(|x| x.id).collect();
        assert_eq!(ids, [s.id.clone(), older.id]);
        assert!(Saved::load(dir.path(), "../etc/passwd").is_err());
    }
}
