// SPDX-License-Identifier: GPL-3.0-or-later
//! Where an agent's turn begins and ends, so that what it did to the
//! project's files can be taken back (M14d, D-141).
//!
//! The coding CLIs say it through their hooks (`termos agent event`),
//! TermOS's own agent through a [`TurnHook`] the binary gives it: the crate
//! it lives in knows nothing of snapshots (ARCHITECTURE.md §4).

use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moment {
    /// A prompt was sent and the agent has not started on it.
    Begins,
    /// The agent goes on without a prompt: a command it left in the
    /// background ended. That is a turn too, unless one is still open.
    GoesOn,
    /// The agent is done. It can work on all the same, without a word: until
    /// it is done once more.
    Ends,
    /// The conversation is over.
    Closes,
}

/// Whose turn it is. Nothing the conversation says is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    /// `claude`, `codex`, `gemini` or `termos`.
    pub who: String,
    pub account: Option<String>,
    pub conversation: Option<String>,
    /// The CLI's own id for it: a message sent while the agent works belongs
    /// to the same turn.
    pub turn: Option<String>,
    pub pane: Option<u64>,
    /// The folder the agent works in.
    pub folder: PathBuf,
}

/// Is told of each moment, and waited for: a turn begins only after it.
pub type TurnHook = Arc<dyn Fn(&Turn, Moment) + Send + Sync>;
