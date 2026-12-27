// SPDX-License-Identifier: GPL-3.0-or-later
//! What the user has to know before Antigravity CLI comes to this computer,
//! and their answer (D-156).

use std::io::{IsTerminal as _, Write as _};

use anyhow::bail;
use termos_term::program_status::{Kind, Message, Record, State};

/// Said once, before TermOS installs it: what comes before each paragraph, and
/// the paragraph. Google's terms, their head and points 5 and 6.
const NOTICE: &[(&str, &str)] = &[
    (
        "",
        "Antigravity CLI is Google's own program. Before TermOS installs it:",
    ),
    (
        "- ",
        "Google decides who may use it. Its terms allow opening it inside another program. Even so, some people report that Google closed Antigravity for them. Google says the rest of the Google account is not touched, and that you can appeal.",
    ),
    (
        "- ",
        "TermOS opens it, and adds its own tools for agents to it. You sign in with Google and type yourself. TermOS sends nothing for you and never reads your sign-in.",
    ),
    (
        "- ",
        "Google's staff may read what you write there, unless you switch “Enable Telemetry” off (at its first start, or in /config). Some of it Google uses either way.",
    ),
    (
        "",
        "Who installs it accepts Google's terms: https://antigravity.google/terms",
    ),
];

/// The notice for a window `cols` wide, no word cut in two.
fn notice(cols: usize) -> String {
    let mut out = String::new();
    let mut in_list = false;
    for (sign, text) in NOTICE {
        // Before the list and after it.
        if !out.is_empty() && in_list == sign.is_empty() {
            out.push('\n');
        }
        in_list = !sign.is_empty();
        let room = cols.min(78).saturating_sub(sign.len());
        let mut line = (*sign).to_owned();
        let mut width = 0;
        for word in text.split(' ') {
            let long = word.chars().count();
            if width > 0 && width + 1 + long > room {
                out.push_str(&line);
                out.push('\n');
                line = " ".repeat(sign.len());
                width = 0;
            }
            if width > 0 {
                line.push(' ');
                width += 1;
            }
            line.push_str(word);
            width += long;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

const QUESTION: &str = "Install it (checked against Google's SHA-512)? [y/N] ";

/// Google has no build that runs on this computer.
pub(crate) const NOT_HERE: &str = "Google has no Antigravity CLI for this computer. On Linux it needs glibc in its usual place, which Alpine, NixOS and TermOS's own images do not have.";

/// In place of a conversation that TermOS would continue.
pub(crate) const EARLIER: &str = "`/resume` in Antigravity CLI brings an earlier conversation back";

/// Says it, and asks. `yes`: they said yes on the command line.
pub(crate) fn agreed(yes: bool) -> anyhow::Result<bool> {
    let cols = crossterm::terminal::size().map_or(80, |(cols, _)| cols);
    println!("{}", notice(cols.into()));
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        bail!(
            "Antigravity CLI needs your yes: run this in a terminal, or add --yes (docs/agents.md says what to know first)"
        );
    }
    print!("{QUESTION}");
    waits(true)?;
    let mut answer = String::new();
    let read = std::io::stdin().read_line(&mut answer);
    waits(false)?;
    read?;
    Ok(is_yes(&answer))
}

/// Tells TermOS that this pane has a question for the user: it then keeps
/// away what an agent or a script would type there as the answer.
fn waits(now: bool) -> std::io::Result<()> {
    let mut out = std::io::stdout();
    if crate::inside_termos().is_some() {
        let message = if now {
            let mut r = Record::new(State::Blocked);
            r.app = Some("termos".to_owned());
            r.kind = Some(Kind::Question);
            Message::Set(None, r)
        } else {
            Message::Clear(None)
        };
        out.write_all(message.sequence().as_bytes())?;
    }
    out.flush()
}

/// Only a yes is one: an Enter that was meant for something else is not.
fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_yes_is_a_yes() {
        for yes in ["y\n", "Y\r\n", " yes \n"] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n\n", "yy\n", "yes please\n", "\x1b[A\n"] {
            assert!(!is_yes(no), "{no:?}");
        }
    }

    #[test]
    fn the_notice_fits_its_window() {
        for cols in [30, 54, 200] {
            let text = notice(cols);
            let most = text.lines().map(|l| l.chars().count()).max();
            // The address is one word.
            assert!(most.is_some_and(|m| m <= cols.clamp(44, 78)), "{text}");
        }
        let text = notice(54);
        assert!(
            text.starts_with(
                "Antigravity CLI is Google's own program. Before TermOS\n\
                 installs it:\n\n\
                 - Google decides who may use it. Its terms allow\n\
                 \x20 opening it inside another program. Even so, some\n"
            ) && text.ends_with(
                "Some of it Google uses either\n\
                 \x20 way.\n\n\
                 Who installs it accepts Google's terms:\n\
                 https://antigravity.google/terms\n"
            ),
            "{text}"
        );
    }
}
