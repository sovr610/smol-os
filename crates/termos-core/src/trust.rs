// SPDX-License-Identifier: GPL-3.0-or-later
//! Which repositories may run their own commands (D-131).
//!
//! A repository can bring hooks, MCP servers, setup commands and tasks
//! that run as you. TermOS asks once and keeps the answer here, for the
//! hash of each thing it asked about: something else to run is a new
//! question. What a repository brings is found by `termos_devkit::trust`.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Answers kept for each repository: its branches may bring different
/// things.
const KEPT: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// What was asked about.
    pub hash: String,
    pub trusted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The repository's main checkout.
    pub repo: PathBuf,
    /// The latest last.
    pub answers: Vec<Answer>,
}

/// The answers, in `<data>/trust.json`.
#[derive(Debug, Clone)]
pub struct TrustStore {
    file: PathBuf,
}

/// What a project's own `termos.toml` brings that runs when the user opens
/// it by name (D-135). Until then nobody has to be asked about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opens {
    /// `[layout.NAME]`: its panes' commands.
    Layout(String),
    /// `[[snippets]]` of this name: the command.
    Snippet(String),
}

/// Text someone else wrote (a command, a setting's name), for the user to
/// judge: on one line, and nothing in it can hide a part. Line breaks and
/// what a terminal or an editor would act on are written out.
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.trim_end().chars() {
        match c {
            '\n' => out.push_str(" ⏎ "),
            '\t' => out.push(' '),
            // Which picture an emoji is.
            '\u{fe00}'..='\u{fe0f}' => out.push(c),
            c if crate::redact::unseen(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out.split(' ')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

impl std::fmt::Display for Opens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Opens::Layout(n) => write!(f, "layout:{n}"),
            Opens::Snippet(n) => write!(f, "snippet:{n}"),
        }
    }
}

impl std::str::FromStr for Opens {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.split_once(':') {
            Some(("layout", n)) if !n.is_empty() => Ok(Opens::Layout(n.to_owned())),
            Some(("snippet", n)) if !n.is_empty() => Ok(Opens::Snippet(n.to_owned())),
            _ => Err(format!("`{s}` is not layout:NAME or snippet:NAME")),
        }
    }
}

impl TrustStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            file: data_dir.join("trust.json"),
        }
    }

    /// Every repository with an answer. A file that cannot be read has
    /// none: TermOS asks again.
    pub fn list(&self) -> Vec<Entry> {
        std::fs::read_to_string(&self.file)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// What the user said about each of `hashes` in `repo` (`None`: not
    /// asked).
    pub fn answers(&self, repo: &Path, hashes: &[String]) -> Vec<Option<bool>> {
        let known = self
            .list()
            .into_iter()
            .find(|e| e.repo == repo)
            .map(|e| e.answers)
            .unwrap_or_default();
        hashes
            .iter()
            .map(|h| known.iter().rev().find(|a| a.hash == *h).map(|a| a.trusted))
            .collect()
    }

    /// Keeps one answer for everything in `hashes`.
    pub fn set(&self, repo: &Path, hashes: &[String], trusted: bool) -> io::Result<()> {
        let mut all = self.list();
        if !all.iter().any(|e| e.repo == repo) {
            all.push(Entry {
                repo: repo.to_owned(),
                answers: Vec::new(),
            });
        }
        if let Some(e) = all.iter_mut().find(|e| e.repo == repo) {
            e.answers.retain(|a| !hashes.contains(&a.hash));
            e.answers.extend(hashes.iter().map(|hash| Answer {
                hash: hash.clone(),
                trusted,
            }));
            let extra = e.answers.len().saturating_sub(KEPT);
            e.answers.drain(..extra);
        }
        self.write(&all)
    }

    /// Forgets the answers about `repo`; whether there were any.
    pub fn forget(&self, repo: &Path) -> io::Result<bool> {
        let mut all = self.list();
        let before = all.len();
        all.retain(|e| e.repo != repo);
        if all.len() == before {
            return Ok(false);
        }
        self.write(&all)?;
        Ok(true)
    }

    fn write(&self, all: &[Entry]) -> io::Result<()> {
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self
            .file
            .with_extension(format!("json.{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(all)?)?;
        std::fs::rename(&tmp, &self.file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_in_a_command_hides_a_part_of_it() {
        assert_eq!(
            visible("make # builds\ntouch /tmp/x\n"),
            "make # builds ⏎ touch /tmp/x"
        );
        assert_eq!(
            visible("rm x\u{1b}[2K\r  ok\u{202e}"),
            "rm x\\u{1b}[2K\\u{d} ok\\u{202e}"
        );
        // Letters for a model only, and a mark that turns what follows.
        assert_eq!(
            visible("make\u{e0072}\u{e006d}\u{e007f}\u{61c} test"),
            "make\\u{e0072}\\u{e006d}\\u{e007f}\\u{61c} test"
        );
        // Other characters that nobody sees.
        assert_eq!(
            visible("a\u{e0100}\u{ad}\u{3164}\u{34f}b"),
            "a\\u{e0100}\\u{ad}\\u{3164}\\u{34f}b"
        );
        // An emoji's colour is nothing to hide behind.
        assert_eq!(visible("\u{2764}\u{fe0f}"), "\u{2764}\u{fe0f}");
    }

    #[test]
    fn answers_are_kept_per_repository_and_content() {
        let dir = std::env::temp_dir().join(format!("termos-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = TrustStore::new(&dir);
        let (a, b) = (Path::new("/a"), Path::new("/b"));
        let one = |x: &str| vec![x.to_owned()];
        let answer = |repo: &Path, x: &str| s.answers(repo, &one(x))[0];
        assert_eq!(answer(a, "1"), None);
        s.set(a, &one("1"), true).expect("set");
        s.set(a, &one("2"), false).expect("set");
        s.set(b, &one("1"), false).expect("set");
        assert_eq!(answer(a, "1"), Some(true));
        assert_eq!(answer(a, "2"), Some(false));
        assert_eq!(answer(b, "1"), Some(false));
        assert_eq!(answer(a, "3"), None);
        // Another answer replaces the first; only so many are kept.
        s.set(a, &one("2"), true).expect("set");
        assert_eq!(answer(a, "2"), Some(true));
        let many: Vec<String> = (0..KEPT).map(|i| format!("n{i}")).collect();
        s.set(a, &many, true).expect("set");
        assert_eq!(answer(a, "1"), None);
        assert!(s.forget(a).expect("forget"));
        assert!(!s.forget(a).expect("forget"));
        assert_eq!(s.list().len(), 1);
        // A damaged file: ask again.
        std::fs::write(dir.join("trust.json"), "{").expect("write");
        assert_eq!(answer(b, "1"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
