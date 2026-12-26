// SPDX-License-Identifier: GPL-3.0-or-later
//! `pane.wait`: what a client can wait for in a pane, and when it is there.
//!
//! What ends a wait is known when it happens: a program's end, a mark of the
//! shell, a line of output, a change in the list of agents. The rest (a line
//! that has not ended, a full screen, a question for a password) is looked at
//! when the pane has been quiet for a moment after it printed something: one
//! deadline of the server for each burst of output, and only while somebody
//! waits for that pane.

use std::collections::{BTreeMap, VecDeque};

use regex::bytes::{Regex, RegexBuilder};
use termos_core::agents::{Kind, Reader, State};
use termos_core::app::AppWaker;
use termos_core::redact::Redactor;
use termos_core::runs::{Plain, mask_alone};
use termos_term::blocks::Command as Standing;

use super::*;
use crate::desktop::Marks;
use crate::held::{Scope, Search, Wait};

/// A pane is looked at when it has printed nothing for so long.
const QUIET: Duration = Duration::from_millis(500);
/// One that never stops printing is looked at all the same.
const LATEST: Duration = Duration::from_secs(3);

/// Programs that ended a moment ago, and how: their panes are gone, and who
/// opened one may only now begin to wait.
const REMEMBERED: usize = 64;

/// The longest pattern, and the most memory one may take. The time a line
/// takes grows with its length and with this, and nothing else.
const PATTERN: usize = 1000;
const COMPILED: usize = 16 * 1024;
/// The most characters of a line that was found.
const LINE: usize = 500;

/// A pane somebody waits for.
#[derive(Default)]
struct Watched {
    /// The text of its output, for those who look for one.
    plain: Plain,
    /// It was not looked at since: when it first printed, and last.
    printed: Option<(Instant, Instant)>,
}

impl Watched {
    fn prints(&mut self, now: Instant) {
        let first = self.printed.map_or(now, |(first, _)| first);
        self.printed = Some((first, now));
    }

    fn deadline(&self) -> Option<Instant> {
        self.printed
            .map(|(first, last)| (last + QUIET).min(first + LATEST))
    }
}

/// What the server keeps for `pane.wait` besides the requests.
#[derive(Default)]
pub(super) struct Waiting {
    watched: BTreeMap<PaneId, Watched>,
    ended: VecDeque<(PaneId, Option<u32>)>,
    /// The list of agents, while somebody waits for one.
    agents: Option<Reader>,
}

impl Waiting {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.watched.values().filter_map(Watched::deadline).min()
    }

    fn is_idle(&self) -> bool {
        self.watched.is_empty() && self.agents.is_none()
    }

    /// The program of `id` has ended.
    pub(super) fn ended(&mut self, id: PaneId, status: Option<u32>) {
        self.ended.truncate(REMEMBERED - 1);
        self.ended.push_front((id, status));
    }

    fn status_of(&self, id: PaneId) -> Option<Option<u32>> {
        let (_, status) = self.ended.iter().find(|(p, _)| *p == id)?;
        Some(*status)
    }
}

fn pattern(text: Option<&str>) -> Result<Regex, RpcError> {
    let text = text
        .filter(|t| !t.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`pattern` is required: a regular expression"))?;
    if text.len() > PATTERN {
        return Err(RpcError::invalid_params(format!(
            "`pattern` may have {PATTERN} bytes at most"
        )));
    }
    // `\w` and `\d` in all the world's scripts would need most of that.
    RegexBuilder::new(text)
        .unicode(false)
        .size_limit(COMPILED)
        .build()
        .map_err(|e| RpcError::invalid_params(format!("`pattern`: {e}")))
}

fn seconds(d: Duration) -> Value {
    json!((d.as_secs_f64() * 10.0).round() / 10.0)
}

fn exited(w: &Wait, status: Option<u32>, ran: Option<Duration>) -> Value {
    let mut said = w.ended("exited");
    said["exit"] = json!(status);
    if let Some(ran) = ran {
        said["ran"] = seconds(ran);
    }
    said
}

impl Server {
    /// Reads a `pane.wait`: what for, and how long at most; or why that
    /// cannot be waited for.
    pub(super) fn pane_wait(&self, req: &Request) -> Result<(On, Option<Duration>), RpcError> {
        #[derive(Deserialize)]
        struct P {
            pane: u64,
            #[serde(default)]
            session: Option<String>,
            /// `exit`, `command`, `agent` or `text`.
            #[serde(rename = "for")]
            what: String,
            /// For a command, or the text it prints: the first one from this
            /// block on (`pane.send-text` says which).
            #[serde(default)]
            block: Option<u64>,
            /// For a text: a regular expression.
            #[serde(default)]
            pattern: Option<String>,
            /// In seconds.
            #[serde(default)]
            timeout: Option<f64>,
        }
        let p: P = req.params_as()?;
        let pane = PaneId(p.pane);
        let limit = p
            .timeout
            .map(|t| {
                Duration::try_from_secs_f64(t)
                    .map_err(|_| RpcError::invalid_params("`timeout` is a number of seconds"))
            })
            .transpose()?;
        if !["exit", "command", "agent", "text"].contains(&p.what.as_str()) {
            return Err(RpcError::invalid_params(format!(
                "cannot wait for `{}`: exit, command, agent or text",
                p.what
            )));
        }
        let there = self
            .sessions
            .values()
            .any(|e| e.desktop.pane(pane).is_some());
        if !there && self.waiting.status_of(pane).is_some() {
            return Ok((On::Exit(pane), limit));
        }
        let key = self.session_with(p.session.as_deref(), Some(p.pane))?;
        let gone = || RpcError::not_found(format!("no pane {pane}"));
        let desktop = &self.sessions.get(&key).ok_or_else(gone)?.desktop;
        let refuse = |why: String| Err(RpcError::invalid_params(why));
        if p.what == "agent" {
            let rows = self.opts.agents.rows();
            return match rows.iter().find(|r| is_in(r, pane)) {
                None => refuse(format!("no agent works in pane {pane}")),
                Some(r) if r.state == State::Unknown => refuse(format!(
                    "{} in pane {pane} has not said what it does: `termos agent hooks` sets that up",
                    r.name()
                )),
                Some(_) => Ok((On::Agent(pane), limit)),
            };
        }
        match &desktop.pane(pane).ok_or_else(gone)?.kind {
            PaneKind::Term { .. } => {}
            PaneKind::App(_) => {
                return refuse(format!(
                    "pane {pane} is a window of TermOS: no program ends there"
                ));
            }
        }
        let block_of = |c| match c {
            Standing::Running { block } | Standing::Finished { block, .. } => block,
        };
        let last = desktop.command_in(pane, None);
        let marks = desktop.marks(pane, p.block.is_some());
        let on = match (p.what.as_str(), marks) {
            ("exit", _) => On::Exit(pane),
            ("command", Marks::Program) => On::Exit(pane),
            ("command", Marks::Nobody) => {
                return refuse(format!(
                    "the shell in pane {pane} does not mark its commands, so it does not show when one ends: wait for `text` or `exit`"
                ));
            }
            ("command", Marks::Shell) => match p.block.or(last.map(block_of)) {
                Some(from) => On::Command(pane, from),
                None => return refuse(format!("no command has run in pane {pane} yet")),
            },
            (_, marks) => {
                let pattern = pattern(p.pattern.as_deref())?;
                let (scope, ends) = match marks {
                    Marks::Program => (Scope::All, false),
                    Marks::Nobody => (Scope::New, false),
                    Marks::Shell => {
                        let runs = matches!(last, Some(Standing::Running { .. }));
                        let from = p.block.or(last.map(block_of));
                        let from = from.or_else(|| desktop.typed_into(Some(pane)));
                        (Scope::From(from.unwrap_or(0)), runs || p.block.is_some())
                    }
                };
                let printed = match scope {
                    Scope::All => desktop.printed(pane, None),
                    Scope::From(block) => desktop.printed(pane, Some(block)),
                    Scope::New => Vec::new(),
                };
                let mut search = Search {
                    pattern,
                    scope,
                    ends,
                    found: None,
                };
                for line in printed.iter().rev() {
                    search.look(line);
                }
                On::Text(pane, search)
            }
        };
        Ok((on, limit))
    }

    /// Somebody begins to wait.
    pub(super) fn watch(&mut self, on: &On) {
        let Some(pane) = on.pane() else {
            return;
        };
        if matches!(on, On::Agent(_)) {
            if self.waiting.agents.is_none() {
                let reader = self.opts.agents.reader();
                let events = self.events_tx.clone();
                reader.on_change(AppWaker::new(move || {
                    let _ = events.send(Event::Agents);
                }));
                self.waiting.agents = Some(reader);
            }
            return;
        }
        // Something may stand there already.
        let watched = self.waiting.watched.entry(pane).or_default();
        watched.prints(Instant::now());
        if matches!(on, On::Text(..))
            && let Some(e) = self
                .sessions
                .values_mut()
                .find(|e| e.desktop.has_pane(pane))
        {
            e.desktop.collect(pane, true);
        }
    }

    /// `id` has printed something: the lines that have ended are searched.
    pub(super) fn waited_output(&mut self, id: PaneId) {
        let Some(watched) = self.waiting.watched.get_mut(&id) else {
            return;
        };
        watched.prints(Instant::now());
        let Some(e) = self.sessions.values_mut().find(|e| e.desktop.has_pane(id)) else {
            return;
        };
        let bytes = e.desktop.take_printed(id);
        if bytes.is_empty() {
            return;
        }
        let begun = |scope: Scope| match scope {
            Scope::From(block) => e.desktop.command_in(id, Some(block)).is_some(),
            Scope::All | Scope::New => true,
        };
        let mut searches: Vec<&mut Search> = self
            .waits
            .of(id)
            .filter_map(|w| match &mut w.on {
                On::Text(_, s) if s.found.is_none() && begun(s.scope) => Some(s),
                _ => None,
            })
            .collect();
        watched.plain.feed(&bytes, &mut |line| {
            for s in &mut searches {
                s.look(line);
            }
        });
    }

    /// Searches what no line's end came after: the last line, and the screen,
    /// where programs also write out of order.
    pub(super) fn look_for_text(&mut self, id: PaneId) {
        let Some(watched) = self.waiting.watched.get(&id) else {
            return;
        };
        let Some(e) = self.sessions.values().find(|e| e.desktop.has_pane(id)) else {
            return;
        };
        for w in self.waits.of(id) {
            let On::Text(_, s) = &mut w.on else { continue };
            let screen = match s.scope {
                Scope::All => e.desktop.printed_on_screen(id, None),
                Scope::From(block) => e.desktop.printed_on_screen(id, Some(block)),
                Scope::New => Vec::new(),
            };
            s.look(watched.plain.unfinished());
            for line in screen.iter().rev() {
                s.look(line);
            }
        }
    }

    /// Looks at the panes that have been quiet for long enough.
    pub(super) fn look_at_waited(&mut self, now: Instant) {
        let mut due = Vec::new();
        for (id, w) in &mut self.waiting.watched {
            if w.deadline().is_some_and(|d| d <= now) {
                w.printed = None;
                due.push(*id);
            }
        }
        for id in due {
            self.look_for_text(id);
            let desktop = self.sessions.values_mut().find(|e| e.desktop.has_pane(id));
            if desktop.is_some_and(|e| e.desktop.asks_password(id)) {
                for w in self.waits.of(id) {
                    w.asks = !matches!(w.on, On::Agent(_));
                }
            }
        }
    }

    /// Answers the requests whose time has come, and forgets what nobody
    /// waits for any more.
    pub(super) fn settle_waits(&mut self) {
        if self.waits.is_empty() && self.waiting.is_idle() {
            return;
        }
        let rows = self.waiting.agents.as_ref().map(Reader::rows);
        let rows = rows.as_deref().unwrap_or_default();
        let mut waits = std::mem::take(&mut self.waits);
        waits.answer(|w| self.outcome(w, rows).map(Ok));
        if !waits.any(|w| matches!(w.on, On::Agent(_))) {
            self.waiting.agents = None;
        }
        self.waits = waits;
        let waits = &mut self.waits;
        let sessions = &mut self.sessions;
        self.waiting.watched.retain(|id, _| {
            let mut kinds = waits.of(*id).map(|w| &w.on);
            let is_watched = kinds.any(|on| !matches!(on, On::Agent(_)));
            if !is_watched && let Some(e) = sessions.values_mut().find(|e| e.desktop.has_pane(*id))
            {
                e.desktop.collect(*id, false);
            }
            is_watched
        });
    }

    /// The answer to a request that waits, when there is one.
    fn outcome(&self, w: &Wait, rows: &[Row]) -> Option<Value> {
        // What answers a question comes from elsewhere (`settle_asks`).
        let pane = w.on.pane()?;
        let mut there = self.sessions.values().map(|e| &e.desktop);
        let desktop = there.find(|d| d.has_pane(pane));
        let command = match &w.on {
            On::Text(_, s) => {
                if let Some(line) = &s.found {
                    let mut said = w.ended("text");
                    said["line"] = Value::from(line.as_str());
                    return Some(said);
                }
                match s.scope {
                    Scope::From(block) if s.ends => Some(block),
                    _ => None,
                }
            }
            On::Command(_, block) => Some(*block),
            On::Agent(_) | On::Exit(_) | On::Answer(_) => None,
        };
        if let Some(from) = command
            && let Some(Standing::Finished { block, exit, ran }) =
                desktop.and_then(|d| d.command_in(pane, Some(from)))
        {
            let mut said = w.ended("finished");
            said["exit"] = json!(exit);
            said["block"] = Value::from(block);
            if let Some(ran) = ran {
                said["ran"] = seconds(ran);
            }
            return Some(said);
        }
        let Some(desktop) = desktop else {
            return Some(match self.waiting.status_of(pane) {
                Some(status) => exited(w, status, None),
                None => w.ended("closed"),
            });
        };
        let kept = desktop.pane(pane);
        if let Some(e) = kept.and_then(crate::desktop::Pane::ended) {
            let mut said = exited(w, e.exit, Some(e.ran));
            if let Some(run) = kept.and_then(crate::desktop::Pane::run) {
                said["run"] = Value::from(run);
            }
            return Some(said);
        }
        if w.asks {
            let mut said = w.ended("needs-input");
            said["asks"] = Value::from("password");
            return Some(said);
        }
        if matches!(w.on, On::Agent(_)) {
            let state = match rows.iter().find(|r| is_in(r, pane)).map(|r| r.state) {
                None => "ended",
                Some(State::Working { .. } | State::Unknown) => return None,
                Some(State::Asks) => State::Asks.word(),
                // It has not begun with what was sent to it.
                Some(_) if desktop.was_sent_to(pane) => return None,
                Some(state) => state.word(),
            };
            return Some(w.ended(state));
        }
        None
    }
}

/// Whether the agent of this row is the one that works in `pane`. A plan of
/// the harness has a window, and its tasks are listed in it.
fn is_in(row: &Row, pane: PaneId) -> bool {
    !matches!(row.kind, Kind::Task { .. }) && row.place.as_ref().is_some_and(|p| p.pane == pane)
}

impl Search {
    /// The line counts as it is told, with keys masked: else a pattern could
    /// ask for them letter by letter.
    fn look(&mut self, line: &str) {
        if self.found.is_none() && self.pattern.is_match(line.as_bytes()) {
            let told = mask_alone(&Redactor::new(), line);
            if self.pattern.is_match(told.as_bytes()) {
                self.found = Some(told.chars().take(LINE).collect());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_has_limits() {
        for (text, line) in [
            (r"(?i)listening on .*:\d+", "Listening on http://[::]:3000"),
            (r"\w+ \w+ in \d+(\.\d+)? m?s", "ready started in 3.2 s"),
            ("fertig für heute", "alles fertig für heute"),
        ] {
            let p = pattern(Some(text)).expect(text);
            assert!(p.is_match(line.as_bytes()), "{text}");
        }
        for (text, why) in [
            (None, "required"),
            (Some(""), "required"),
            (Some("("), "unclosed group"),
            (Some("[ab]*a[ab]{1000}c"), "size limit"),
            (Some(&*"x".repeat(1001)), "1000 bytes"),
        ] {
            let e = pattern(text).expect_err("refused");
            assert!(e.message.contains(why), "{}", e.message);
        }
    }

    /// One look for each burst of output, and none while a pane is quiet.
    #[test]
    fn a_pane_is_looked_at_when_it_is_quiet() {
        let start = Instant::now();
        let mut w = Watched::default();
        assert_eq!(w.deadline(), None);
        w.prints(start);
        assert_eq!(w.deadline(), Some(start + QUIET));
        for i in 1..100 {
            w.prints(start + QUIET / 2 * i);
        }
        assert_eq!(w.deadline(), Some(start + LATEST), "it never stops");
    }

    /// What was found goes to a client: without the keys in it, and a
    /// pattern does not find out what they are.
    #[test]
    fn a_found_line_is_masked_before_it_is_cut() {
        let look = |text: &str, line: &str| {
            let mut search = Search {
                pattern: pattern(Some(text)).expect("a pattern"),
                scope: Scope::New,
                ends: false,
                found: None,
            };
            search.look(line);
            search
        };
        let line = format!("{} token=q8w7e6r5t4y3u2i1o0p9", "x".repeat(LINE - 15));
        let found = look("token", &line).found.expect("found");
        assert!(!found.contains("q8w7") && found.contains(" token=[red"));
        assert_eq!(look("token=q", &line).found, None);
        let found = look("é$", &"é".repeat(LINE + 1)).found.expect("found");
        assert_eq!(found.chars().count(), LINE);
        // Out of the middle of a private key.
        let key = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAABFwAAAAdz";
        assert_eq!(look("^b3Bl", key).found, None);
        assert_eq!(look(".", key).found.as_deref(), Some("[redacted]"));
        let search = look("a-secret", "a-secret line");
        assert!(search.found.is_some() && !format!("{search:?}").contains("secret"));
        let opening = crate::desktop::Opening {
            argv: vec!["a-secret".into()],
            env: vec![("KEY".into(), "a-secret".into())],
            ..Default::default()
        };
        assert!(!format!("{opening:?}").contains("secret"));
    }
}
