// SPDX-License-Identifier: GPL-3.0-or-later
//! The words in which programs say what they are doing, as the Program
//! Status Protocol has them (OSC 7501; `termos_term::program_status` reads
//! and writes the sequence). TermOS says the same of itself to the terminal
//! around it ([`crate::proto::ServerMsg::Status`]).

use serde::{Deserialize, Serialize};

/// What a program is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum State {
    Idle,
    Working,
    Done,
    /// It waits for the user.
    Blocked,
    Error,
}

impl State {
    pub const ALL: [State; 5] = [
        State::Idle,
        State::Working,
        State::Done,
        State::Blocked,
        State::Error,
    ];

    pub const fn word(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Working => "working",
            State::Done => "done",
            State::Blocked => "blocked",
            State::Error => "error",
        }
    }
}

/// What a blocked program waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    /// May it do something?
    Permission,
    Question,
    /// The user has to sign in.
    Auth,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Permission, Kind::Question, Kind::Auth];

    pub const fn word(self) -> &'static str {
        match self {
            Kind::Permission => "permission",
            Kind::Question => "question",
            Kind::Auth => "auth",
        }
    }
}

/// What TermOS tells the terminal around it: the most urgent of its agents,
/// in TermOS's own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
    pub kind: Option<Kind>,
    /// In percent, while it works.
    pub progress: Option<u8>,
    pub text: String,
}
