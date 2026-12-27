// SPDX-License-Identifier: GPL-3.0-or-later
//! Codex CLI on a model on this computer (D-160). The model stands in the
//! place of the account, `codex@local:org/model`, so that a window's title, a
//! saved session and what its hooks report have it without a word of their
//! own. No account goes on with its conversation, nor the other way round.

use termos_core::agents::{LOCAL_MODEL, local_model};
use termos_core::app::LaunchKind;

use super::Desktop;
use crate::commands::Command;
use crate::notify::Level;

/// What the menu and the palette open.
pub(crate) fn any() -> Command {
    Command::AgentExternal(format!("codex@{LOCAL_MODEL}"))
}

/// `agent.external codex@local:MODEL`, the model with whatever is in its name.
pub(crate) fn on_a_model(line: &str) -> Option<Command> {
    let word = line.trim_start().strip_prefix("agent.external ")?.trim();
    let is_it = word.strip_prefix("codex@")?.starts_with(LOCAL_MODEL);
    is_it.then(|| Command::AgentExternal(word.to_owned()))
}

/// `claude@work`: the CLI, and the account it is to have.
pub(super) fn with_account(name: &str) -> (&str, Option<String>) {
    match name.split_once('@') {
        Some((cli, account)) => (cli, Some(account.to_owned())),
        None => (name, None),
    }
}

/// What the title of an agent's window has behind the CLI's name.
pub(super) fn title(account: Option<&str>) -> Option<&str> {
    let account = account.filter(|a| *a != "default")?;
    match local_model(account) {
        Some("") => Some("a local model"),
        Some(model) => Some(model),
        None => Some(account),
    }
}

/// Whether a model on this computer answers the window of `account`.
pub(super) fn is_local(account: Option<&str>) -> bool {
    account.and_then(local_model).is_some()
}

impl Desktop {
    /// `account` with the only model there is, where it names none. `None`: the
    /// user has to choose, or to get one first; the page for that is open.
    pub(super) fn with_a_model(&mut self, account: Option<String>) -> Option<Option<String>> {
        if account.as_deref().and_then(local_model) != Some("") {
            return Some(account);
        }
        if let [only] = self.local_models().as_slice() {
            return Some(Some(format!("{LOCAL_MODEL}{only}")));
        }
        self.launch(LaunchKind::Start, "local");
        None
    }

    /// What to expect of a window whose model is on this computer. `termos`
    /// prints it too, but Codex's window covers that at once.
    pub(super) fn say_it_is_slow(&mut self, account: Option<&str>) {
        if is_local(account) {
            self.notify(
                Level::Info,
                "The first answer can take minutes without a graphics card",
            );
        }
    }

    fn local_models(&self) -> Vec<String> {
        let Some((launcher, cwd)) = self.launch_context() else {
            return Vec::new();
        };
        let ctx = termos_core::app::LaunchContext {
            config: &self.config,
            paths: &self.opts.paths,
            cwd: cwd.as_deref(),
            socket: self.opts.server_socket.as_deref(),
            session: &self.session.name,
        };
        launcher.local_models(&ctx)
    }
}
