// SPDX-License-Identifier: GPL-3.0-or-later
//! What a `termos` command says to the desktop in whose pane it runs (OSC
//! 7501, D-145), and the questions there that only the user answers.

use std::io::{self, Write as _};

use termos_term::program_status::{Kind, Message, Record, State};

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

/// While it is there, this pane waits for the user. The desktop shows that,
/// and keeps away what an agent or a script would type there as the answer.
pub(crate) struct Waits(());

impl Waits {
    /// After what is asked was printed.
    pub(crate) fn begins(kind: Kind) -> Self {
        let mut r = Record::new(State::Blocked);
        r.app = Some("termos".to_owned());
        r.kind = Some(kind);
        say(&Message::Set(None, r));
        Self(())
    }
}

impl Drop for Waits {
    fn drop(&mut self) {
        say(&Message::Clear(None));
    }
}

/// To the terminal itself: the output of a command can go elsewhere.
fn say(message: &Message) {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    if crate::inside_termos().is_none() {
        return;
    }
    let told = crate::status_cmd::terminal().and_then(|mut t| {
        t.write_all(message.sequence().as_bytes())?;
        Ok(t.flush()?)
    });
    if let Err(e) = told {
        tracing::warn!("the desktop was not told that this waits: {e:#}");
    }
}

/// The line with which the user answers what was just printed. Empty, without
/// an end: nobody is there any more.
pub(crate) fn answer() -> io::Result<String> {
    let _waits = Waits::begins(Kind::Question);
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line)
}
