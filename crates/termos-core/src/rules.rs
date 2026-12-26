// SPDX-License-Identifier: GPL-3.0-or-later
//! What a project tells an agent (`AGENTS.md`), and the skills it brings,
//! in the form in which TermOS's own agent takes them.

use std::path::PathBuf;

/// A project's rules for agents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// The nearest to the folder of work last: its word counts.
    pub files: Vec<RuleFile>,
}

/// One file of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleFile {
    /// As the user is shown it: relative to the repository's top.
    pub path: PathBuf,
    /// What the model gets of it, word for word.
    pub text: String,
}

impl Rules {
    /// What the user reads for them.
    pub fn name(&self) -> String {
        let files: Vec<String> = self
            .files
            .iter()
            // Someone else gave them their names.
            .map(|f| crate::trust::visible(&f.path.display().to_string()))
            .collect();
        format!("Rules: {}", files.join(", "))
    }

    /// What the model gets.
    pub fn text(&self) -> String {
        let texts: Vec<&str> = self.files.iter().map(|f| f.text.as_str()).collect();
        texts.join("\n\n")
    }
}

/// A skill that an agent can load by its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    /// When to load it.
    pub description: String,
    /// Its folder, with the `SKILL.md`.
    pub folder: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_named_by_their_files_and_sent_with_the_nearest_last() {
        let file = |path: &str, text: &str| RuleFile {
            path: path.into(),
            text: text.into(),
        };
        let rules = Rules {
            files: vec![
                file("AGENTS.md", "Use tabs."),
                file("web/a\u{202e}b\n/AGENTS.md", "Use spaces."),
            ],
        };
        assert_eq!(
            rules.name(),
            "Rules: AGENTS.md, web/a\\u{202e}b ⏎ /AGENTS.md"
        );
        assert_eq!(rules.text(), "Use tabs.\n\nUse spaces.");
    }
}
