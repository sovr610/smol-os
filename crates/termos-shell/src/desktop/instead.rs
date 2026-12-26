// SPDX-License-Identifier: GPL-3.0-or-later
//! A window that makes room for another ([`AppEffect::Instead`]): the start
//! page for the agent that was chosen there, an agent window without a
//! working provider for the start page (D-153). The new one comes where the
//! old one was, for the same folder, and gets what the user had typed.
//!
//! [`AppEffect::Instead`]: termos_core::app::AppEffect::Instead

use std::path::PathBuf;

use termos_core::app::LaunchKind;
use termos_core::ids::PaneId;

use super::Desktop;
use crate::commands::Command;
use crate::notify::Level;

impl Desktop {
    /// Opens what `command` opens in the place of the window `old`. When that
    /// fails the old window stays, with all that is in it.
    pub(super) fn open_instead(
        &mut self,
        old: PaneId,
        command: &str,
        dir: Option<PathBuf>,
        first: Option<&str>,
    ) {
        let first = first.filter(|t| !t.trim().is_empty());
        let new = match command.parse::<Command>() {
            Ok(Command::AgentWith(arg)) => {
                self.app_instead(LaunchKind::AgentWith, &arg, dir, first)
            }
            Ok(Command::AgentOpen(arg)) => self.app_instead(LaunchKind::Agent, &arg, dir, first),
            Ok(Command::StartOpen) => self.app_instead(LaunchKind::Start, "", dir, first),
            Ok(Command::AgentExternal(preset)) => {
                let area = self.layout_area();
                let size = self
                    .session
                    .active()
                    .float_rect(old)
                    .map_or((area.w / 2, area.h), |r| (r.w, r.h));
                self.spawn_agent_pane(&preset, dir, size, first)
                    .map_err(|e| format!("cannot start {preset}: {e}"))
            }
            Ok(other) => Err(format!("`{other}` does not open in a window's place")),
            Err(e) => Err(e.0),
        };
        match new {
            Ok(new) => {
                self.session
                    .remap_panes(|p| Some(if p == old { new } else { p }));
                self.remove_pane(old);
            }
            Err(e) => self.notify(Level::Error, e),
        }
    }

    /// A window the launcher makes, not placed yet.
    fn app_instead(
        &mut self,
        kind: LaunchKind,
        arg: &str,
        dir: Option<PathBuf>,
        first: Option<&str>,
    ) -> Result<PaneId, String> {
        let mut app = match dir {
            Some(_) => self.launcher_app_in(kind, arg, dir),
            None => self.launcher_app(kind, arg),
        }?;
        if let Some(text) = first {
            app.first_message(text);
        }
        let id = self.alloc_id();
        self.register_app(id, app);
        Ok(id)
    }
}
