// SPDX-License-Identifier: GPL-3.0-or-later
//! The agent CLIs of this session's panes in the list of agents
//! ([`termos_core::agents`]), the way to one of them, and who may type into
//! one that asks.

use std::collections::BTreeMap;
use std::time::Instant;

use termos_core::agents::{Asks, Calm, Key, Kind, Note, Place, Question, Row, State, order};
use termos_core::ids::{ClientId, PaneId};
use termos_wm::workspace::Workspace;

use super::permission::Held;
use super::{Desktop, Pane, PaneKind, PaneStatus, SessionRequest, by_hand};
use crate::attention::{AgentEvent, Attention, Hooked, Need};
use crate::commands::Command;
use crate::notify::Level;
use crate::permission::Hold;
use crate::status::AtWork;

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
    /// A message was sent to it from the control socket since its hooks
    /// spoke: it will begin to work.
    pub(super) sent: bool,
    /// What it asked whose hooks wait for an answer from the list, the oldest
    /// first.
    pub(super) held: Vec<Held>,
    /// A program in the pane said that a question is over, and nobody was seen
    /// to answer it. Any program can say so: until the hooks speak it can
    /// still be there.
    pub(super) unanswered: bool,
}

impl Heard {
    pub(super) fn nothing() -> Self {
        Self {
            key: Key::fresh(),
            turn: Turn::Idle,
            since: Instant::now(),
            asked: None,
            sent: false,
            held: Vec::new(),
            unanswered: false,
        }
    }

    pub(super) fn turn_is(&mut self, turn: Turn) {
        // Working on is no new turn.
        if self.turn != turn || turn != Turn::Working {
            self.turn = turn;
            self.since = Instant::now();
        }
    }

    /// It asks; `hold`: its hook waits for the answer. The same question again
    /// (a reminder) stays the same one.
    pub(super) fn asks(&mut self, question: Question, ev: &AgentEvent, hold: Option<Hold>) {
        if let Some(hold) = hold {
            return self.is_held(question, ev, hold);
        }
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

/// What the terminal around TermOS is told of: an agent, how it stands, what
/// kind of question it has, and where it is (`1:api`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Urgent {
    pub(crate) who: String,
    pub(crate) state: State,
    pub(crate) asks: Option<Asks>,
    pub(crate) place: String,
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
    pub(super) fn agent_state(p: &Pane, reports: bool) -> (State, Instant) {
        let address = p.addresses().next().map(|a| a.since);
        if let Some(since) = p
            .heard
            .open()
            .map(|(_, s)| s)
            .into_iter()
            .chain(address)
            .min()
        {
            return (State::Asks, since);
        }
        if let Some(own) = Self::own_word(p, reports) {
            return own;
        }
        let state = match (p.heard.turn, &p.attention) {
            // Its program called, and its hooks have not spoken since: they
            // do not tell of everything it asks.
            (_, Some(a)) if p.noticed && a.need == Need::You => return (State::Asks, a.since),
            _ if !reports => State::Unknown,
            (Turn::Working, _) => p.reported.working(),
            (Turn::Finished, mark) => State::Finished {
                seen: mark.is_none(),
            },
            (Turn::Failed, Some(_)) => State::Failed,
            (Turn::Failed, None) | (Turn::Idle, _) => State::Idle,
        };
        (state, p.heard.since)
    }

    /// The row of a pane with an agent CLI in it: its own window, or one its
    /// hooks told of; or with a program that says itself what it does.
    /// `last`: the pane's title and row before.
    pub(super) fn agent_row(
        &self,
        p: &Pane,
        last: Option<&(String, Row)>,
    ) -> Option<(String, Row)> {
        if !matches!(p.kind, PaneKind::Term { .. }) {
            return None;
        }
        // Another agent in this pane can have ended, and one still asks.
        let is_there = |h: &&Hooked| h.running || p.heard.is_open();
        let hooked = p.hooked.as_ref().filter(is_there);
        let window = p.agent.as_ref();
        let own = p.reported.said.as_ref();
        let address = p.addresses().next();
        let in_box = p.in_box().filter(|_| address.is_some());
        let who = hooked
            .map(|h| &h.cli)
            .or_else(|| window.map(|w| &w.preset))
            .or_else(|| own.map(|s| &s.who))
            .or_else(|| in_box.map(|b| &b.cli))?;
        let (state, since) = Self::agent_state(p, hooked.is_some());
        let mut row = Row::new(p.heard.key, Kind::Cli, who, state, since);
        row.account = hooked
            .and_then(|h| h.account.clone())
            .or_else(|| window.and_then(|w| w.account.clone()));
        row.conversation = hooked.and_then(|h| h.conversation.clone());
        row.place = Some(self.place(p.id));
        row.pid = hooked.and_then(|h| h.pid);
        // Not the folder it was in before it went to another machine.
        let here = || p.cwd.clone().filter(|_| p.remote.is_none());
        let started = || Some(p.in_box()?.folder.clone());
        row.folder = hooked
            .and_then(|h| h.cwd.clone())
            .or_else(here)
            .or_else(started);
        match (p.heard.held.first(), address, &p.heard.asked) {
            (Some(held), ..) => held.write_in(&mut row),
            (None, Some(a), _) => row.question = Some(a.question.clone()),
            (None, None, Some((q, _))) => row.question = Some(q.clone()),
            (None, None, None) => row.question = own.and_then(|s| s.question.clone()),
        }
        // What it called the user for, where nothing else says what it asks.
        let called = || p.attention.as_ref().filter(|a| a.need == Need::You);
        row.note = match (state, &row.question) {
            (State::Asks, None) => called().and_then(|a| Note::new(&a.message)),
            _ => own.and_then(|s| s.note.clone()),
        };
        // Of the one that is seen `behind` knows, but for an address.
        let more = p.addresses().count();
        row.behind = p.heard.behind() + more.saturating_sub(usize::from(!p.heard.is_open()));
        let known = hooked.is_some() || window.is_some() || own.is_some_and(|s| s.is_agent);
        row.can_stop = known && Self::can_stop(p, who, state);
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
        self.forget_seen_reports();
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
        self.see_who_works();
    }

    /// Who works in this session, for the tabs: the CLIs, TermOS's own agent,
    /// the harness. They are drawn again when that changes.
    fn see_who_works(&mut self) {
        let mut at_work: BTreeMap<PaneId, AtWork> = BTreeMap::new();
        for r in self.opts.agents.rows().iter() {
            if let (State::Working { progress }, Some(at)) = (r.state, &r.place)
                && at.session == self.session.name
            {
                let known = at_work.entry(at.pane).or_default();
                known.progress = known.progress.or(progress);
            }
        }
        if at_work != self.at_work {
            self.at_work = at_work;
            self.dirty = true;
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
        let asked = p.heard.is_open();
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

    /// The work that goes on in a workspace. How far it is only when that is
    /// said of one pane.
    pub(super) fn work_in(&self, ws: &Workspace) -> Option<AtWork> {
        let panes = ws.panes();
        let mut all = panes.iter().filter_map(|p| self.at_work.get(p));
        let first = all.next()?;
        Some(all.next().map_or(*first, |_| AtWork::default()))
    }

    /// What the list says of the agent or the program in each pane of this
    /// session, for `pane.list`: no text of it.
    pub(super) fn listed_states(&self) -> BTreeMap<PaneId, PaneStatus> {
        let now = Instant::now();
        let mut out = BTreeMap::new();
        for r in self.opts.agents.rows().iter() {
            let here = |p: &&Place| p.session == self.session.name;
            if let Some(at) = r.place.as_ref().filter(here) {
                // The most urgent of a plan and its tasks comes first.
                out.entry(at.pane).or_insert_with(|| PaneStatus {
                    state: r.state.word(),
                    asks: r.question.as_ref().map(|q| q.kind().word()),
                    progress: match r.state {
                        State::Working { progress } => progress,
                        _ => None,
                    },
                    seconds: now.saturating_duration_since(r.since).as_secs(),
                });
            }
        }
        out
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
        agents
            .chain(self.unlisted(&rows))
            .min_by(|(a, x), (b, y)| order((x.state, *a), (y.state, *b)))
            .map(|(_, w)| w)
    }

    /// The marked panes of this session whose program is no agent.
    fn unlisted(&self, rows: &[Row]) -> Vec<(Instant, Wanting)> {
        let listed = |id: PaneId| {
            let here = self.place(id);
            rows.iter().any(|r| r.place.as_ref() == Some(&here))
        };
        self.waiting()
            .into_iter()
            .filter(|(id, _)| !listed(*id))
            .map(|(id, a)| {
                let wanting = Wanting {
                    who: a.who.clone(),
                    state: marked(&a),
                    place: self.place(id),
                };
                (a.since, wanting)
            })
            .collect()
    }

    /// The first of this session's agents, and of its panes that want the
    /// user, for the terminal around TermOS: also one that only works. With
    /// since when it is so.
    pub(crate) fn most_urgent(&self) -> Option<(Instant, Urgent)> {
        let rows = self.opts.agents.rows();
        let is_here = |r: &&Row| {
            let place = r.place.as_ref();
            place.is_some_and(|p| p.session == self.session.name)
        };
        let urgent = |who: &str, state: State, asks: Option<Asks>, pane: PaneId| Urgent {
            who: who.to_owned(),
            state,
            asks,
            place: self.place_of(pane),
        };
        let agents = rows
            .iter()
            .filter(is_here)
            .filter(|r| r.state.wants_you() || matches!(r.state, State::Working { .. }))
            .filter_map(|r| {
                let asks = r.question.as_ref().map(Question::kind);
                let pane = r.place.as_ref()?.pane;
                Some((r.since, urgent(r.name(), r.state, asks, pane)))
            });
        let others = self.unlisted(&rows).into_iter();
        let others = others.map(|(t, w)| (t, urgent(&w.who, w.state, None, w.place.pane)));
        agents
            .chain(others)
            .min_by(|(a, x), (b, y)| order((x.state, *a), (y.state, *b)))
    }

    /// Goes to the agent that needs the user most (`agent.waiting`).
    pub(super) fn jump_to_waiting(&mut self) {
        self.list_agents();
        if let Some(w) = self.first_wanting() {
            if w.state == State::Asks && self.is_asked_in_center(&w.place) {
                return self.run(Command::CenterOpen);
            }
            return self.go_to(&w.place);
        }
        // One in the background has no pane.
        let rows = self.opts.agents.rows();
        let text = match rows.iter().find(|r| r.state.wants_you()) {
            Some(r) => format!(
                "{} in the background needs you: see the command center",
                r.name()
            ),
            None => "no agent is waiting".to_owned(),
        };
        self.notify(Level::Info, text);
    }

    /// Whether the agent there asks for an address: its window has no question
    /// on it.
    fn is_asked_in_center(&self, at: &Place) -> bool {
        if at.session == self.session.name {
            let pane = self.panes.get(&at.pane);
            return pane.is_some_and(Pane::asks_only_to_reach);
        }
        let rows = self.opts.agents.rows();
        let row = rows.iter().find(|r| r.place.as_ref() == Some(at));
        row.and_then(|r| r.question.as_ref())
            .is_some_and(|q| q.kind() == Asks::Address)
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
        // They asked to go there.
        self.tell_focus(true);
        self.ui.moved = None;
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
    /// could answer a question there, or only the user types there at all: it
    /// is dropped then. For every way in.
    /// What the user has begun is theirs to finish: a key can also have been
    /// a stray one, or the first of several.
    pub(super) fn is_refused(&mut self, id: PaneId) -> bool {
        if !self.by_control {
            return false;
        }
        if let Some(PaneKind::App(app)) = self.panes.get(&id).map(|p| &p.kind)
            && app.private()
        {
            self.refused = Some(by_hand::PRIVATE.to_owned());
            return true;
        }
        if self.driven_by_hand(id) {
            self.refused = Some(by_hand::REFUSED.to_owned());
            return true;
        }
        let asks = self.asks(id);
        let Some(p) = self.panes.get(&id).filter(|p| Self::is_the_users(p)) else {
            return false;
        };
        let own = p.reported.said.as_ref().filter(|_| p.reported.is_blocked());
        let own = own.map(|s| s.who.clone());
        let hooked = || p.hooked.as_ref().map(|h| h.cli.clone());
        let who = own.or_else(hooked).unwrap_or_else(|| p.display_name());
        let place = self.place_of(id);
        let why = if asks {
            format!("{who} in {place} waits for the user's answer")
        } else if p.heard.unanswered {
            format!("{who} in {place} may still wait for the user's answer")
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
    /// what is typed next may still be meant for another. `by_user`: this
    /// client's own input has brought them there.
    pub(super) fn tell_focus(&mut self, by_user: bool) {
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
        self.ui.moved = (!by_user).then(|| Calm::starts(Instant::now()));
        let pane = now.and_then(|id| self.panes.get_mut(&id));
        if let Some(PaneKind::App(app)) = pane.map(|p| &mut p.kind) {
            app.focused();
        }
    }

    /// `client` was taken here from another session, by whom is not known:
    /// what it types next may be meant for there.
    pub fn was_moved_here(&mut self, client: ClientId) {
        if let Some(ui) = self.clients.get_mut(&client) {
            ui.moved = Some(Calm::starts(Instant::now()));
        }
    }

    /// Whether a key or a click is kept from the terminal `id`: something
    /// else than the user has just brought the keys there, a program through
    /// the control socket perhaps, and its agent asks. Who types on would
    /// answer it. Where nothing is asked, nothing is lost.
    pub(super) fn is_too_soon(&mut self, id: PaneId) -> bool {
        if self.by_control {
            return false;
        }
        let Some(moved) = &mut self.ui.moved else {
            return false;
        };
        if moved.key(Instant::now()) {
            self.ui.moved = None;
            return false;
        }
        if !self.asks(id) {
            return false;
        }
        let place = self.place_of(id);
        self.notify(
            Level::Warn,
            format!("{place} has just come forward and asks something: read it, then press again"),
        );
        true
    }

    /// The program in the terminal `id` got a click. In a pane that had the
    /// keys before, it counts as a key does: it can be the answer. The click
    /// that brings the user there can be one too, but mostly is not.
    pub(super) fn clicked_in(&mut self, id: PaneId) {
        let was_there = self.ui.keys_to == Some(id);
        let Some(p) = self.panes.get_mut(&id).filter(|p| p.heard.is_open()) else {
            return;
        };
        if was_there {
            p.heard.answered();
            p.answering = true;
            self.dirty |= p.attention.take().is_some();
        } else {
            p.heard.let_go(|_| true);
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
