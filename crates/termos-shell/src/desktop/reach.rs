// SPDX-License-Identifier: GPL-3.0-or-later
//! What a program in the sandbox wants to reach on the network, where the user
//! is asked (`agent.reach`, D-171).
//!
//! TermOS itself asks, not the program: its window has no question on the
//! screen, so nothing that is typed or printed there answers this one or takes
//! it away. It stays until the user has answered it in the command center, or
//! the program has ended.

use std::net::IpAddr;
use std::time::Instant;

use serde::Deserialize;
use termos_core::agents::{Answer, Asks, Question, QuestionId};
use termos_core::hosts::{Host, Target};
use termos_core::proto::ServerMsg;
use termos_core::redact::Redactor;

use super::{Desktop, Pane};
use crate::attention::{self, Attention, Need};
use crate::commands::Command;
use crate::notify::Level;
use crate::permission::note;

/// The most of an address in a message. What counts of a name is its end.
const SHORT: usize = 30;

/// One request of the process that stands between the program and the network.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Reach {
    /// The program's own endpoint, which `gate.open` gave that process.
    pub(crate) gate: std::path::PathBuf,
    /// What the program is called: "Claude Code".
    pub(crate) who: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Its name leads into the user's own network, to there.
    #[serde(default)]
    pub(crate) leads_to: Option<IpAddr>,
    /// That is an address of this computer.
    #[serde(default)]
    pub(crate) is_here: bool,
    /// What the program itself wants there, without anybody's asking.
    #[serde(default)]
    pub(crate) why: Option<String>,
}

/// Whether somebody could take the beginning of `name` for the whole:
/// `github.com.evil.example`.
fn is_long(name: &str) -> bool {
    name.split('.').count() > 3
}

/// The end of `name`, by which it belongs to somebody: two parts, or three as
/// in `example.co.uk`. (No list of all such ends: it would have to be kept up
/// to date.)
fn end_of(name: &str) -> &str {
    let mut dots = name.rmatch_indices('.').map(|(at, _)| at);
    let (first, second) = (dots.next(), dots.next());
    let short = |from: usize, to: usize| to - from <= 4 && name.len() - to == 3;
    let at = match (first, second) {
        (Some(last), Some(before)) if short(before, last) => dots.next(),
        _ => second,
    };
    at.map_or(name, |at| &name[at + 1..])
}

impl Reach {
    /// Where it wants to go, in the one form in which it is compared; `None`:
    /// that is no address.
    fn target(&self) -> Option<Target> {
        Target::parse(&self.host, self.port).ok()
    }

    fn question(&self, to: &Target) -> Question {
        let who = termos_core::redact::title(&self.who);
        const SEND: &str = "What it reads, it can send there: your files, too.";
        const HERE: &str = "Did you start a server here for it? If not, say No: the rest goes on.";
        let (text, hints) = match (self.leads_to, &to.host) {
            (None, host) => {
                let more = match (&self.why, host) {
                    (Some(why), _) => format!("{why} Not sure? Say No."),
                    (None, Host::Name(name)) if is_long(name) => {
                        let end = end_of(name);
                        format!(
                            "It belongs to {end}: only the end of a name counts. Not sure? Say No."
                        )
                    }
                    _ => "Not sure? Say No: the rest goes on, and a new window asks again.".into(),
                };
                (
                    format!("{who} wants to reach {to}"),
                    vec![SEND.to_owned(), more],
                )
            }
            (Some(_), Host::Ip(_)) if self.is_here => (
                format!("{who} wants to reach {to}, which is this computer"),
                vec![HERE.to_owned()],
            ),
            (Some(ip), Host::Name(_)) if self.is_here => (
                format!("{who}: {to} leads to this computer, to {ip}. Reach it?"),
                vec![HERE.to_owned()],
            ),
            (Some(_), Host::Ip(_)) => (
                format!("{who} wants to reach {to}, which is in your own network"),
                vec!["Do you know this machine? If not, say No: the rest goes on.".to_owned()],
            ),
            (Some(ip), Host::Name(_)) => (
                format!("{who}: {to} leads into your own network, to {ip}. Reach it?"),
                vec![
                    "Only a machine of yours or your company's should. Not sure? Say No."
                        .to_owned(),
                ],
            ),
        };
        let question = Question::new(Asks::Address, &text).answerable(None);
        hints.iter().fold(question, |q, hint| q.with(hint, ""))
    }

    /// For the mark of the pane and the message.
    fn in_short(&self, to: &Target) -> String {
        let to = to.to_string();
        let skip = to.chars().count().saturating_sub(SHORT);
        let to = if skip > 0 {
            "…".chars().chain(to.chars().skip(skip + 1)).collect()
        } else {
            to
        };
        match self.leads_to {
            None => format!("wants to reach {to}"),
            Some(_) if self.is_here => format!("wants to reach {to} on this computer"),
            Some(_) => format!("wants to reach {to} in your own network"),
        }
    }
}

/// An open question of a program in the sandbox.
#[derive(Debug, Clone)]
pub(super) struct Asked {
    pub(super) question: Question,
    pub(super) since: Instant,
    who: String,
    message: String,
}

impl Pane {
    /// The open questions of the programs in it, the oldest first.
    pub(super) fn addresses(&self) -> impl Iterator<Item = &Asked> {
        let there = self.boxes.iter().filter(|b| b.ended.is_none());
        there.flat_map(|b| &b.asks)
    }

    /// Whether all that it asks for is an address: in its window nobody could
    /// answer that.
    pub(super) fn asks_only_to_reach(&self) -> bool {
        self.addresses().next().is_some() && !Desktop::awaits(self)
    }

    /// Takes away those that are over; whether there was one.
    pub(super) fn addresses_over(&mut self, is_over: impl Fn(QuestionId) -> bool) -> bool {
        let mut some = false;
        for b in &mut self.boxes {
            let before = b.asks.len();
            b.asks.retain(|a| !is_over(a.question.id()));
            some |= b.asks.len() != before;
        }
        some
    }
}

impl Desktop {
    /// A program in the sandbox wants to reach an address that nobody allowed.
    /// `None`: no such program runs in this session.
    pub(crate) fn asks_to_reach(&mut self, gate: u64, ask: &Reach) -> Option<QuestionId> {
        let to = ask.target()?;
        let is_it = |b: &super::InBox| b.gate == gate && b.ended.is_none();
        let mut panes = self.panes.values_mut();
        let (pane, b) = panes.find_map(|p| Some((p.id, p.boxes.iter_mut().find(|b| is_it(b))?)))?;
        let question = ask.question(&to);
        let id = question.id();
        let (who, message) = (b.cli.clone(), ask.in_short(&to));
        b.asks.push(Asked {
            question,
            since: Instant::now(),
            who: who.clone(),
            message: message.clone(),
        });
        if self.panes.get(&pane)?.addresses().count() == 1 {
            // First where to answer: in its window there is nothing, and a
            // message can be cut.
            let key = self.keys.key_for(&Command::CenterOpen);
            let at = key.unwrap_or_else(|| "Command center".to_owned());
            self.call_user_to(&at, &who, &message, self.place_of(pane));
        }
        Some(id)
    }

    /// The gates of the programs in the sandbox that run here.
    pub(crate) fn gates(&self) -> impl Iterator<Item = u64> + '_ {
        let all = self.panes.values().flat_map(|p| &p.boxes);
        all.filter(|b| b.ended.is_none()).map(|b| b.gate)
    }

    /// Says that `who` in `place` asks something that is answered `at`. The pane
    /// itself is marked with the others ([`Desktop::keep_addresses_marked`]).
    fn call_user_to(&mut self, at: &str, who: &str, message: &str, place: String) {
        let message = attention::short(&Redactor::new().notice(message), 2 * SHORT);
        self.notify(Level::Warn, format!("{at}: {who} {message}"));
        if self.config.notifications.system {
            self.outbox.push((
                None,
                ServerMsg::Notify {
                    title: format!("{who} needs you"),
                    body: format!("{message} ({place}). Answer in the command center"),
                },
            ));
        }
    }

    /// Whoever types in the window takes its mark away, as if they had
    /// answered: it comes back, without another word.
    pub(super) fn keep_addresses_marked(&mut self) {
        for p in self.panes.values_mut() {
            let Some(a) = p.addresses().next().cloned() else {
                continue;
            };
            if p.attention.as_ref().is_none_or(|a| a.need != Need::You) {
                p.attention = Some(Attention {
                    need: Need::You,
                    since: a.since,
                    who: a.who,
                    message: a.message,
                });
                self.dirty = true;
            }
        }
    }

    /// The user's answer to `id`, when that is one of these: written down
    /// first.
    pub(super) fn answer_address(
        &mut self,
        id: QuestionId,
        answer: Answer,
    ) -> Option<Result<(), String>> {
        let is_it = |a: &&Asked| a.question.id() == id;
        let pane = self
            .panes
            .values()
            .find(|p| p.addresses().any(|a| is_it(&a)))?;
        let question = pane.addresses().find(is_it)?.question.clone();
        let (pane, row) = (pane.id, self.agent_row(pane, None));
        let written = match row {
            Some((_, mut row)) => {
                row.question = Some(question);
                note(self.opts.launcher.as_deref(), &row, answer)
            }
            None => Err("that window is no agent's".to_owned()),
        };
        if let Some(p) = self.panes.get_mut(&pane) {
            p.addresses_over(|q| q == id);
            self.dirty |= super::permission::unmark(p);
        }
        Some(match written {
            Err(why) if answer != Answer::Deny => {
                tracing::warn!("an answer about an address was not written down: {why}");
                Err(format!("nothing was allowed ({why})"))
            }
            _ => Ok(()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_name_says_whose_it_is() {
        for (name, end) in [
            ("github.com.evil.example", "evil.example"),
            ("a.b.s3.amazonaws.com", "amazonaws.com"),
            ("www.shop.example.co.uk", "example.co.uk"),
            ("github.com.x.com.co", "x.com.co"),
            // One part too many does no harm.
            ("x.y.z.co", "y.z.co"),
            ("co.uk", "co.uk"),
            ("localhost", "localhost"),
        ] {
            assert_eq!(end_of(name), end, "{name}");
        }
        assert!(is_long("github.com.evil.example") && !is_long("files.pythonhosted.org"));
    }

    /// What is asked, and what helps to answer it, for somebody who knows
    /// nothing of networks.
    #[test]
    fn a_question_says_what_the_answer_means() {
        let of = |host: &str, leads_to: Option<&str>, is_here, why: Option<&str>| {
            let ask = Reach {
                gate: "/g".into(),
                who: "Codex CLI".into(),
                host: host.into(),
                port: 443,
                leads_to: leads_to.map(|ip| ip.parse().expect("an address")),
                is_here,
                why: why.map(str::to_owned),
            };
            let q = ask.question(&ask.target().expect("a target"));
            let more = q.more().iter().map(|(label, _)| label.as_str());
            std::iter::once(q.text())
                .chain(more)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let all = [
            of("crates.io", None, false, None),
            of("github.com.evil.example", None, false, None),
            of("github.com", None, false, Some("It looks there.")),
            of("nas.example", Some("10.0.0.5"), false, None),
            of("10.0.0.5", Some("10.0.0.5"), false, None),
            of("dev.example", Some("10.0.0.9"), true, None),
            of("10.0.0.9", Some("10.0.0.9"), true, None),
        ];
        insta::assert_snapshot!(all.join("\n\n"));
    }
}
