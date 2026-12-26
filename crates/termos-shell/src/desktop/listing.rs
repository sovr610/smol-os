// SPDX-License-Identifier: GPL-3.0-or-later
//! The agent CLIs of this session's panes in the list of agents
//! ([`termos_core::agents`]), the way to one of them, and who may type into
//! one that asks.

use std::time::Instant;

use termos_core::agents::{Key, Kind, Place, Question, Row, State, order};
use termos_core::ids::{ClientId, PaneId};

use super::{Desktop, Pane, PaneKind, SessionRequest};
use crate::attention::{Attention, Need};
use crate::notify::Level;

/// How the turn of a pane's agent stands, as its hooks said last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn {
    /// None, or the user stopped it.
    Idle,
    Working,
    Finished,
    Failed,
}

/// What a pane's agent said through its hooks.
#[derive(Debug, Clone)]
pub(super) struct Heard {
    /// Its row in the list; another agent in the pane gets another.
    pub(super) key: Key,
    pub(super) turn: Turn,
    pub(super) since: Instant,
    /// It asked, and has no answer yet. Unlike the mark, looking around in
    /// the question does not end it.
    pub(super) asked: Option<(Question, Instant)>,
}

impl Heard {
    pub(super) fn nothing() -> Self {
        Self {
            key: Key::fresh(),
            turn: Turn::Idle,
            since: Instant::now(),
            asked: None,
        }
    }

    pub(super) fn turn_is(&mut self, turn: Turn) {
        // Working on is no new turn.
        if self.turn != turn || turn != Turn::Working {
            self.turn = turn;
            self.since = Instant::now();
        }
    }

    /// It asks. The same question again (a reminder) stays the same one.
    pub(super) fn asks(&mut self, question: Question) {
        let since = match self.asked.take() {
            Some((old, since)) if old.text() == question.text() => {
                self.asked = Some((old, since));
                return;
            }
            // It has waited for the user since the first.
            Some((_, since)) => since,
            None => Instant::now(),
        };
        self.asked = Some((question, since));
    }
}

/// A program's title without the sign some put before it, which can move
/// while they work.
fn without_sign(title: &str) -> &str {
    title.trim_start_matches(|c: char| c.is_whitespace() || !(c.is_ascii() || c.is_alphanumeric()))
}

/// What a mark says of a pane.
fn marked(a: &Attention) -> State {
    match a.need {
        Need::You => State::Asks,
        Need::Failed => State::Failed,
        Need::Done => State::Finished { seen: false },
    }
}

/// A pane that wants the user: who is in it, and what for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Wanting {
    pub(super) who: String,
    pub(super) state: State,
    pub(super) place: Place,
}

impl Desktop {
    /// Where a pane of this session is.
    pub(super) fn place(&self, pane: PaneId) -> Place {
        Place {
            session: self.session.name.clone(),
            pane,
        }
    }

    /// Tells every window where it is.
    pub(super) fn tell_places(&mut self) {
        let ids: Vec<PaneId> = self.panes.keys().copied().collect();
        for id in ids {
            let place = self.place(id);
            if let Some(PaneKind::App(app)) = self.panes.get_mut(&id).map(|p| &mut p.kind) {
                app.placed(&place);
            }
        }
    }

    /// What the agent CLI in a pane is doing, and since when; `reports`: its
    /// hooks have spoken.
    fn agent_state(p: &Pane, reports: bool) -> (State, Instant) {
        if let Some((_, since)) = &p.heard.asked {
            return (State::Asks, *since);
        }
        let state = match (p.heard.turn, &p.attention) {
            // Its program called, and its hooks have not spoken since: they
            // do not tell of everything it asks.
            (_, Some(a)) if p.noticed && a.need == Need::You => return (State::Asks, a.since),
            _ if !reports => State::Unknown,
            (Turn::Working, _) => State::WORKING,
            (Turn::Finished, mark) => State::Finished {
                seen: mark.is_none(),
            },
            (Turn::Failed, Some(_)) => State::Failed,
            (Turn::Failed, None) | (Turn::Idle, _) => State::Idle,
        };
        (state, p.heard.since)
    }

    /// The row of a pane with an agent CLI in it: its own window, or one its
    /// hooks told of. `last`: the pane's title and row before.
    fn agent_row(&self, p: &Pane, last: Option<&(String, Row)>) -> Option<(String, Row)> {
        if !matches!(p.kind, PaneKind::Term { .. }) {
            return None;
        }
        let hooked = p.hooked.as_ref().filter(|h| h.running);
        let window = p.agent.as_ref();
        let who = hooked
            .map(|h| &h.cli)
            .or_else(|| window.map(|w| &w.preset))?;
        let (state, since) = Self::agent_state(p, hooked.is_some());
        let mut row = Row::new(p.heard.key, Kind::Cli, who, state, since);
        row.account = hooked
            .and_then(|h| h.account.clone())
            .or_else(|| window.and_then(|w| w.account.clone()));
        row.conversation = hooked.and_then(|h| h.conversation.clone());
        row.place = Some(self.place(p.id));
        row.folder = hooked.and_then(|h| h.cwd.clone()).or_else(|| p.cwd.clone());
        row.question = p.heard.asked.as_ref().map(|(q, _)| q.clone());
        let title = p.name.as_ref().unwrap_or(&p.title);
        let title = without_sign(title);
        match last {
            // Masking is work, and a title seldom changes.
            Some((t, r)) if t == title => row.take_title(r),
            _ => row.set_title(title),
        }
        Some((title.to_owned(), row))
    }

    /// Brings this session's part of the list up to date. The server does it
    /// after each turn of its loop: it looks at what is known here, and asks
    /// the system nothing.
    pub fn list_agents(&mut self) {
        let now: Vec<(String, Row)> = self
            .panes
            .values()
            .filter_map(|p| {
                let mut before = self.listed.iter();
                self.agent_row(p, before.find(|(_, r)| r.key == p.heard.key))
            })
            .collect();
        if now != self.listed {
            self.seat.set(now.iter().map(|(_, r)| r.clone()).collect());
            self.listed = now;
        }
    }

    /// Whether the agent whose hooks spoke in `id` still has the terminal
    /// there. Never known on Windows.
    pub(super) fn has_terminal(p: &Pane) -> bool {
        let group = p.hooked.as_ref().filter(|h| h.running);
        let group = group.and_then(|h| h.group);
        match &p.kind {
            PaneKind::Term { pty, .. } => group.is_some() && pty.foreground_group() == group,
            PaneKind::App(_) => false,
        }
    }

    /// The agent CLI in `id` has ended, or no longer has the terminal: what
    /// its hooks said last holds no more. What it finished, or failed at,
    /// stays marked until the user has seen it.
    pub(super) fn agent_left(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let worked = p.heard.turn == Turn::Working;
        let asked = p.heard.asked.is_some();
        p.answering = false;
        p.heard = Heard::nothing();
        if let Some(h) = &mut p.hooked {
            h.running = false;
        }
        // Nobody is there any more to hear the answer.
        if asked && p.attention.take_if(|a| a.need == Need::You).is_some() {
            self.dirty = true;
        }
        if worked {
            self.tell_reviews();
        }
    }

    // ----- to the one that needs the user -----------------------------------

    /// The first that wants the user: the first of the list of agents, in
    /// every session, or a pane of this one whose program is no agent.
    pub(super) fn first_wanting(&self) -> Option<Wanting> {
        let rows = self.opts.agents.rows();
        let agents = rows.iter().filter(|r| r.state.wants_you()).filter_map(|r| {
            let wanting = Wanting {
                who: r.name().to_owned(),
                state: r.state,
                place: r.place.clone()?,
            };
            Some((r.since, wanting))
        });
        let listed = |id: PaneId| {
            let here = self.place(id);
            rows.iter().any(|r| r.place.as_ref() == Some(&here))
        };
        let others = self
            .waiting()
            .into_iter()
            .filter(|(id, _)| !listed(*id))
            .map(|(id, a)| {
                let wanting = Wanting {
                    who: a.who.clone(),
                    state: marked(&a),
                    place: self.place(id),
                };
                (a.since, wanting)
            });
        agents
            .chain(others)
            .min_by(|(a, x), (b, y)| order((x.state, *a), (y.state, *b)))
            .map(|(_, w)| w)
    }

    /// Goes to the agent that needs the user most (`agent.waiting`).
    pub(super) fn jump_to_waiting(&mut self) {
        self.list_agents();
        match self.first_wanting() {
            Some(w) => self.go_to(&w.place),
            None => self.notify(Level::Info, "no agent is waiting"),
        }
    }

    /// Shows a pane, also one of another session: the client goes there.
    pub(super) fn go_to(&mut self, to: &Place) {
        if to.session == self.session.name {
            if let Err(e) = self.bring_to_front(to.pane) {
                self.notify(Level::Warn, e);
            }
        } else if let Some(client) = self.current {
            self.requests.push(SessionRequest::Show {
                client,
                to: to.clone(),
            });
        } else {
            self.notify(Level::Info, format!("it is in the session {}", to.session));
        }
    }

    /// [`Desktop::bring_to_front`] for `client` (moved here from another
    /// session).
    pub fn show_for(&mut self, client: ClientId, pane: PaneId) {
        if !self.enter(client) {
            return;
        }
        if let Err(e) = self.bring_to_front(pane) {
            self.notify(Level::Warn, e);
        }
        self.leave();
    }

    /// Focuses a pane where it can be seen: floating windows that hide most
    /// of a tile are minimized. The command center is one of them, and the
    /// status line shows them.
    pub fn bring_to_front(&mut self, pane: PaneId) -> Result<(), String> {
        self.focus_pane(Some(pane))?;
        let area = self.layout_area();
        let ws = self.session.active_mut();
        let placement = ws.placement(area);
        if let Some((_, tile)) = placement.tiled.iter().find(|(p, _)| *p == pane) {
            let cells = |w: u16, h: u16| u32::from(w) * u32::from(h);
            for f in &placement.floats {
                let hidden = f.outer.intersect(tile);
                if cells(hidden.w, hidden.h) * 2 > cells(tile.w, tile.h) {
                    ws.toggle_minimize(f.pane);
                }
            }
        }
        self.dirty = true;
        Ok(())
    }

    // ----- what comes from the control socket ---------------------------------

    /// Does what a control client asked for. What it sends into a pane whose
    /// program waits for the user's answer does not get there, whichever way
    /// it takes; the error says so. An agent would else answer itself, or
    /// another one.
    pub fn for_control<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> Result<T, String> {
        self.by_control = true;
        let out = f(self);
        self.by_control = false;
        match self.refused.take() {
            Some(why) => Err(why),
            None => Ok(out),
        }
    }

    /// Whether what goes into `id` now comes from the control socket and
    /// could answer a question there: it is dropped then. For every way in.
    /// What the user has begun is theirs to finish: a key can also have been
    /// a stray one, or the first of several.
    pub(super) fn is_refused(&mut self, id: PaneId) -> bool {
        if !self.by_control {
            return false;
        }
        let asks = self.asks(id);
        let Some(p) = self.panes.get(&id).filter(|p| asks || p.answering) else {
            return false;
        };
        let who = p
            .hooked
            .as_ref()
            .map_or_else(|| p.display_name(), |h| h.cli.clone());
        let place = self.place_of(id);
        let why = if asks {
            format!("{who} in {place} waits for the user's answer")
        } else {
            format!("the user is answering {who} in {place}, which has not gone on yet")
        };
        self.refused = Some(format!(
            "{why}, so nothing was typed there: only the user answers"
        ));
        true
    }

    // ----- who gets the keys ----------------------------------------------------

    /// Tells a window that the keys of the served client come to it now:
    /// what is typed next may still be meant for another.
    pub(super) fn tell_focus(&mut self) {
        let ui = &self.ui;
        let over = ui.prompt.is_some()
            || ui.palette.is_some()
            || ui.menu.is_some()
            || ui.search.is_some()
            || ui.hints.is_some()
            || ui.whichkey_full;
        let now = self.focused().filter(|_| !over);
        if self.ui.keys_to == now {
            return;
        }
        self.ui.keys_to = now;
        let pane = now.and_then(|id| self.panes.get_mut(&id));
        if let Some(PaneKind::App(app)) = pane.map(|p| &mut p.kind) {
            app.focused();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_before_a_title_is_not_part_of_it() {
        for (title, without) in [
            ("✳ Fix the login", "Fix the login"),
            ("⠂ Fix the login", "Fix the login"),
            ("Über uns", "Über uns"),
            ("~/project", "~/project"),
            ("◇", ""),
        ] {
            assert_eq!(without_sign(title), without);
        }
    }
}
