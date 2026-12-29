// SPDX-License-Identifier: GPL-3.0-or-later
//! Requests of the agent CLIs that can be answered in the command center
//! (`agent.ask`, [`crate::permission`]).
//!
//! The question of such a request is a [`Held`] of its pane, and the server
//! keeps the hook's request as long as it is there. It goes, and with it the
//! hook, when the user answers or comes to the pane, when the agent goes on,
//! and when either end is gone. The CLI then asks by itself, or has its
//! answer.

use std::time::Instant;

use termos_core::agents::{Act, Answer, Key, Question, QuestionId, Row, State};
use termos_core::ids::PaneId;
use termos_core::input::{KeyCode, KeyEvent};
use termos_term::input::encode_key;

use super::listing::Heard;
use super::{Desktop, Pane, PaneKind, by_hand};
use crate::attention::{AgentEvent, Need};
use crate::permission::{Ask, Hold, note};

/// The CLIs that end their turn at Esc.
const STOPS_AT_ESC: &[&str] = &["claude", "codex", "gemini"];

/// A question whose hook waits for the answer from the list.
#[derive(Debug, Clone)]
pub(super) struct Held {
    question: Question,
    since: Instant,
    /// Who asks it: in one pane it can be a subagent, or another conversation
    /// than the one its row is of by now.
    by: AgentEvent,
    hold: Hold,
}

impl Held {
    fn is(&self, id: QuestionId) -> bool {
        self.question.id() == id
    }

    /// Makes `row` that of who asks this.
    pub(super) fn write_in(&self, row: &mut Row) {
        row.account.clone_from(&self.by.account);
        row.conversation.clone_from(&self.by.conversation);
        row.folder.clone_from(&self.by.cwd);
        row.pid = self.by.pid;
        row.question = Some(self.question.clone());
    }
}

impl Heard {
    /// What the user sees of what it asks: first what can be answered from
    /// the list, then what it asks in its own window. And since when it
    /// waits for the user.
    pub(super) fn open(&self) -> Option<(&Question, Instant)> {
        let own = self.asked.as_ref().map(|(q, since)| (q, *since));
        match (self.held.first(), own) {
            (Some(h), Some((_, since))) => Some((&h.question, h.since.min(since))),
            (Some(h), None) => Some((&h.question, h.since)),
            (None, own) => own,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.asked.is_some() || !self.held.is_empty()
    }

    /// How many questions wait behind the one that is seen.
    pub(super) fn behind(&self) -> usize {
        (self.held.len() + usize::from(self.asked.is_some())).saturating_sub(1)
    }

    /// Its hook waits for the answer.
    pub(super) fn is_held(&mut self, question: Question, ev: &AgentEvent, hold: Hold) {
        self.held.push(Held {
            question,
            since: Instant::now(),
            by: ev.clone(),
            hold,
        });
    }

    /// The user did something in its window that can be the answer: what
    /// still asks says so again there.
    pub(super) fn answered(&mut self) {
        self.asked = None;
        self.held.clear();
        self.unanswered = false;
    }

    /// The program says that no question is on its screen any more. What it
    /// asks only after its hook never was there.
    pub(super) fn leaves_screen(&mut self) {
        let before = self.held.len();
        self.held.retain(|h| h.hold == Hold::First);
        self.unanswered |= self.asked.take().is_some() || self.held.len() < before;
    }

    /// `ev` says that its conversation goes on, or ended: nothing it asked
    /// before is open.
    pub(super) fn goes_on(&mut self, ev: &AgentEvent) {
        self.held.retain(|h| h.by.conversation != ev.conversation);
    }

    /// The hooks of these questions need not wait any more: the CLI asks in
    /// its own window, and there they are open.
    pub(super) fn let_go(&mut self, which: impl Fn(&Held) -> bool) {
        for h in self.held.extract_if(.., |h| which(h)) {
            if self.asked.is_none() {
                self.asked = Some((h.question.shown_only(), h.since));
            }
        }
    }
}

impl Desktop {
    /// An agent CLI in a pane asks for a permission, or something else
    /// (`agent.ask`). It is marked as any question is. The id when the answer
    /// can come from the list: the hook then waits; `room`: it could.
    pub fn agent_asks(&mut self, ask: &Ask, room: bool) -> Result<Option<QuestionId>, String> {
        let pane = ask.pane.ok_or("this one is in no pane")?;
        // The list has no line for a CLI in another window: nobody would see
        // what its hook waits for.
        if !self.is_term(PaneId(pane)) {
            return Err(format!("{} is no terminal", PaneId(pane)));
        }
        let on = room && self.config.agents.answer_from_center;
        let looks = self.is_looked_at(PaneId(pane));
        let ev = ask.event(pane);
        // What an agent has started in one of its commands has no window
        // where it could ask meanwhile, whatever it says of itself.
        let inside = self.panes.get(&PaneId(pane));
        let inside = inside.is_some_and(|p| Self::is_inside(p, &ev));
        let mut question = ask.question();
        let hold = ask.hold.filter(|h| {
            // Nobody could read all of what they allow.
            on && !inside && !question.cut() && (*h == Hold::Beside || !looks)
        });
        if hold.is_some() {
            question = question.answerable(Instant::now().checked_add(ask.limit()));
        }
        let id = question.id();
        self.agent_says(ev, Some((question, hold)))?;
        Ok(hold.map(|_| id))
    }

    /// Whether the keys of a client whose terminal is in front go to `id`.
    fn is_looked_at(&self, id: PaneId) -> bool {
        let shared = self
            .shared
            .map_or(self.session.active_index(), |(shared, ..)| shared);
        let has_keys = |own: Option<usize>| {
            let ws = self.session.workspaces.get(own.unwrap_or(shared));
            ws.and_then(|w| w.focus()) == Some(id)
        };
        let served = self.current.map(|_| &self.ui);
        let mut clients = self.clients.values().chain(served);
        clients.any(|ui| ui.focused && has_keys(ui.own))
    }

    /// The questions whose hooks wait.
    pub fn held(&self) -> impl Iterator<Item = QuestionId> + '_ {
        let panes = self.panes.values();
        let held = panes.clone().flat_map(|p| &p.heard.held);
        let addresses = panes.flat_map(Pane::addresses);
        let held = held.map(|h| h.question.id());
        held.chain(addresses.map(|a| a.question.id()))
    }

    /// Lets go what need not wait any more: the user is where the CLI asks by
    /// itself, or has switched this off.
    pub fn settle_held(&mut self) {
        self.keep_addresses_marked();
        let off = !self.config.agents.answer_from_center;
        let ids: Vec<(PaneId, bool)> = self
            .panes
            .values()
            .filter(|p| !p.heard.held.is_empty())
            .map(|p| (p.id, self.is_looked_at(p.id)))
            .collect();
        for (id, looks) in ids {
            if let Some(p) = self.panes.get_mut(&id) {
                p.heard.let_go(|h| off || (looks && h.hold == Hold::First));
            }
        }
    }

    /// The hook of `id` has waited long enough: the question stays, in the
    /// agent's own window.
    pub fn held_too_long(&mut self, id: QuestionId) {
        for p in self.panes.values_mut() {
            p.heard.let_go(|h| h.is(id));
        }
    }

    /// Nobody waits for the answers to these any more: their hooks were ended,
    /// and with them what was asked.
    pub fn held_no_more(&mut self, is_gone: impl Fn(QuestionId) -> bool) {
        for p in self.panes.values_mut() {
            let before = p.heard.held.len();
            p.heard.held.retain(|h| !is_gone(h.question.id()));
            if p.addresses_over(&is_gone) || p.heard.held.len() != before {
                self.dirty |= unmark(p);
            }
        }
    }

    /// What the user has done to the agents here from the list since the last
    /// time: the answers that can be given, each written down first; or why
    /// something was not done, for whoever did it, in whichever session.
    pub fn take_answers(&mut self) -> Vec<Result<(QuestionId, Answer), String>> {
        let acts: Vec<Act> = self.acts.try_iter().collect();
        let done = acts.into_iter().filter_map(|act| match act {
            Act::Stop(key) => self.stop_agent(key).err().map(Err),
            Act::Answer(id, answer) => {
                let given = self.answer_agent(id, answer);
                Some(given.map(|()| (id, answer)))
            }
        });
        done.collect()
    }

    fn answer_agent(&mut self, id: QuestionId, answer: Answer) -> Result<(), String> {
        if let Some(done) = self.answer_address(id, answer) {
            return done;
        }
        let asks = |p: &&Pane| p.heard.held.iter().any(|h| h.is(id));
        let pane = self.panes.values().find(asks);
        let found = pane.and_then(|p| {
            let held = p.heard.held.iter().find(|h| h.is(id))?;
            let (_, mut row) = self.agent_row(p, None)?;
            held.write_in(&mut row);
            Some((p.id, row))
        });
        let (pane, row) = found.ok_or("that agent no longer waited for your answer")?;
        let written = note(self.opts.launcher.as_deref(), &row, answer);
        let place = self.place_of(pane);
        let Some(p) = self.panes.get_mut(&pane) else {
            return Ok(());
        };
        if let Err(why) = written {
            tracing::warn!("an answer to {} was not written down: {why}", row.who);
            if answer == Answer::Allow {
                p.heard.let_go(|h| h.is(id));
                return Err(format!(
                    "nothing was allowed ({why}): answer {} in {place}",
                    row.who
                ));
            }
        }
        p.heard.held.retain(|h| !h.is(id));
        // Its own question can stand on the screen for a moment still, or for
        // longer when the CLI does not take the answer.
        p.answering = true;
        self.dirty |= unmark(p);
        Ok(())
    }

    /// Whether an agent in `p` that stands so can be stopped: in the middle of
    /// a turn, as far as its hooks or it itself tell. After a call that they
    /// do not know (OSC 9) it may ask something.
    fn is_in_turn(p: &Pane, state: State) -> bool {
        matches!(state, State::Working { .. }) && !p.noticed
    }

    /// The same for the list, which offers it.
    pub(super) fn can_stop(p: &Pane, who: &str, state: State) -> bool {
        Self::is_in_turn(p, state) && STOPS_AT_ESC.contains(&who)
    }

    /// Ends the turn of the CLI with this row, as Esc does in its window. In
    /// a question Esc would be an answer, and at its prompt it could throw
    /// away what is written there.
    fn stop_agent(&mut self, key: Key) -> Result<(), String> {
        let over = || "that agent was not working any more".to_owned();
        let p = self.panes.values().find(|p| p.heard.key == key);
        let works = |p: &&Pane| {
            let hooks = p.hooked.as_ref().is_some_and(|h| h.running);
            Self::is_in_turn(p, Self::agent_state(p, hooks).0)
        };
        let p = p.filter(works).ok_or_else(over)?;
        let id = p.id;
        let esc = match &p.kind {
            PaneKind::Term { vt, .. } => encode_key(KeyEvent::plain(KeyCode::Esc), &vt.modes()),
            PaneKind::App(_) => return Err(over()),
        };
        self.agent_in(id).ok_or_else(over)?;
        if self.driven_by_hand(id) {
            return Err(by_hand::REFUSED.to_owned());
        }
        self.write_quietly(id, esc);
        Ok(())
    }
}

/// Takes the mark of a question away when none is open any more; whether
/// there was one. A program that says so itself takes it back itself: not
/// every CLI does as its hook says.
pub(super) fn unmark(p: &mut Pane) -> bool {
    !p.heard.is_open()
        && p.addresses().next().is_none()
        && !p.reported.is_blocked()
        && p.attention.take_if(|a| a.need == Need::You).is_some()
}
