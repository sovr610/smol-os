// SPDX-License-Identifier: GPL-3.0-or-later
//! What a `termos` command says to the desktop in whose pane it runs (OSC
//! 7501, D-145), and the questions there that only the user answers.

use std::io::{self, IsTerminal as _, Write as _};
use std::time::Duration;

use termos_term::program_status::{Id, Kind, Message, Record, State};

/// Whether the terminal reads sequences. On Windows the console has to be told
/// to: until then it prints them as text.
pub(crate) fn reads_sequences() -> bool {
    #[cfg(windows)]
    {
        crossterm::ansi_support::supports_ansi()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Prints `text`, which may have sequences in it.
pub(crate) fn put(text: &str) -> io::Result<()> {
    reads_sequences();
    let mut out = io::stdout();
    out.write_all(text.as_bytes()).and_then(|()| out.flush())
}

/// How long the desktop has to hear that a pane waits.
const HEARS: Duration = Duration::from_millis(100);

/// While it is there, this pane waits for the user. The desktop shows that,
/// and keeps away what an agent or a script would type there as the answer.
pub(crate) struct Waits(());

impl Waits {
    /// Before what is asked is printed: an answer can have been typed together
    /// with the command, or while it was at work, and be in the queue already.
    /// All that came before the desktop kept anything away goes, also a line
    /// of the user's. They have not seen the question.
    pub(crate) fn begins(kind: Kind) -> Self {
        let mut r = Record::new(State::Blocked);
        r.app = Some("termos".to_owned());
        r.kind = Some(kind);
        if say(&Message::Set(Some(Id::of_a_question()), r)) {
            std::thread::sleep(HEARS);
            forget_typed();
        }
        Self(())
    }
}

impl Drop for Waits {
    fn drop(&mut self) {
        say(&Message::Clear(Some(Id::of_a_question())));
    }
}

/// To the terminal itself: the output of a command can go elsewhere. Whether
/// there is a desktop to hear it.
fn say(message: &Message) -> bool {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    if crate::inside_termos().is_none() {
        return false;
    }
    let told = crate::status_cmd::terminal().and_then(|mut t| {
        t.write_all(message.sequence().as_bytes())?;
        Ok(t.flush()?)
    });
    if let Err(e) = &told {
        tracing::warn!("the desktop was not told that this waits: {e:#}");
    }
    told.is_ok()
}

/// Throws away what was typed and is not read yet.
fn forget_typed() {
    use crossterm::event::{poll, read};
    #[cfg(unix)]
    let _ = rustix::termios::tcflush(io::stdin(), rustix::termios::QueueSelector::IFlush);
    // Who reads keys and not lines has perhaps read more than the last answer.
    // On Windows there is no other way.
    if cfg!(windows) || crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
        while poll(Duration::ZERO).unwrap_or(false) && read().is_ok() {}
    }
}

/// Asks `question` where the user sees it, and gives the line with which they
/// answer. Empty, without an end: nobody is there any more.
pub(crate) fn answer(question: &str) -> io::Result<String> {
    let _waits = Waits::begins(Kind::Question);
    if io::stdout().is_terminal() {
        put(question)?;
    } else {
        eprint!("{question}");
    }
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line)
}
