// SPDX-License-Identifier: GPL-3.0-or-later
//! What the program in a pane says of itself (OSC 7501,
//! [`termos_term::program_status`]), and what that and an agent's hooks come
//! to together.
//!
//! - That it waits for the user, or failed: whichever of the two says so.
//! - That a turn is over: the hooks, also where the program says that it
//!   goes on working. A command an agent started can run for days.
//! - Where no hooks report (an agent on another machine, a build script), the
//!   program alone.
//!
//! It is a claim of the program: shown, never a reason to allow something,
//! and not saved with the session.

use std::time::{Duration, Instant};

use termos_core::agents::{Asks, Note, Question, State as Doing};
use termos_core::ids::PaneId;
use termos_core::proto::ServerMsg;
use termos_term::program_status::{Id, Kind, Message, Record, Records, State};

use super::attend::JUST_NOW;
use super::listing::Turn;
use super::{Desktop, Pane, PaneKind};
use crate::attention::{Attention, Need};
use crate::notify::Level;
use crate::server::SMALL_OUTPUT;

/// A pane's program calls the user at most this often: one that goes back and
/// forth would else fill the screen with toasts.
const PACE: Duration = Duration::from_secs(3);

/// What a pane's programs said and did not take back. No `Debug`: their texts
/// can quote anything.
#[derive(Default)]
pub(super) struct Reported {
    records: Records,
    /// What the records came to when they were last looked at.
    sum: Option<Record>,
    pub(super) said: Option<Said>,
    /// A prompt has come since: nobody is there to take it back.
    over: bool,
    /// It asked and went on, perhaps all in one piece of output.
    went_on: bool,
    /// The mark the pane has because of it.
    marked: Option<Need>,
    /// The programs that had the terminal when a `termos` command among them
    /// asked something: it does so for as long as they have it, whatever else
    /// is said here. It can be killed without an answer, or stopped and go on
    /// later. Windows does not say who has it: there the records count alone.
    waits: Option<u32>,
    /// When the user was last told, and when the next time is due.
    told: Option<Instant>,
    due: Option<Instant>,
}

/// What that comes to, as TermOS shows it.
#[derive(Clone)]
pub(super) struct Said {
    pub(super) state: State,
    pub(super) since: Instant,
    progress: Option<u8>,
    pub(super) who: String,
    /// It is an agent CLI TermOS knows.
    pub(super) is_agent: bool,
    /// Its words: masked, short.
    pub(super) note: Option<Note>,
    pub(super) question: Option<Question>,
}

impl Reported {
    /// `front`: the programs that have the terminal.
    pub(super) fn takes(&mut self, message: Message, front: impl FnOnce() -> Option<u32>) {
        let own = Id::of_a_question();
        match &message {
            Message::Set(Some(id), _) if *id == own => self.waits = front(),
            Message::Clear(Some(id)) if *id == own => self.waits = None,
            _ => {}
        }
        self.change(|r| r.apply(message));
        self.over = false;
    }

    /// A prompt: the program that spoke is gone, or stopped. `front` as in
    /// [`Reported::takes`]: the shell. What it ran in its own place cannot go
    /// on behind it.
    pub(super) fn ended(&mut self, front: Option<u32>) {
        self.change(Records::ended);
        self.over = true;
        self.waits.take_if(|then| Some(*then) == front);
    }

    pub(super) fn reset(&mut self) {
        self.change(Records::clear);
    }

    /// Whether the user is asked something here. `front` as in
    /// [`Reported::takes`].
    pub(super) fn asks(&self, front: impl FnOnce() -> Option<u32>) -> bool {
        match self.waits {
            Some(then) => front() == Some(then) || self.records.asks_besides(&Id::of_a_question()),
            None => self.is_blocked(),
        }
    }

    fn change(&mut self, how: impl FnOnce(&mut Records)) {
        let asks = |r: &Records| r.state() == Some(State::Blocked);
        let asked = asks(&self.records);
        how(&mut self.records);
        self.went_on |= asked && !asks(&self.records);
    }

    /// Whether the shell being in front again would end something.
    pub(super) fn can_end(&self) -> bool {
        !self.over && !self.records.is_empty()
    }

    /// At work, as far as it says how far it is.
    pub(super) fn working(&self) -> Doing {
        Doing::Working {
            progress: self.said.as_ref().and_then(|s| s.progress),
        }
    }

    pub(super) fn is_blocked(&self) -> bool {
        self.said
            .as_ref()
            .is_some_and(|s| s.state == State::Blocked)
    }
}

/// Its title and message, on one line.
fn words(r: &Record) -> String {
    match (&r.title, &r.msg) {
        (Some(t), Some(m)) => format!("{t}: {m}"),
        (t, m) => t.as_ref().or(m.as_ref()).cloned().unwrap_or_default(),
    }
}

impl Desktop {
    /// Who speaks in `id`: the agent TermOS knows there, else `app`, as the
    /// program calls itself, else what it is started as. Not what its work is
    /// called: the name is told where its texts are not. The flag: that agent.
    fn speaker(&self, id: PaneId, app: Option<&String>) -> (String, bool) {
        let hooked = || {
            let h = self.panes.get(&id)?.hooked.as_ref();
            h.filter(|h| h.running).map(|h| h.cli.clone())
        };
        if let Some(agent) = hooked().or_else(|| self.agent_in(id)) {
            return (agent, true);
        }
        let front = || match &self.panes.get(&id)?.kind {
            // `tos status` says it for another.
            PaneKind::Term { pty, .. } => pty
                .foreground_name()
                .filter(|n| !matches!(n.as_str(), "tos" | "termos" | "tos.exe" | "termos.exe")),
            PaneKind::App(_) => None,
        };
        let who = app.cloned().or_else(front);
        (who.unwrap_or_else(|| "a program".to_owned()), false)
    }

    /// Something was said in `id`, or what was said ended: works out what it
    /// comes to now, marks the pane and tells the user.
    pub(super) fn program_said(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let sum = p.reported.records.sum();
        let state = sum.as_ref().map(|s| s.state);
        if std::mem::take(&mut p.reported.went_on) && state != Some(State::Blocked) {
            // It has its answer, also one that no hook tells of; and a hook
            // that still waits for one need not.
            p.heard.leaves_screen();
            p.answering = false;
            if !p.heard.is_open() {
                self.dirty |= p.attention.take_if(|a| a.need == Need::You).is_some();
            }
        }
        if sum == p.reported.sum {
            return;
        }
        // No key's echo: what changes on the screen waits for the next frame,
        // as in a flood of output, or a program could have it drawn all the time.
        self.output_since_render = self.output_since_render.max(SMALL_OUTPUT);
        let old_sum = std::mem::replace(&mut p.reported.sum, sum.clone());
        if let (Some(said), Some(was), Some(is)) = (&mut p.reported.said, &old_sum, &sum) {
            let mut was = was.clone();
            was.progress = is.progress;
            if was == *is {
                said.progress = is.progress;
                return;
            }
        }
        let old = p.reported.said.take();
        let same = state == old.as_ref().map(|o| o.state);
        if !same {
            // What it said before holds no more.
            p.reported.due = None;
            let marked = p.reported.marked.take();
            if !p.heard.is_open() {
                self.dirty |= p.attention.take_if(|a| Some(a.need) == marked).is_some();
            }
            let worked = old.as_ref().is_some_and(|o| o.state == State::Working);
            if worked || matches!(state, Some(State::Working | State::Blocked)) {
                // It has begun with what was sent to it, or had it in the
                // turn that is over now; also where no hook tells of it.
                p.heard.sent = false;
            }
        }
        let Some(now) = sum else {
            return;
        };
        // Looking who has the terminal is work, and what it does changes often.
        let (who, is_agent) = match &old {
            Some(o) if same && old_sum.is_some_and(|s| s.app == now.app) => {
                (o.who.clone(), o.is_agent)
            }
            _ => self.speaker(id, now.app.as_ref()),
        };
        let words = words(&now);
        let note = Note::new(&words);
        let question = (now.state == State::Blocked).then(|| {
            let kind = match now.kind {
                Some(Kind::Permission) => Asks::Permission,
                Some(Kind::Question) => Asks::Question,
                Some(Kind::Auth) => Asks::SignIn,
                None => Asks::Other,
            };
            let new = Question::new(kind, &words);
            // The same one keeps its id.
            old.as_ref()
                .and_then(|o| o.question.clone())
                .filter(|q| (q.kind(), q.text()) == (kind, new.text()))
                .unwrap_or(new)
        });
        let other = old.as_ref().is_none_or(|o| o.note != note);
        let news = Said {
            state: now.state,
            since: old.filter(|_| same).map_or_else(Instant::now, |o| o.since),
            progress: now.progress,
            who,
            is_agent,
            note,
            question,
        };
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.reported.said = Some(news);
        // It ended before a part of its work asked, and the user knows.
        let is_news = p.reported.records.is_news();
        match now.state {
            State::Blocked if !same || other => self.program_needs(id, Need::You),
            State::Error if !same && is_news => {
                p.told = Some((Instant::now(), true));
                self.program_needs(id, Need::Failed);
            }
            // The hooks say it, with the agent's last words.
            State::Done if !same && is_news && p.hooked.as_ref().is_none_or(|h| !h.running) => {
                p.told = Some((Instant::now(), false));
                self.program_needs(id, Need::Done);
            }
            _ => {}
        }
    }

    /// Marks `id` because of what its program said, and tells the user, now
    /// or a little later.
    fn program_needs(&mut self, id: PaneId, need: Need) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let Some(said) = p.reported.said.as_ref() else {
            return;
        };
        let message = said.note.as_ref().map_or("", Note::text);
        self.dirty = true;
        if let Some(a) = p.attention.as_mut().filter(|a| a.need == Need::You) {
            // Its hooks were first, with their words for it, or it goes on
            // waiting: no second toast.
            if need == Need::You {
                if a.message.is_empty() || p.reported.marked == Some(Need::You) {
                    message.clone_into(&mut a.message);
                }
                p.reported.marked = Some(Need::You);
            }
            return;
        }
        p.attention = Some(Attention {
            need,
            since: Instant::now(),
            who: said.who.clone(),
            message: message.to_owned(),
        });
        p.reported.marked = Some(need);
        match p.reported.told {
            Some(t) if t.elapsed() < PACE => p.reported.due = Some(t + PACE),
            _ => self.tell_what_it_said(id),
        }
    }

    /// The toast, the notification and the center's entry of what a program
    /// said, as loud as it is.
    fn tell_what_it_said(&mut self, id: PaneId) {
        let place = self.place_of(id);
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.reported.told = Some(Instant::now());
        let marked = p.reported.marked;
        let Some(a) = p.attention.as_ref().filter(|a| Some(a.need) == marked) else {
            // It was seen in the meantime.
            return;
        };
        let (need, who, message) = (a.need, a.who.clone(), a.message.clone());
        let more = if message.is_empty() {
            String::new()
        } else {
            format!(": {message}")
        };
        match need {
            Need::You => self.call_user(&who, &place, &message),
            Need::Done => self
                .notes
                .record(Level::Info, format!("{who} in {place} finished{more}")),
            Need::Failed => {
                self.notify(Level::Warn, format!("{who} in {place} failed{more}"));
                if self.config.notifications.system {
                    self.outbox.push((
                        None,
                        ServerMsg::Notify {
                            title: format!("{who} failed"),
                            body: format!("in {place}{more}"),
                        },
                    ));
                }
            }
        }
    }

    /// When the next pane's program may call the user again.
    pub(super) fn reports_deadline(&self) -> Option<Instant> {
        self.panes.values().filter_map(|p| p.reported.due).min()
    }

    pub(super) fn reports_timer(&mut self, now: Instant) {
        let due: Vec<PaneId> = self
            .panes
            .iter_mut()
            .filter_map(|(id, p)| p.reported.due.take_if(|d| *d <= now).map(|_| *id))
            .collect();
        for id in due {
            self.tell_what_it_said(id);
        }
    }

    /// The hooks say that a turn failed: whether the program has just said it
    /// too, and the user was told.
    pub(super) fn has_told_failure(p: &Pane) -> bool {
        p.reported.marked == Some(Need::Failed)
            && p.reported.told.is_some_and(|t| t.elapsed() <= JUST_NOW)
    }

    /// Its turn is over, stopped or failed: the program says so, where its
    /// hooks do not.
    pub(super) fn has_stopped(p: &Pane) -> bool {
        p.heard.turn == Turn::Working
            && Self::own_word(p, true).is_some_and(|(doing, _)| doing == Doing::Idle)
    }

    /// What the user has seen goes: what a program that is gone said last, and
    /// which parts of the work failed, where the rest of it goes on.
    pub(super) fn forget_seen_reports(&mut self) {
        let mut goes_on = Vec::new();
        for (id, p) in &mut self.panes {
            let Some(said) = p.reported.said.as_ref().filter(|_| p.attention.is_none()) else {
                continue;
            };
            if p.reported.over {
                p.reported = Reported {
                    told: p.reported.told,
                    waits: p.reported.waits,
                    ..Reported::default()
                };
            } else if said.state == State::Error && p.reported.records.failures_seen() {
                goes_on.push(*id);
            }
        }
        for id in goes_on {
            self.program_said(id);
        }
    }

    /// Whether an agent is in the middle of a turn in one of the panes, as
    /// far as that is to be believed: its hooks say so, or, where they are
    /// silent, an agent CLI that TermOS knows. Any program, or a command that
    /// an agent left running, could else keep the machine awake.
    pub fn agent_works(&self) -> bool {
        self.panes.values().any(|p| {
            let hooks = p.hooked.as_ref().is_some_and(|h| h.running);
            let in_a_turn = if hooks {
                p.heard.turn == Turn::Working
            } else {
                p.reported.said.as_ref().is_some_and(|s| s.is_agent)
            };
            in_a_turn && matches!(Self::agent_state(p, hooks).0, Doing::Working { .. })
        })
    }

    /// What the program in a pane says, where that decides what it is doing
    /// (`hooks`: an agent's hooks have spoken there), and since when.
    pub(super) fn own_word(p: &Pane, hooks: bool) -> Option<(Doing, Instant)> {
        let said = p.reported.said.as_ref()?;
        let mark = p.attention.as_ref().map(|a| a.need);
        let seen = mark.is_none();
        let calls = mark == Some(Need::You);
        // Since the hooks spoke last.
        let later = said.since > p.heard.since;
        let doing = match said.state {
            State::Blocked => Doing::Asks,
            // Of a turn that is over a part may have failed.
            State::Error if !seen && !(hooks && mark == Some(Need::Done)) => Doing::Failed,
            // It called in another way (OSC 9).
            _ if p.noticed && calls => return None,
            State::Working if !hooks => p.reported.working(),
            State::Done if !hooks => Doing::Finished { seen },
            State::Idle | State::Error if !hooks => Doing::Idle,
            // The turn was stopped or failed, or one began without a prompt.
            State::Idle | State::Error if later && p.heard.turn == Turn::Working => Doing::Idle,
            State::Working if later && p.heard.turn == Turn::Idle => p.reported.working(),
            _ => return None,
        };
        Some((doing, said.since))
    }
}
