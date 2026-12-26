// SPDX-License-Identifier: GPL-3.0-or-later
//! `tos status`: a script says what it is doing, as coding agents do
//! (OSC 7501, [`termos_term::program_status`]).
//!
//! It writes to the terminal it runs in and asks no server. So it works
//! wherever the bytes go: over SSH, in a container, and in another terminal
//! that reads them.

use std::io::{self, IsTerminal as _, Write};

use anyhow::{Context as _, bail};
use clap::ValueEnum;
use termos_term::program_status::{Id, Kind, MAX_MSG, MAX_TITLE, Message, Record, State, plain};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum What {
    Working,
    Done,
    /// It waits for you.
    Blocked,
    /// It failed.
    Error,
    Idle,
    /// Take back what was said.
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Need {
    Permission,
    Question,
    /// To sign in.
    Auth,
}

#[derive(Debug, clap::Args)]
pub(crate) struct StatusArgs {
    #[arg(value_enum)]
    state: What,
    /// How far it is, in percent (with working or blocked).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u8).range(0..=100))]
    progress: Option<u8>,
    /// What it waits for (with blocked).
    #[arg(long, value_enum)]
    kind: Option<Need>,
    /// A part of the work, as `deploy/eu`: letters, digits and `_.+-`, parts
    /// split by `/`. It shows when it is blocked or failed.
    #[arg(long)]
    id: Option<String>,
    /// What the work is called.
    #[arg(long)]
    title: Option<String>,
    /// One line to show with it.
    #[arg(long)]
    msg: Option<String>,
}

impl StatusArgs {
    /// What goes to the terminal. A terminal drops a report with a fault in
    /// it, or reads it as another one, so faults are told here.
    fn message(&self) -> anyhow::Result<Message> {
        let id = match &self.id {
            None => None,
            // Some terminals take a bad one as none: `clear` would take back
            // everything there.
            Some(id) => Some(Id::parse(id).with_context(|| {
                format!(
                    "`{id}` is no id: use letters, digits and _.+-, at most 32 for each part, \
                     and up to 8 parts split by / (128 characters in all)"
                )
            })?),
        };
        let state = match self.state {
            What::Working => State::Working,
            What::Done => State::Done,
            What::Blocked => State::Blocked,
            What::Error => State::Error,
            What::Idle => State::Idle,
            What::Clear => {
                let more = self.progress.is_some()
                    || self.kind.is_some()
                    || self.title.is_some()
                    || self.msg.is_some();
                if more {
                    bail!("clear takes back what was said: it goes with --id only");
                }
                return Ok(Message::Clear(id));
            }
        };
        if self.kind.is_some() && state != State::Blocked {
            bail!("--kind says what a blocked program waits for: it goes with blocked");
        }
        if self.progress.is_some() && !matches!(state, State::Working | State::Blocked) {
            bail!("--progress goes with working or blocked");
        }
        let text = |t: &Option<String>, most: usize| {
            let t = t.as_deref().map(|t| plain(t, most));
            t.filter(|t| !t.is_empty())
        };
        let mut r = Record::new(state);
        r.kind = self.kind.map(|k| match k {
            Need::Permission => Kind::Permission,
            Need::Question => Kind::Question,
            Need::Auth => Kind::Auth,
        });
        r.progress = self.progress;
        r.title = text(&self.title, MAX_TITLE);
        r.msg = text(&self.msg, MAX_MSG);
        Ok(Message::Set(id, r))
    }
}

/// The terminal this runs in, whatever it is called there.
const TERMINAL: &str = if cfg!(windows) { "CONOUT$" } else { "/dev/tty" };

/// It, also when this program's output goes elsewhere.
fn terminal() -> anyhow::Result<Box<dyn Write>> {
    // Else the console prints the sequence.
    #[cfg(windows)]
    let _ = crossterm::ansi_support::supports_ansi();
    let tty = std::fs::OpenOptions::new().write(true).open(TERMINAL);
    if let Ok(f) = tty {
        return Ok(Box::new(f));
    }
    let out = io::stdout();
    if out.is_terminal() {
        return Ok(Box::new(out));
    }
    bail!("there is no terminal here to tell")
}

pub(crate) fn run(args: &StatusArgs) -> anyhow::Result<()> {
    let message = args.message()?;
    let mut out = terminal()?;
    out.write_all(message.sequence().as_bytes())
        .and_then(|()| out.flush())
        .context("cannot write to the terminal")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        args: StatusArgs,
    }

    fn says(line: &str) -> Result<String, String> {
        let words = std::iter::once("status").chain(line.split_whitespace());
        let cli = Cli::try_parse_from(words).map_err(|e| e.to_string())?;
        let message = cli.args.message().map_err(|e| e.to_string())?;
        Ok(message.sequence().replace('\x1b', "^"))
    }

    #[test]
    fn what_a_script_says_reaches_the_terminal_whole() {
        assert_eq!(
            says("working --progress 42 --msg Copying --title Sync").as_deref(),
            Ok("^]7501;state=working:progress=42:title=U3luYw==:msg=Q29weWluZw==^\\")
        );
        assert_eq!(
            says("blocked --kind auth --id deploy/eu").as_deref(),
            Ok("^]7501;state=blocked:id=deploy/eu:kind=auth^\\")
        );
        assert_eq!(says("clear").as_deref(), Ok("^]7501;state=clear^\\"));
        assert_eq!(
            says("clear --id a").as_deref(),
            Ok("^]7501;state=clear:id=a^\\")
        );
        for state in ["done", "error", "idle"] {
            let said = says(state).expect("fine");
            assert_eq!(said, format!("^]7501;state={state}^\\"));
        }
    }

    #[test]
    fn faults_are_told_and_not_sent() {
        for (line, why) in [
            ("clear --id a@b", "is no id"),
            ("clear --id a//b", "is no id"),
            ("clear --msg x", "--id only"),
            ("done --progress 5", "working or blocked"),
            ("working --kind auth", "with blocked"),
            ("working --progress 101", "101"),
            ("sleeping", "sleeping"),
            ("", "Usage"),
        ] {
            let said = says(line).expect_err(line);
            assert!(said.contains(why), "{line}: {said}");
        }
    }
}
