// SPDX-License-Identifier: GPL-3.0-or-later
//! A run that stops in the middle and goes on (M12f, D-179): at a plan's limit,
//! and after whatever ended TermOS.
//!
//! What a run needs to go on is in its plan's file ([`crate::kept`]), written
//! when something begins or ends. To go on is to run the plan again: what is
//! done stays, a task that somebody began with is given back to them, in the
//! same worktree and conversation, and the rest begins.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use termos_devkit::lock::Held;
use termos_devkit::worktrees::{self, Repo, Store as Trees, Worktree};

use super::{
    Author, BEFORE, Context, Phase, RESULT, Records, RunView, Shared, TaskState, TaskView, Told,
    blocking, nth_name,
};
use crate::backends::{Outcome, Resume};
use crate::kept::{self, Begun, Kept, KeptTask, SetUp, Stand, Start};
use crate::queue::Plans;
use crate::route::{self, Choice};

/// A limit that resets later than this is not waited for without a question.
pub const FAR: i64 = 24 * 3600;
/// A CLI's clock and this one's can differ.
pub(super) const MARGIN: i64 = 30;
/// So often in a row it waits though nothing came of it.
const IN_VAIN: u32 = 3;
/// A clock is looked at again after so long: a computer that slept does not say
/// so, and somebody can set it.
const LOOK: i64 = 600;

/// What a file has that the window does not show.
#[derive(Debug)]
pub(super) struct Keeper {
    plans: Plans,
    /// For as long as this program works on it.
    held: Option<Held>,
    start: Start,
    order: i64,
    created: i64,
    branch: Option<String>,
    base: Option<String>,
    set_up: Option<SetUp>,
    /// It could not be written, which was said.
    lost: bool,
}

/// A slot for it: a harness that keeps nothing has none.
pub(super) type Slot = Option<Arc<Mutex<Option<Keeper>>>>;

impl Keeper {
    pub(super) fn new(plans: Plans, held: Held) -> Self {
        Self {
            order: plans.store().last(),
            plans,
            held: Some(held),
            start: Start::Turn,
            created: kept::now(),
            branch: None,
            base: None,
            set_up: None,
            lost: false,
        }
    }

    pub(super) fn of(plans: Plans, held: Held, k: &Kept) -> Self {
        Self {
            plans,
            held: Some(held),
            start: k.start.clone(),
            order: k.order,
            created: k.created,
            branch: k.branch.clone(),
            base: k.base.clone(),
            set_up: k.set_up.clone(),
            lost: false,
        }
    }
}

fn stand(phase: &Phase) -> Option<Stand> {
    Some(match phase {
        Phase::Running => Stand::Running,
        Phase::Paused {
            until: Some(until),
            waits: true,
            ..
        } => Stand::Waits { until: *until },
        Phase::Paused { why, until, .. } => Stand::Asks {
            why: why.clone(),
            until: *until,
        },
        Phase::Finished { failed } => Stand::Finished { failed: *failed },
        Phase::Idle | Phase::Planning(_) | Phase::Review | Phase::Failed(_) => return None,
    })
}

fn kept_task(t: &TaskView) -> KeptTask {
    let read = t.told.iter().filter(|m| m.read);
    KeptTask {
        task: t.task.clone(),
        state: t.state.clone(),
        result: t.result.clone(),
        by: t.by.clone(),
        backend: t.backend.clone(),
        tokens: t.tokens,
        cost: t.cost,
        estimate: t.estimate,
        tried: t.tried.clone(),
        told: read.map(|m| m.text.clone()).collect(),
        begun: t.begun.clone(),
    }
}

/// The task as a window shows it: nobody works on it now.
fn task_view(k: &KeptTask, route: route::Route) -> TaskView {
    let mut t = TaskView::new(k.task.clone(), route);
    t.state = match &k.state {
        TaskState::Running => TaskState::Waiting,
        s => s.clone(),
    };
    t.result.clone_from(&k.result);
    t.by.clone_from(&k.by);
    t.backend.clone_from(&k.backend);
    (t.tokens, t.cost, t.estimate) = (k.tokens, k.cost, k.estimate);
    t.tried.clone_from(&k.tried);
    t.told = k
        .told
        .iter()
        .map(|text| Told {
            id: 0,
            text: text.clone(),
            read: true,
        })
        .collect();
    t.begun.clone_from(&k.begun);
    t
}

impl RunView {
    /// A kept plan as it goes on, or asks whether it shall.
    pub(super) fn of_kept(ctx: &Context, k: &Kept, phase: Phase) -> Self {
        let tasks: Vec<_> = k.tasks.iter().map(|t| t.task.clone()).collect();
        let routes = super::planned_routes(ctx, &tasks);
        let mut v = Self::fresh(&ctx.config);
        v.id.clone_from(&k.id);
        v.goal.clone_from(&k.goal);
        v.summary.clone_from(&k.summary);
        v.tasks = k
            .tasks
            .iter()
            .zip(routes)
            .map(|(t, r)| task_view(t, r))
            .collect();
        v.spent = k.spent;
        v.waited = k.waited;
        v.asked_by.clone_from(&k.asked_by);
        v.tree.clone_from(&k.worktree);
        v.phase = phase;
        v
    }
}

impl Shared {
    fn keeper<T>(&self, f: impl FnOnce(&mut Keeper) -> T) -> Option<T> {
        let mut slot = self.keeper.as_ref()?.lock().ok()?;
        slot.as_mut().map(f)
    }

    /// From now on the plan has a file. `Err`: another program works on it.
    pub(super) fn begin_keeping(&self, ctx: &Context, id: &str) -> Result<(), String> {
        let (Some(slot), Some(plans)) = (&self.keeper, &ctx.plans) else {
            return Ok(());
        };
        let Ok(mut slot) = slot.lock() else {
            return Ok(());
        };
        if slot.as_ref().is_some_and(|k| k.held.is_some()) {
            return Ok(());
        }
        match plans.store().hold(id) {
            Ok(Some(held)) => {
                *slot = Some(Keeper::new(plans.clone(), held));
                Ok(())
            }
            Ok(None) => Err("another TermOS works on this plan".into()),
            Err(e) => {
                drop(slot);
                self.not_kept(&e);
                Ok(())
            }
        }
    }

    fn not_kept(&self, why: &std::io::Error) {
        tracing::warn!("harness: a plan is not kept: {why}");
        let line = format!("This plan is not kept: it is lost when TermOS ends ({why})");
        self.update(|v| {
            if !v.notes.contains(&line) {
                v.notes.push(line);
            }
        });
    }

    /// Writes the plan's file as things stand.
    pub(super) fn keep(&self) {
        let Some(stand) = self.read(|v| stand(&v.phase)).flatten() else {
            return;
        };
        self.keep_as(stand, None);
    }

    /// The plan is there now. Its file says so before the window does: a command
    /// ends when it sees that a plan is over.
    pub(super) fn becomes(&self, phase: Phase) {
        if let Some(stand) = stand(&phase) {
            self.keep_as(stand, None);
        }
        if let Some(p) = &self.plans {
            p.poke();
        }
        self.update(|v| v.phase = phase);
        self.told_plans();
    }

    /// The conversation `was` has gone on: what it has used so far counts for
    /// whoever takes it up next.
    pub(super) fn went_on(&self, was: &str, out: &Outcome) {
        self.update(|v| {
            for b in v.tasks.iter_mut().filter_map(|t| t.begun.as_mut()) {
                if b.session.as_deref() == Some(was) {
                    b.has_used(out);
                }
            }
        });
        self.keep();
    }

    pub(super) fn keep_as(&self, stand: Stand, start: Option<Start>) {
        if self.keeper.is_none() {
            return;
        }
        let Some(v) = self.read(Clone::clone) else {
            return;
        };
        let over = matches!(stand, Stand::Finished { .. });
        let failed = self.keeper(|k| {
            if let Some(s) = start {
                k.start = s;
            }
            k.held.as_ref()?;
            let kept = Kept {
                version: 1,
                id: v.id.clone(),
                project: self.project.clone(),
                goal: v.goal.clone(),
                summary: v.summary.clone(),
                stand,
                start: k.start.clone(),
                held: None,
                order: k.order,
                created: k.created,
                changed: 0,
                worktree: v.tree.clone(),
                branch: v
                    .worktree
                    .as_ref()
                    .map(|t| t.branch.clone())
                    .or(k.branch.clone()),
                base: k.base.clone(),
                set_up: k.set_up.clone(),
                waited: v.waited,
                spent: v.spent,
                asked_by: v.asked_by.clone(),
                tasks: v.tasks.iter().map(kept_task).collect(),
            };
            let failed = k.plans.store().save(&kept).err();
            if over {
                k.held = None;
            }
            failed.filter(|_| !std::mem::replace(&mut k.lost, true))
        });
        if let Some(Some(e)) = failed {
            self.not_kept(&e);
        }
        self.told_plans();
    }

    /// Whoever shows the plans, or tells of them, looks again.
    pub(super) fn told_plans(&self) {
        if let Some(p) = &self.plans {
            p.changed();
        }
    }

    /// This program does not work on it any more.
    pub(super) fn let_go(&self) {
        self.keeper(|k| k.held = None);
    }

    pub(super) fn base(&self) -> Option<String> {
        self.keeper(|k| k.base.clone()).flatten()
    }

    pub(super) fn set_up(&self) -> Option<SetUp> {
        self.keeper(|k| k.set_up.clone()).flatten()
    }

    pub(super) fn keep_set_up(&self, s: &SetUp) {
        self.keeper(|k| k.set_up = Some(s.clone()));
        self.keep();
    }

    /// Notes who works on a task, for whoever goes on with it.
    pub(super) fn begun(&self, index: usize, f: impl FnOnce(&mut Begun)) {
        self.update(|v| f(v.tasks[index].begun.get_or_insert_default()));
        self.keep();
    }
}

impl Begun {
    /// The conversation as it stands after an attempt.
    pub(super) fn has_used(&mut self, out: &Outcome) {
        if out.session.is_some() {
            self.session.clone_from(&out.session);
        }
        self.tokens = out.session_tokens;
        self.cost = out.session_cost;
        self.limit = out.limit;
        if out.account.is_some() {
            self.account.clone_from(&out.account);
        }
    }
}

/// The backend of who began with it, as they were: with their account, which
/// alone has the conversation. `None`: the settings do not have it any more.
pub(super) fn choice_of(ctx: &Context, b: &Begun) -> Option<Choice> {
    let mut all = route::backends(&ctx.config).into_iter();
    let mut backend = all.find(|x| x.name == b.backend)?;
    if b.account.is_some() {
        backend.account.clone_from(&b.account);
    }
    Some(Choice {
        backend,
        model: b.model.clone(),
    })
}

pub(super) fn resume_of(b: &Begun, instead: String) -> Option<Resume> {
    Some(Resume {
        session: b.session.clone()?,
        account: b.account.clone(),
        tokens: b.tokens,
        cost: b.cost,
        instead,
    })
}

/// Who did the tasks that are done, from the plan's file.
pub(super) fn author_of(ctx: &Context, t: &TaskView) -> Option<Author> {
    let b = t.begun.as_ref().filter(|_| t.state == TaskState::Done)?;
    Some(Author {
        kind: t.task.kind,
        choice: choice_of(ctx, b)?,
        resume: resume_of(b, String::new())?,
    })
}

/// What an agent is told that goes on where it was stopped.
pub(super) fn go_on_prompt(b: &Begun) -> String {
    let why = if b.limit {
        "your plan's usage limit was reached, and has reset"
    } else {
        "TermOS ended while you worked"
    };
    format!(
        "You were stopped in the middle of this task: {why}. The folder is as you left it. Look at what is done already, and finish the task."
    )
}

/// Who can go on when, of the CLIs that a task has to wait for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pause {
    /// "Claude Code".
    pub who: String,
    /// When its limit resets, if it said so (Unix seconds).
    pub until: Option<i64>,
}

impl Pause {
    /// The one that is over first; an unknown end is the last.
    pub(super) fn first(all: impl Iterator<Item = Self>) -> Option<Self> {
        all.min_by_key(|p| p.until.unwrap_or(i64::MAX))
    }
}

/// How the run goes on after these pauses.
pub(super) fn pause_phase(p: Pause, waited: u32, now: i64) -> Phase {
    let until = p.until;
    let near = until.is_some_and(|t| t <= now.saturating_add(FAR));
    let limit = format!("{} reached its plan's limit", p.who);
    let why = match until {
        None => format!("{limit}, and did not say when that resets"),
        Some(_) if waited > IN_VAIN => format!("{limit} {waited} times and got no further"),
        Some(_) => limit,
    };
    Phase::Paused {
        why,
        until,
        waits: near && waited <= IN_VAIN,
    }
}

/// Ends once the clock says `until`.
pub(crate) async fn reaches(until: Option<i64>) {
    let Some(until) = until else {
        return std::future::pending().await;
    };
    loop {
        let left = until.saturating_sub(kept::now());
        let Ok(left) = u64::try_from(left.min(LOOK)) else {
            return;
        };
        if left == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_secs(left)).await;
    }
}

/// The plan's worktrees that somebody left when TermOS ended, but for those that
/// are `wanted`. What an agent had done is kept as when a task fails. What there
/// is to say of that.
pub(super) async fn clear_left(
    store: &Trees,
    repo: &Repo,
    plan: &Worktree,
    wanted: Vec<String>,
) -> Vec<String> {
    let (store, repo, plan) = (store.clone(), repo.clone(), plan.clone());
    let done = blocking(move || {
        let mut said = Vec::new();
        for w in store.list()? {
            let of_plan = w.origin == plan.origin && worktrees::same_path(&w.repo, &repo.root);
            if !of_plan || !w.active() || w.name == plan.name || wanted.contains(&w.name) {
                continue;
            }
            let looks = [BEFORE, RESULT].map(|own| nth_name(&plan.name, own, 0));
            if looks.iter().any(|own| w.name.starts_with(own)) {
                store.forget(&store.discard(&w)?)?;
            } else if let Put::Stays(why) = put_by(&store, &w)? {
                said.push(format!(
                    "The worktree {} of an earlier run stays: {why}",
                    w.name
                ));
            }
        }
        Ok(said)
    });
    done.await
        .unwrap_or_else(|e| vec![format!("A worktree of an earlier run stays: {e}")])
}

/// Puts by what the tasks that are over have left in their worktrees: those that
/// waited when the plan was stopped.
pub(super) async fn put_left(ctx: &Context, shared: &Shared, records: &Records) {
    let names = shared.update(|v| {
        let over = v.tasks.iter_mut().filter(|t| t.state.is_final());
        let left = over.filter_map(|t| t.begun.as_mut()?.worktree.take());
        left.collect::<Vec<String>>()
    });
    let names = names.unwrap_or_default();
    let Some(data) = ctx.data_dir.as_ref().filter(|_| !names.is_empty()) else {
        return;
    };
    let (store, project) = (Trees::new(data, &ctx.config.worktrees), ctx.project.clone());
    let said = blocking(move || {
        let repo = Repo::find(&project)?;
        let mut said = Vec::new();
        for name in names {
            let put = match store.get(Some(&repo), &name) {
                Ok(w) if w.active() => put_by(&store, &w),
                _ => continue,
            };
            match put {
                Ok(Put::Nothing) => {}
                Ok(Put::ToRestore) => said.push(format!(
                    "What a stopped task had done: `termos worktree restore {name}`"
                )),
                Ok(Put::Stays(why)) => said.push(format!("The worktree {name} stays: {why}")),
                Err(e) => said.push(format!("The worktree {name} stays: {e}")),
            }
        }
        Ok(said)
    });
    let said = said
        .await
        .unwrap_or_else(|e| vec![format!("What a stopped task had done is still there: {e}")]);
    for line in said {
        shared.say(records, line);
    }
}

/// What became of the worktree of a task that is not finished.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Put {
    Nothing,
    /// It is gone, and can be brought back with its work.
    ToRestore,
    /// Not all of it can be kept elsewhere: why.
    Stays(String),
}

/// Takes away the worktree of a task that is not finished; what it did can be
/// brought back (`termos worktree restore`). What cannot be committed is not
/// removed.
pub(super) fn put_by(store: &Trees, wt: &Worktree) -> worktrees::Result<Put> {
    if let Err(e) = worktrees::commit_all(wt, "not finished") {
        return Ok(Put::Stays(e.to_string()));
    }
    if !worktrees::checked_out_inside(wt)?.is_empty() {
        return Ok(Put::Stays("there is a repository inside".into()));
    }
    let some = worktrees::moved(wt)?;
    store.discard(wt)?;
    Ok(if some { Put::ToRestore } else { Put::Nothing })
}

/// The worktree `name` with somebody's work, if it is still there.
pub(super) async fn tree_of(store: &Trees, repo: &Repo, name: &str) -> Option<Worktree> {
    let (store, repo, name) = (store.clone(), repo.clone(), name.to_owned());
    let found = blocking(move || store.get(Some(&repo), &name));
    found.await.ok().filter(|w| w.active() && is_there(&w.path))
}

fn is_there(p: &Path) -> bool {
    p.join(".git").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pause(who: &str, until: Option<i64>) -> Pause {
        Pause {
            who: who.into(),
            until,
        }
    }

    #[test]
    fn it_waits_for_what_resets_soon_and_asks_about_the_rest() {
        let now = 1_000_000;
        let waits = |until, waited| match pause_phase(pause("Codex CLI", until), waited, now) {
            Phase::Paused { waits, why, .. } => (waits, why),
            p => panic!("{p:?}"),
        };
        assert!(waits(Some(now + 3600), 1).0);
        assert!(waits(Some(now - 5), 1).0, "it is over");
        assert!(!waits(Some(now + FAR + 1), 1).0);
        assert_eq!(
            waits(None, 1),
            (
                false,
                "Codex CLI reached its plan's limit, and did not say when that resets".into()
            )
        );
        assert!(!waits(Some(now + 60), IN_VAIN + 1).0);
        assert!(!waits(Some(i64::MAX), 1).0);
    }

    #[test]
    fn who_is_free_first_goes_on() {
        let all = [pause("a", None), pause("b", Some(9)), pause("c", Some(5))];
        assert_eq!(Pause::first(all.into_iter()).expect("one").who, "c");
        assert_eq!(Pause::first(std::iter::empty()), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_time_that_has_passed_is_not_waited_for() {
        let at_once = Duration::from_millis(1);
        for until in [0, kept::now()] {
            let reached = tokio::time::timeout(at_once, reaches(Some(until))).await;
            assert!(reached.is_ok());
        }
        assert!(tokio::time::timeout(at_once, reaches(None)).await.is_err());
        let later = reaches(Some(kept::now() + 60));
        assert!(tokio::time::timeout(at_once, later).await.is_err());
    }
}
