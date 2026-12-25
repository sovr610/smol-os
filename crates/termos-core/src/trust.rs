// SPDX-License-Identifier: GPL-3.0-or-later
//! Which repositories may run their own commands (D-131).
//!
//! A repository can bring hooks, MCP servers, setup commands and tasks
//! that run as you. TermOS asks once and keeps the answer here, with a
//! hash of what was asked about: something else to run is a new question.
//! What a repository brings is found by `termos_devkit::trust`.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Answers kept for each repository: its branches may bring different
/// things.
const KEPT: usize = 16;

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

    /// What the user said about `hash` in `repo` (`None`: not asked).
    pub fn answer(&self, repo: &Path, hash: &str) -> Option<bool> {
        self.list()
            .into_iter()
            .find(|e| e.repo == repo)?
            .answers
            .into_iter()
            .rev()
            .find(|a| a.hash == hash)
            .map(|a| a.trusted)
    }

    pub fn set(&self, repo: &Path, hash: &str, trusted: bool) -> io::Result<()> {
        let mut all = self.list();
        if !all.iter().any(|e| e.repo == repo) {
            all.push(Entry {
                repo: repo.to_owned(),
                answers: Vec::new(),
            });
        }
        if let Some(e) = all.iter_mut().find(|e| e.repo == repo) {
            e.answers.retain(|a| a.hash != hash);
            e.answers.push(Answer {
                hash: hash.to_owned(),
                trusted,
            });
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
    fn answers_are_kept_per_repository_and_content() {
        let dir = std::env::temp_dir().join(format!("termos-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = TrustStore::new(&dir);
        let (a, b) = (Path::new("/a"), Path::new("/b"));
        assert_eq!(s.answer(a, "1"), None);
        s.set(a, "1", true).expect("set");
        s.set(a, "2", false).expect("set");
        s.set(b, "1", false).expect("set");
        assert_eq!(s.answer(a, "1"), Some(true));
        assert_eq!(s.answer(a, "2"), Some(false));
        assert_eq!(s.answer(b, "1"), Some(false));
        assert_eq!(s.answer(a, "3"), None);
        // Another answer replaces the first; only so many are kept.
        s.set(a, "2", true).expect("set");
        assert_eq!(s.answer(a, "2"), Some(true));
        for i in 0..KEPT {
            s.set(a, &format!("n{i}"), true).expect("set");
        }
        assert_eq!(s.answer(a, "1"), None);
        assert!(s.forget(a).expect("forget"));
        assert!(!s.forget(a).expect("forget"));
        assert_eq!(s.list().len(), 1);
        // A damaged file: ask again.
        std::fs::write(dir.join("trust.json"), "{").expect("write");
        assert_eq!(s.answer(b, "1"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
