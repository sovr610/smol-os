// SPDX-License-Identifier: GPL-3.0-or-later
//! Antigravity CLI: a program that only the user types into (D-156).
//!
//! Google decides who may use it, and some people say that it was closed for
//! them because of another program. So what an agent or a script sends to its
//! pane does not get there, what TermOS would send as a first message goes to
//! the clipboard, and what the user sends there is pasted without the Enter.

use termos_core::clipboard::ClipSource;
use termos_core::ids::PaneId;
use termos_term::pty::PtyPane;

use super::ask::CLIS;
use super::{Desktop, PaneKind};
use crate::commands::Command;
use crate::notify::Level;
use crate::snapshot::program_name;

const BY_HAND: &str = "antigravity";

/// Why what a control client sent there is dropped.
pub(super) const REFUSED: &str =
    "only the user types into Antigravity CLI, so nothing was typed there";

/// The same for a window of TermOS that is the user's alone (D-184).
pub(super) const PRIVATE: &str = "only the user's own keys work in that window";

/// Whether only the user types into the CLI that TermOS calls so.
pub(super) fn is_by_hand(preset: &str) -> bool {
    preset == BY_HAND
}

/// What TermOS calls the agent CLI with this program.
pub(super) fn cli_of(program: &str) -> Option<&'static str> {
    let name = program.strip_suffix(".exe").unwrap_or(program);
    // Homebrew leaves it the name it has in Google's archive.
    let is_google = matches!(name, "agy" | "antigravity" | "antigravity-cli");
    let name = if is_google { BY_HAND } else { name };
    CLIS.iter().copied().find(|c| *c == name)
}

/// Whether Antigravity CLI runs in the foreground of a terminal, however it was
/// started. Started by TermOS (`tos agent external`) or by a script it has not
/// the name that the terminal goes by; and on Windows that is the name of what
/// it started last itself, TermOS's MCP server say. One that another agent
/// starts is that agent's affair.
fn runs_in(pty: &PtyPane) -> bool {
    let by_hand = |program: &str| cli_of(program).map(is_by_hand);
    let programs = pty.programs_in_front(|p| by_hand(p) == Some(false));
    programs.iter().any(|p| by_hand(p) == Some(true))
}

/// The agent CLI in front in `pty`, as far as its programs say.
pub(super) fn in_front(pty: &PtyPane) -> Option<&'static str> {
    let name = pty.foreground_name()?;
    let started = || matches!(name.as_str(), "tos" | "termos") && runs_in(pty);
    cli_of(&name).or_else(|| started().then_some(BY_HAND))
}

/// The command line of the program in front in a shell, to start it again
/// some day; without what followed the name of one that only the user types
/// into, which can be a message that it would send.
pub(super) fn command_to_repeat(pty: &PtyPane) -> Option<Vec<String>> {
    let mut argv = pty.foreground_command()?;
    let cli = argv.first().and_then(|a| cli_of(program_name(a)));
    if cli.is_some_and(is_by_hand) {
        argv.truncate(1);
    }
    Some(argv)
}

impl Desktop {
    /// Whether the program in `id` is one that only the user types into: its
    /// own window, one in front in a shell, or one on another machine that
    /// calls itself so. What hooks said there is not asked: that can have
    /// been an agent before it.
    pub(super) fn driven_by_hand(&self, id: PaneId) -> bool {
        let Some(p) = self.panes.get(&id) else {
            return false;
        };
        let PaneKind::Term { pty, .. } = &p.kind else {
            return false;
        };
        if let Some(cli) = p.agent.as_ref().and_then(|a| cli_of(&a.preset)) {
            return is_by_hand(cli);
        }
        // What it said last can stay on the tab when it has gone.
        let said = p.reported.said.as_ref();
        let said = said.filter(|_| p.reported.can_end());
        let is = |program: &str| cli_of(program).is_some_and(is_by_hand);
        said.is_some_and(|s| is(&s.who)) || runs_in(pty)
    }

    /// What it would have started with, for the user to paste: before its
    /// prompt come questions of its own (a sign-in, whether to trust the
    /// folder), and nothing says when that is ready.
    pub(super) fn leave_to_user(&mut self, text: &str) {
        self.copy_quietly(text.to_owned(), ClipSource::App("first message".into()));
        // The status line has room for its beginning.
        let where_it_is = self.on_clipboard();
        self.notify(
            Level::Info,
            format!("{where_it_is}: only you type into Antigravity CLI"),
        );
    }

    /// Where that text is, and the key for it.
    pub(super) fn on_clipboard(&self) -> String {
        let paste = Command::Paste;
        let key = self.keys.key_for(&paste);
        let key = key.unwrap_or_else(|| paste.to_string());
        format!("on the clipboard, {key} pastes it")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_known_by_its_file() {
        for (program, cli) in [
            ("agy", Some("antigravity")),
            ("agy.exe", Some("antigravity")),
            ("antigravity", Some("antigravity")),
            ("antigravity-cli", Some("antigravity")),
            ("claude", Some("claude")),
            ("codex.exe", Some("codex")),
            ("vim", None),
        ] {
            assert_eq!(cli_of(program), cli, "{program}");
        }
        assert!(CLIS.iter().filter(|c| is_by_hand(c)).eq(&["antigravity"]));
    }
}
