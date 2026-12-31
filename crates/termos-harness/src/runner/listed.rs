// SPDX-License-Identifier: GPL-3.0-or-later
//! The plan, and the tasks that run now, in the list of agents
//! ([`termos_core::agents`]).
//!
//! The rows are made from what the window shows. They hold the run's way in
//! only weakly: whoever reads the list keeps no run going.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use termos_core::agents::{
    Act, Agents, Answer, Asks, Key, Kind, Place, Question, Row, Seat, State, Used,
};
use termos_core::app::AppAttention;
use tokio::sync::mpsc;

use super::{Command, Lines, Phase, RunView, TaskState, TaskView};
use crate::line::Line;

/// The tasks' keys, for who says stop.
type Keys = Arc<Mutex<BTreeMap<String, Key>>>;

pub(super) struct Listed {
    seat: Seat,
    keys: Keys,
    now: Mutex<Now>,
    folder: std::path::PathBuf,
}

/// What was written last.
struct Now {
    /// The plan's id: another plan is another row.
    id: String,
    plan: Row,
    said: Option<AppAttention>,
    seen: bool,
    place: Option<Place>,
}

fn plan_row(state: State) -> Row {
    Row::new(Key::fresh(), Kind::Plan, "harness", state, Instant::now())
}

impl Listed {
    pub(super) fn new(
        agents: &Agents,
        tx: &mpsc::UnboundedSender<Command>,
        lines: &Lines,
        folder: &std::path::Path,
    ) -> Self {
        let keys = Keys::default();
        let (tx, known) = (tx.downgrade(), Arc::clone(&keys));
        let lines = Arc::downgrade(lines);
        let seat = agents.seat_with(move |act| {
            let key = match act {
                Act::Stop(key) => key,
                // Of a task's agent, or whether a helper may start. The plan's
                // own questions are not answered from the list.
                Act::Answer(id, answer) => {
                    let lines = lines.upgrade();
                    let all = lines.and_then(|l| Some(l.lock().ok()?.values().cloned().collect()));
                    let all: Vec<Line> = all.unwrap_or_default();
                    return all.iter().any(|l| l.reply(id, answer == Answer::Allow));
                }
            };
            let Some(tx) = tx.upgrade() else {
                return false;
            };
            let task = known
                .lock()
                .ok()
                .and_then(|k| k.iter().find(|(_, k)| **k == key).map(|(id, _)| id.clone()));
            tx.send(Command::Stop(task)).is_ok()
        });
        Self {
            seat,
            keys,
            now: Mutex::new(Now {
                id: String::new(),
                plan: plan_row(State::Idle),
                said: None,
                seen: false,
                place: None,
            }),
            folder: folder.to_owned(),
        }
    }

    pub(super) fn placed(&self, place: &Place, view: &Mutex<RunView>) {
        if let Ok(mut now) = self.now.lock() {
            now.place = Some(place.clone());
        }
        self.write(view);
    }

    pub(super) fn place(&self) -> Option<Place> {
        self.now.lock().ok()?.place.clone()
    }

    pub(super) fn unplaced(&self, view: &Mutex<RunView>) {
        if let Ok(mut now) = self.now.lock() {
            now.place = None;
        }
        self.write(view);
    }

    pub(super) fn seen(&self, view: &Mutex<RunView>) {
        let new = self
            .now
            .lock()
            .is_ok_and(|mut n| !std::mem::replace(&mut n.seen, true));
        if new {
            self.write(view);
        }
    }

    /// Brings the rows up to date. Whoever calls last has read last.
    pub(super) fn write(&self, view: &Mutex<RunView>) {
        let Ok(mut now) = self.now.lock() else {
            return;
        };
        let Ok(v) = view.lock() else {
            return;
        };
        let said = v.attention_of_plan();
        if said != now.said {
            now.said.clone_from(&said);
            now.seen = false;
        }
        let Some(state) = state(&v, said.as_ref(), now.seen) else {
            drop(v);
            self.seat.set(Vec::new());
            return;
        };
        if v.id != now.id {
            now.id.clone_from(&v.id);
            now.plan = plan_row(state);
        }
        let place = now.place.clone();
        let plan = &mut now.plan;
        // Progress alone is no other state.
        if std::mem::discriminant(&state) != std::mem::discriminant(&plan.state) {
            plan.since = Instant::now();
        }
        plan.state = state;
        plan.question = said.filter(|_| state == State::Asks).map(|what| {
            let kind = match v.phase {
                Phase::Review if v.question.is_none() => Asks::Plan,
                _ => Asks::Other,
            };
            let (AppAttention::NeedsYou(text)
            | AppAttention::Failed(text)
            | AppAttention::Done(text)) = what;
            let new = Question::new(kind, &text);
            let same = plan.question.take().filter(|q| q.text() == new.text());
            same.unwrap_or(new)
        });
        if let Some(q) = &v.approval {
            // This one is answered in the list.
            plan.question = Some(q.clone());
        }
        plan.conversation = Some(v.id.clone()).filter(|id| !id.is_empty());
        plan.place.clone_from(&place);
        plan.folder = Some(self.folder.clone());
        if plan.title().is_empty() {
            plan.set_title(&v.goal);
        }
        plan.used = Some(Used {
            tokens: v.tokens().total(),
            cost: (v.spent > 0.0).then_some(v.spent),
        });
        plan.can_stop = matches!(v.phase, Phase::Running | Phase::Paused { .. });
        let mut rows = vec![plan.clone()];
        let running = v.tasks.iter().filter(|t| t.state == TaskState::Running);
        if let Ok(mut keys) = self.keys.lock() {
            keys.retain(|id, _| {
                let mut running = running.clone();
                running.any(|t| t.task.id == *id)
            });
            for t in running {
                let key = *keys.entry(t.task.id.clone()).or_insert_with(Key::fresh);
                rows.push(self.task(key, plan.key, t, place.clone()));
            }
        }
        drop(v);
        self.seat.set(rows);
    }

    fn task(&self, key: Key, plan: Key, t: &TaskView, place: Option<Place>) -> Row {
        let agent = t.agent.as_ref();
        let asks = t.asks.first();
        let since = asks.map(|(_, since)| *since).or(t.started);
        let mut row = Row::new(
            key,
            Kind::Task { plan },
            agent.map_or("harness", |a| a.who),
            asks.map_or(State::WORKING, |_| State::Asks),
            since.unwrap_or_else(Instant::now),
        );
        row.question = asks.map(|(q, _)| q.clone());
        row.account = agent.and_then(|a| a.account.clone());
        row.model = agent.and_then(|a| a.model.clone()).unwrap_or_default();
        row.conversation = agent.and_then(|a| a.session.clone());
        row.place = place;
        row.folder = Some(self.folder.clone());
        row.set_title(&t.task.title);
        row.used = Some(Used {
            tokens: t.tokens.total(),
            cost: t.cost,
        });
        row.can_stop = true;
        row
    }
}

/// What the plan is doing; `None`: there is none.
fn state(v: &RunView, said: Option<&AppAttention>, seen: bool) -> Option<State> {
    Some(match (&v.phase, said) {
        (Phase::Idle, None) => return None,
        (Phase::Planning(_) | Phase::Running, None) => {
            let done = v.tasks.iter().filter(|t| t.state.is_final()).count();
            State::Working {
                progress: (done * 100)
                    .checked_div(v.tasks.len())
                    .and_then(|p| u8::try_from(p).ok()),
            }
        }
        (Phase::Failed(_) | Phase::Finished { .. }, Some(AppAttention::NeedsYou(_)))
            if !v.to_compare() =>
        {
            if seen {
                State::Idle
            } else {
                State::Failed
            }
        }
        (_, Some(AppAttention::NeedsYou(_) | AppAttention::Failed(_))) => State::Asks,
        (_, Some(AppAttention::Done(_))) => State::Finished { seen },
        (_, None) => State::Idle,
    })
}
