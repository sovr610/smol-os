// SPDX-License-Identifier: GPL-3.0-or-later
//! What the server looks at in a pane that a client waits for
//! (`pane.wait`): how its command stands, what it printed, and whether it
//! asks for a password.

use std::sync::LazyLock;

use regex::Regex;
use termos_core::ids::PaneId;
use termos_term::blocks::{BlockState, Command};
use termos_term::pty::Typing;
use termos_term::vt::VtBackend;

use super::{Desktop, PaneKind};
use crate::attention::short;

/// A question for a password at the end of a line, perhaps with the marks
/// some show for what was typed.
static PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:password|passwort|passphrase|passcode|pin)\b[^:]{0,200}:\s*[*\x{2022}\x{25cf}]*$")
        .expect("a valid built-in pattern")
});

/// Who says what is a command's output in a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Marks {
    /// The shell marks its commands, or will at its first prompt.
    Shell,
    /// There is no shell: it is all its program's.
    Program,
    /// A shell that does not.
    Nobody,
}

impl Desktop {
    fn vt(&self, id: PaneId) -> Option<&dyn VtBackend> {
        match &self.panes.get(&id)?.kind {
            PaneKind::Term { vt, .. } => Some(vt.as_ref()),
            PaneKind::App(_) => None,
        }
    }

    /// `asked`: somebody means a command of a shell there, by its block.
    pub(crate) fn marks(&self, id: PaneId, asked: bool) -> Marks {
        let said = self.vt(id).is_some_and(|vt| vt.command_running().is_some());
        match self.panes.get(&id) {
            Some(p) if p.is_one_command() && !asked => Marks::Program,
            Some(p) if said || p.marks => Marks::Shell,
            Some(p) if p.own_program => Marks::Program,
            _ => Marks::Nobody,
        }
    }

    /// How the first command from block `from` on stands, or without it the
    /// last one.
    pub(crate) fn command_in(&self, id: PaneId, from: Option<u64>) -> Option<Command> {
        self.vt(id)?.command(from)
    }

    /// The block that what is typed into a pane now belongs to.
    pub(crate) fn typed_into(&self, pane: Option<PaneId>) -> Option<u64> {
        let id = pane.or_else(|| self.focused())?;
        let first = || self.panes.get(&id).filter(|p| p.marks).map(|_| 0);
        self.vt(id)?.typed_into().or_else(first)
    }

    /// Whether to keep what `id` prints for [`Desktop::take_printed`].
    pub(crate) fn collect(&mut self, id: PaneId, on: bool) {
        if let Some(p) = self.panes.get_mut(&id) {
            let all = p.is_one_command();
            if let PaneKind::Term { vt, .. } = &mut p.kind {
                vt.collect(on, all);
            }
        }
    }

    pub(crate) fn take_printed(&mut self, id: PaneId) -> Vec<u8> {
        match self.panes.get_mut(&id).map(|p| &mut p.kind) {
            Some(PaneKind::Term { vt, .. }) => vt.take_printed(),
            _ => Vec::new(),
        }
    }

    /// All that commands from block `from` on have printed (`None`: all there
    /// is), as far as the history goes back.
    pub(crate) fn printed(&self, id: PaneId, from: Option<u64>) -> Vec<String> {
        let Some(vt) = self.vt(id) else {
            return Vec::new();
        };
        let Some(from) = from else {
            return vt.logical_lines();
        };
        let blocks = vt.blocks().into_iter();
        blocks
            .filter(|b| b.id >= from && b.state != BlockState::Prompt)
            .flat_map(|b| b.output)
            .collect()
    }

    /// The part of that which is on the screen.
    pub(crate) fn printed_on_screen(&self, id: PaneId, from: Option<u64>) -> Vec<String> {
        self.vt(id)
            .map(|vt| vt.printed_on_screen(from))
            .unwrap_or_default()
    }

    /// Whether the program in `id` asks for a password. Most take a line and
    /// do not show it; others read key by key, as editors do, so there the
    /// line has to say it too. Windows tells neither.
    fn is_password(&self, id: PaneId) -> bool {
        let Some(p) = self.panes.get(&id) else {
            return false;
        };
        let PaneKind::Term { vt, pty } = &p.kind else {
            return false;
        };
        match pty.typing() {
            _ if p.ended().is_some() => false,
            Some(Typing::Shown) => false,
            Some(Typing::HiddenLines) => true,
            Some(Typing::Keys) | None => {
                // Not what the user types at a prompt.
                let at_prompt = vt.modes().bracketed_paste
                    || vt.command_running() == Some(false)
                    || (cfg!(unix) && !p.own_program && pty.own_program_in_front());
                !at_prompt && PASSWORD.is_match(&vt.cursor_line())
            }
        }
    }

    /// Whether the program in `id` asks for a password that nobody was told
    /// of yet: only the user should type it, so their attention is called
    /// too.
    pub(crate) fn asks_password(&mut self, id: PaneId) -> bool {
        let asks = self.is_password(id);
        let looking = self.focused() == Some(id) && self.pane_seen(id);
        let Some(p) = self.panes.get_mut(&id) else {
            return false;
        };
        let new = asks && !p.password_told;
        p.password_told = asks;
        if new && !looking {
            // An agent's window is called by its command line: of a long one
            // the message would show nothing else.
            let who = short(&p.display_name(), 20);
            // Whatever it says of itself: it waits for the user.
            p.noticed = true;
            self.needs_you(id, &who, "it asks for a password");
        }
        new
    }

    /// Whether a message was sent to the agent in `id` that it has not begun
    /// with.
    pub(crate) fn was_sent_to(&self, id: PaneId) -> bool {
        self.panes.get(&id).is_some_and(|p| p.heard.sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_questions() {
        for asks in [
            "[sudo] password for ana:",
            "Password:",
            "Enter passphrase for key '/home/ana/.ssh/id_ed25519':",
            "[sudo] password for ana: \u{2022}\u{2022}\u{2022}",
            "ana@host's password: ***",
            "Enter PIN for authenticator:",
        ] {
            assert!(PASSWORD.is_match(asks), "{asks}");
        }
        for other in [
            "Password: hunter2",
            "the password was changed",
            "spin: ",
            "Password reset: see https://example.org",
            "",
        ] {
            assert!(!PASSWORD.is_match(other), "{other}");
        }
    }
}
