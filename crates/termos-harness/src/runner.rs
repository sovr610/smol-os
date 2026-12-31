// SPDX-License-Identifier: GPL-3.0-or-later
//! The harness: planning, approving and running a plan (D-099, D-100).
//!
//! A [`Harness`] owns a worker thread (its own single-threaded tokio
//! runtime, as agent sessions have) and a shared [`RunView`] that the
//! window and `termos harness run` read. The worker:
//!
//! - **plans:** the planning route's backend, read-only, answers with a
//!   JSON plan ([`crate::plan`]); the plan then waits for approval, unless
//!   it is small enough for `[harness] auto-run`;
//! - **runs:** a task starts when the tasks it depends on are done, up to
//!   `[harness] parallel` at a time. In a git repository (D-113) the plan
//!   gets a worktree and branch of its own, where the project's setup runs
//!   first (`setup`); each task that changes files
//!   runs in a worktree of its own made from that branch, and its changes
//!   are committed, checked (`checked`, D-141) and merged into it when
//!   it finishes (a conflict runs
//!   the task again on top, once; a second stops the plan). Read-only
//!   tasks look at the plan's worktree. The result is reviewed there.
//!   Elsewhere (or with `[harness] worktrees = false`) tasks that change
//!   files run one at a time in the project, after every earlier one;
//! - **routes each task when it starts:** a backend that cannot run, has
//!   spent the plan's API budget, or whose CLI reached its plan limit in
//!   this run is passed over. A CLI that reaches its limit is not used
//!   again in the plan under any account (D-096). A failed attempt falls
//!   back to the next backend (`[harness] fallback`);
//! - **passes results on:** a task's prompt ends with the results of the
//!   tasks it depends on;
//! - **records every hand-off** in a hash-chained audit log
//!   (`harness-<plan>` in the audit folder) and in the command center's
//!   journal.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use termos_ai::audit::{self, AuditLog};
use termos_core::agents::{self, Agents};
use termos_core::app::{AppAttention, AppWaker};
use termos_core::config::Config;
use termos_core::config::agents::SandboxMode;
use termos_core::config::harness::{BackendKind, TaskKind};
use termos_core::journal::{self, Journal};
use termos_devkit::checks::{Done, Outcome as Came};
use termos_devkit::lock::Held;
use termos_devkit::trust::Made;
use termos_devkit::worktrees::{self, Hooks, NewWorktree, Repo, Store, Worktree, WorktreeError};
use tokio::sync::{mpsc, watch};

use crate::backends::{self, ApiContext, Attempt, Outcome, Programs, Progress, Resume};
use crate::checks::{Cache, Policy};
use crate::events::{self, Tokens};
use crate::kept::{Begun, Kept, SetUp, Stand, Start};
use crate::line::{Line, Settled};
use crate::live::{MessageId, Shown};
use crate::plan::{self, Plan, Task};
use crate::queue::Plans;
use crate::route::{self, Availability, Backend, Choice, Route};
use crate::{claude_box, claude_sandbox, kept, own_code};

mod asking;
pub mod best;
mod checked;
mod going_on;
mod handover;
mod listed;
mod setup;

pub use asking::{Answer, Question};
use checked::PlanChecks;
pub use checked::{Checked, Failing};
pub(crate) use going_on::reaches;
pub use going_on::{FAR, Pause};
use going_on::{Keeper, Slot};
use listed::Listed;

/// Everything the harness works with.
#[derive(Clone)]
pub struct Context {
    pub config: Config,
    pub programs: Arc<dyn Programs>,
    /// TermOS's agent, for API backends (`None`: none here).
    pub api: Option<ApiContext>,
    /// Where the audit logs go (`<state>/audit`).
    pub state_dir: PathBuf,
    pub journal: Option<Arc<Journal>>,
    /// The list of agents, for the plan and its tasks while they run.
    pub list: Option<Agents>,
    /// Where plans are kept (`None`: a plan is gone with its window).
    pub plans: Option<Plans>,
    /// The project folder.
    pub project: PathBuf,
    /// TermOS's data folder, where worktrees are recorded (`None`: tasks
    /// edit the project in place).
    pub data_dir: Option<PathBuf>,
    /// What sandbox there is for the project's checks, when that is not to
    /// be looked up.
    pub sandbox: Option<termos_ai::sandbox::Capabilities>,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("project", &self.project)
            .finish_non_exhaustive()
    }
}

/// Where a task is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskState {
    Waiting,
    Running,
    Done,
    Failed(String),
    /// Not run: why.
    Skipped(String),
    Stopped,
}

impl TaskState {
    pub fn is_final(&self) -> bool {
        !matches!(self, Self::Waiting | Self::Running)
    }
}

/// The agent that has a task now, or had it last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtWork {
    /// `claude`, `codex` or `termos`.
    pub who: &'static str,
    pub account: Option<String>,
    pub model: Option<String>,
    /// Its session, once it has said which.
    pub session: Option<String>,
}

/// A task and what happened to it.
#[derive(Debug, Clone)]
pub struct TaskView {
    pub task: Task,
    /// Where it would go now (planned), or went.
    pub route: Route,
    pub state: TaskState,
    /// The backend running it, or that did it ("Claude Code · fixture").
    pub by: Option<String>,
    /// That backend's name (`claude`).
    pub backend: Option<String>,
    pub agent: Option<AtWork>,
    /// Earlier attempts that failed: backend and why.
    pub tried: Vec<String>,
    /// What it did, newest last.
    pub log: VecDeque<String>,
    /// Its answer, or the error.
    pub result: Option<String>,
    pub tokens: Tokens,
    /// US dollars charged (API backends).
    pub cost: Option<f64>,
    /// A CLI's own estimate (not charged under a plan).
    pub estimate: Option<f64>,
    pub session: Option<String>,
    pub started: Option<Instant>,
    pub finished: Option<Instant>,
    /// Its worktree (best-of-N attempts, D-114).
    pub worktree: Option<String>,
    /// What it changed: lines added, removed, files.
    pub changes: Option<(u32, u32, usize)>,
    /// Why its changes are not committed there (best-of-N).
    pub held: Option<String>,
    /// The project's tests, run in its worktree.
    pub check: Option<Check>,
    /// The project's checks on its work, before it was merged (D-141).
    pub checked: Option<Checked>,
    /// Whether its agent can be told something now.
    pub listens: bool,
    /// What its agent asks for, the oldest first, and since when.
    pub asks: Vec<(agents::Question, Instant)>,
    /// What the user told it.
    pub told: Vec<Told>,
    /// Who began with it, to go on after a pause; of a task that is done, whose
    /// conversation it is.
    pub begun: Option<Begun>,
    /// It waits for a plan's limit.
    pub pause: Option<Pause>,
}

/// Something the user told an agent at work.
#[derive(Clone, PartialEq, Eq)]
pub struct Told {
    pub id: MessageId,
    pub text: String,
    /// It has read it.
    pub read: bool,
}

impl std::fmt::Debug for Told {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Told")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// The project's test task, run on an attempt (best-of-N).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub result: CheckResult,
    pub command: String,
    /// The end of what it printed.
    pub output: String,
    /// The run whose whole output is kept (`read_output`).
    pub log: Option<String>,
}

impl Check {
    /// Where all of its output is, for an agent (`read_output`).
    pub fn whole(&self) -> String {
        self.log
            .as_ref()
            .map(|id| format!(" (whole output: run {id})"))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckResult {
    Passed,
    Failed,
    /// The runner found none, and says so.
    NoTests,
}

impl CheckResult {
    /// "passed", for "Tests passed".
    pub fn word(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::NoTests => "not found",
        }
    }
}

impl TaskView {
    pub(crate) fn new(task: Task, route: Route) -> Self {
        Self {
            task,
            route,
            state: TaskState::Waiting,
            by: None,
            backend: None,
            agent: None,
            tried: Vec::new(),
            log: VecDeque::new(),
            result: None,
            tokens: Tokens::default(),
            cost: None,
            estimate: None,
            session: None,
            started: None,
            finished: None,
            worktree: None,
            changes: None,
            held: None,
            check: None,
            checked: None,
            listens: false,
            asks: Vec::new(),
            told: Vec::new(),
            begun: None,
            pause: None,
        }
    }

    /// It was merged though the checks fail because of it.
    pub fn failing(&self) -> bool {
        self.checked.as_ref().is_some_and(|c| !c.failing.is_empty())
    }

    /// How long it ran (or has been running).
    pub fn elapsed(&self, now: Instant) -> Option<Duration> {
        let start = self.started?;
        Some(
            self.finished
                .unwrap_or(now)
                .saturating_duration_since(start),
        )
    }

    fn note(&mut self, line: String) {
        if self.log.len() >= 200 {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }
}

/// Where the harness is.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// Waiting for a goal.
    Idle,
    /// The planner is at work (on this backend).
    Planning(String),
    /// A plan waits for approval.
    Review,
    Running,
    /// It stopped in the middle and is kept.
    Paused {
        why: String,
        /// When it goes on, or could (Unix seconds).
        until: Option<i64>,
        /// It goes on by itself then; else the user has to say so.
        waits: bool,
    },
    /// The plan ran: how many tasks failed or did not run.
    Finished {
        failed: usize,
    },
    /// Planning failed.
    Failed(String),
}

/// What the window shows.
#[derive(Debug, Clone)]
pub struct RunView {
    pub phase: Phase,
    /// The plan's id (its audit log is `harness-<id>`).
    pub id: String,
    pub goal: String,
    pub summary: String,
    pub tasks: Vec<TaskView>,
    /// API dollars spent on this plan.
    pub spent: f64,
    /// Who planned it.
    pub planner: Option<String>,
    /// The planner's answer when it was not a plan.
    pub raw_plan: Option<String>,
    /// What the user has to know about the settings and the run as a whole.
    /// They only get more while it runs.
    pub notes: Vec<String>,
    /// The plan's worktree, where its result is (D-113).
    pub worktree: Option<PlanTree>,
    /// Best-of-N: the tasks are attempts at one prompt (D-114).
    pub best: bool,
    /// The attempt kept; the others' worktrees are gone.
    pub kept: Option<usize>,
    /// All checks on the plan's branch at the end (D-141).
    pub checked: Option<Checked>,
    /// They run now.
    pub checking: bool,
    /// The command of the project's setup that runs now.
    pub setting_up: Option<String>,
    /// The work was merged, or left in the folder, without any check of
    /// TermOS's.
    pub unchecked: bool,
    /// The run waits for the user's answer ([`Harness::answer`]).
    pub question: Option<Question>,
    /// The window asks whether the project's own commands may run, before
    /// there is a plan ([`Harness::asks_trust`]).
    pub asks_trust: bool,
    /// How often in a row it waited for a limit and got no further.
    pub waited: u32,
    /// The agent that asked for it (`delegate_task`).
    pub asked_by: Option<String>,
    /// Whether that helper may start, while the user is asked.
    pub approval: Option<agents::Question>,
    /// The name of its worktree, in an earlier run of it too.
    pub(crate) tree: Option<String>,
    /// Bumped on every change.
    pub generation: u64,
}

/// The worktree a plan's changes are merged into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanTree {
    pub name: String,
    pub branch: String,
    pub path: PathBuf,
}

impl RunView {
    pub(crate) fn new() -> Self {
        Self {
            phase: Phase::Idle,
            id: String::new(),
            goal: String::new(),
            summary: String::new(),
            tasks: Vec::new(),
            spent: 0.0,
            planner: None,
            raw_plan: None,
            notes: Vec::new(),
            worktree: None,
            best: false,
            kept: None,
            checked: None,
            checking: false,
            setting_up: None,
            unchecked: false,
            question: None,
            asks_trust: false,
            waited: 0,
            asked_by: None,
            approval: None,
            tree: None,
            generation: 0,
        }
    }

    /// The plan as it stands (after the user's edits).
    pub fn plan(&self) -> Plan {
        Plan {
            goal: self.goal.clone(),
            summary: self.summary.clone(),
            tasks: self.tasks.iter().map(|t| t.task.clone()).collect(),
        }
    }

    /// An empty view for a new plan, with what there is to say about the
    /// settings.
    fn fresh(config: &Config) -> Self {
        Self {
            notes: settings_notes(config),
            ..Self::new()
        }
    }

    /// Whether what the plan merged fails the project's checks: the whole of
    /// it at the end; where that says nothing of a check (it was stopped, or
    /// could not run), one of its tasks.
    pub fn failing(&self) -> bool {
        let at_end = |step: &str| {
            let mut all = self.checked.iter().flat_map(|c| &c.steps);
            all.any(|d| d.step == step && has_run(d))
        };
        self.checked.as_ref().is_some_and(|c| !c.failing.is_empty())
            || self
                .merged()
                .flat_map(|c| &c.failing)
                .any(|f| !at_end(&f.done.step))
    }

    /// The attempts at one prompt are there, and none is kept yet.
    fn to_compare(&self) -> bool {
        self.phase == Phase::Finished { failed: 0 } && self.best && self.kept.is_none()
    }

    /// What it wants the user for.
    pub fn attention(&self) -> Option<AppAttention> {
        let asks = || {
            let t = self.tasks.iter().find(|t| !t.asks.is_empty())?;
            let what = format!("{} asks for permission", t.task.id);
            Some(AppAttention::NeedsYou(what))
        };
        self.attention_of_plan().or_else(asks)
    }

    /// The same without its tasks, which have rows of their own in the list of
    /// agents.
    fn attention_of_plan(&self) -> Option<AppAttention> {
        let you = |m: String| Some(AppAttention::NeedsYou(m));
        if self.asks_trust {
            return you("asks about what this project brings".into());
        }
        if self.approval.is_some() {
            let who = self.asked_by.as_deref().unwrap_or("an agent");
            return you(format!(
                "{who} asks for this helper: answer in the command center"
            ));
        }
        let n = self.tasks.len();
        match &self.phase {
            _ if self.question.is_some() => {
                you("asks whether this project's commands may run without a sandbox".into())
            }
            // It is about to be asked about.
            Phase::Review if self.asked_by.is_some() => None,
            Phase::Review => {
                let tasks = if n == 1 { "task" } else { "tasks" };
                you(format!("a plan of {n} {tasks} waits for you"))
            }
            _ if self.to_compare() => you("the attempts are ready to compare".into()),
            Phase::Finished { failed: 0 } if self.failing() => {
                you(format!("{} finished, but the checks fail", all_tasks(n)))
            }
            Phase::Finished { failed: 0 } => {
                let but = self.not_checked().map(|n| format!(", {n}"));
                Some(AppAttention::Done(format!(
                    "{} finished{}",
                    all_tasks(n),
                    but.unwrap_or_default()
                )))
            }
            Phase::Finished { failed } => you(format!("{failed} of {n} tasks did not finish")),
            Phase::Failed(why) => you(why.lines().next().unwrap_or_default().to_owned()),
            Phase::Paused {
                why, waits: false, ..
            } => you(format!(
                "a plan stopped in the middle: {why}. Shall it go on?"
            )),
            Phase::Idle | Phase::Planning(_) | Phase::Running | Phase::Paused { .. } => None,
        }
    }

    /// The checks on what the tasks have merged.
    fn merged(&self) -> impl Iterator<Item = &Checked> {
        let done = self.tasks.iter().filter(|t| t.state == TaskState::Done);
        done.filter_map(|t| t.checked.as_ref())
    }

    /// What is missing from the checks of a finished plan, in a word or two
    /// for the line that says it is done; `None` when all of them ran.
    pub fn not_checked(&self) -> Option<&'static str> {
        if self.unchecked {
            return Some("unchecked");
        }
        let (some, all) = match &self.checked {
            Some(c) => (c.steps.iter().any(has_run), c.steps.iter().all(has_run)),
            // The user stopped the plan before, or there was no worktree for
            // them.
            None => (false, self.merged().next().is_none()),
        };
        match (some, all) {
            (_, true) => None,
            (true, false) => Some("not all checks ran"),
            (false, false) => Some("no check ran on the result"),
        }
    }

    pub fn tokens(&self) -> Tokens {
        let mut t = Tokens::default();
        for v in &self.tasks {
            t.add(v.tokens);
        }
        t
    }
}

/// Whether a check says something of the code.
fn has_run(d: &Done) -> bool {
    !matches!(d.outcome, Came::Stopped | Came::NotRun(_))
}

/// What the window asks the worker.
#[derive(Debug)]
enum Command {
    Plan(String),
    Run,
    Stop(Option<String>),
    /// One prompt to several backends (D-114).
    Best(String, Vec<(String, usize)>),
    /// Keep one attempt; the others go.
    Keep(usize),
    /// To [`RunView::question`].
    Answer(Answer),
    /// A paused plan: now.
    GoOn,
    /// A paused plan: when its time has come.
    Wait,
    /// A paused plan: not now. It stays in the list of plans.
    Leave,
    /// Keeps the plan under review for later.
    Queue(Start),
    /// Runs the plan under review, which an agent asked for, once the user has
    /// said yes to this within that time (`None`: they need not).
    Help(Shown, Option<Duration>),
}

/// The window's (or the command line's) end of the harness.
#[derive(Clone)]
pub struct Harness {
    pub view: Arc<Mutex<RunView>>,
    ctx: Arc<Context>,
    tx: mpsc::UnboundedSender<Command>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    listed: Option<Arc<Listed>>,
    lines: Lines,
    keeper: Slot,
}

impl std::fmt::Debug for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Harness")
    }
}

/// The parts the worker and the tasks share.
#[derive(Clone)]
struct Shared {
    view: Arc<Mutex<RunView>>,
    waker: Arc<Mutex<Option<AppWaker>>>,
    listed: Option<Arc<Listed>>,
    lines: Lines,
    keeper: Slot,
    plans: Option<Plans>,
    project: PathBuf,
}

/// The lines to the tasks of this run, by their ids (D-176).
type Lines = Arc<Mutex<BTreeMap<String, Line>>>;

impl Shared {
    fn update<T>(&self, f: impl FnOnce(&mut RunView) -> T) -> Option<T> {
        let out = self.view.lock().ok().map(|mut v| {
            let out = f(&mut v);
            v.generation += 1;
            out
        });
        if let Some(l) = &self.listed {
            l.write(&self.view);
        }
        if let Ok(w) = self.waker.lock()
            && let Some(w) = w.as_ref()
        {
            w.wake();
        }
        out
    }

    fn read<T>(&self, f: impl FnOnce(&RunView) -> T) -> Option<T> {
        self.view.lock().ok().map(|v| f(&v))
    }

    /// Lines to these tasks, for as long as their run lasts.
    fn open_lines<'a>(&self, ctx: &Context, tasks: impl Iterator<Item = &'a Task>) -> OpenLines {
        // Only where somebody can see a question, and the agent's program can put
        // one.
        let somebody = ctx.list.is_some() && ctx.api.as_ref().is_some_and(|a| a.helper.is_some());
        let limit = Duration::from_secs(ctx.config.harness.ask_minutes * 60);
        let talk = ctx.config.harness.talk;
        let new = tasks
            .filter(|_| talk)
            .map(|t| (t.id.clone(), Line::new(somebody.then_some(limit))));
        if let Ok(mut l) = self.lines.lock() {
            *l = new.collect();
        }
        OpenLines(Arc::clone(&self.lines))
    }

    fn line(&self, task: &str) -> Option<Line> {
        self.lines.lock().ok()?.get(task).cloned()
    }

    /// The task is over: what its agent was told and never read.
    fn hang_up(&self, task: &str) {
        let line = self.lines.lock().ok().and_then(|mut l| l.remove(task));
        let left = line.map(|l| l.left().len()).unwrap_or_default();
        self.update(|v| {
            if let Some(t) = v.tasks.iter_mut().find(|t| t.task.id == task) {
                t.listens = false;
                t.asks.clear();
                if left > 0 {
                    t.note(match left {
                        1 => "it ended before it read what you told it last".to_owned(),
                        n => format!("it ended before it read the last {n} things you told it"),
                    });
                }
            }
        });
    }

    /// Tells the user something about the run as a whole, once, and keeps it
    /// in the audit log.
    fn say(&self, records: &Records, line: String) {
        let new = self.update(|v| {
            let new = !v.notes.contains(&line);
            if new {
                v.notes.push(line.clone());
            }
            new
        });
        if new == Some(true) {
            records.note(line);
        }
    }
}

/// Hangs up when the run is over.
struct OpenLines(Lines);

impl Drop for OpenLines {
    fn drop(&mut self) {
        if let Ok(mut l) = self.0.lock() {
            l.clear();
        }
    }
}

impl Harness {
    /// Starts the worker.
    pub fn start(ctx: Context) -> std::io::Result<Self> {
        let view = RunView::fresh(&ctx.config);
        Self::with(ctx, view, None)
    }

    /// Takes up a kept plan, which nobody else works on (`held`): one that
    /// waited goes on by itself, one that was cut off asks first.
    pub fn pick_up(ctx: Context, kept: &Kept, held: Held) -> std::io::Result<Self> {
        let asks = |why: &str, until| Phase::Paused {
            why: why.to_owned(),
            until,
            waits: false,
        };
        let phase = match &kept.stand {
            Stand::Waits { until } => Phase::Paused {
                why: "it waits for a plan's limit".into(),
                until: Some(*until),
                waits: true,
            },
            Stand::Queued => Phase::Paused {
                why: "its turn has come".into(),
                until: Some(0),
                waits: true,
            },
            Stand::Running => asks("TermOS ended while it ran", None),
            Stand::Asks { why, until } => asks(why, *until),
            Stand::Finished { failed } => Phase::Finished { failed: *failed },
        };
        let keeper = ctx.plans.clone().map(|p| Keeper::of(p, held, kept));
        let view = RunView::of_kept(&ctx, kept, phase);
        let h = Self::with(ctx, view, keeper)?;
        if kept.stand == Stand::Running {
            // Whoever reads the file sees that it does not run.
            h.shared().keep();
        }
        Ok(h)
    }

    fn with(ctx: Context, view: RunView, keeper: Option<Keeper>) -> std::io::Result<Self> {
        let ctx = Arc::new(ctx);
        let keeper = ctx.plans.is_some().then(|| Arc::new(Mutex::new(keeper)));
        let view = Arc::new(Mutex::new(view));
        let waker: Arc<Mutex<Option<AppWaker>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::unbounded_channel();
        let lines = Lines::default();
        let listed = ctx
            .list
            .as_ref()
            .map(|a| Arc::new(Listed::new(a, &tx, &lines, &ctx.project)));
        let shared = Shared {
            view: Arc::clone(&view),
            waker: Arc::clone(&waker),
            listed: listed.clone(),
            lines: Arc::clone(&lines),
            keeper: keeper.clone(),
            plans: ctx.plans.clone(),
            project: ctx.project.clone(),
        };
        // For the list of agents.
        shared.update(|_| ());
        let worker_ctx = Arc::clone(&ctx);
        let me = tx.downgrade();
        std::thread::Builder::new()
            .name("termos-harness".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        shared.update(|v| v.phase = Phase::Failed(format!("cannot start: {e}")));
                        return;
                    }
                };
                // Tasks run on this thread: TermOS's agent sessions are
                // not `Send`.
                let local = tokio::task::LocalSet::new();
                rt.block_on(local.run_until(worker(worker_ctx, shared, rx, me)));
            })?;
        Ok(Self {
            view,
            ctx,
            tx,
            waker,
            listed,
            lines,
            keeper,
        })
    }

    /// This program goes on with a paused plan now.
    pub fn go_on(&self) {
        let _ = self.tx.send(Command::GoOn);
    }

    /// A paused plan goes on by itself when its time has come.
    pub fn wait(&self) {
        let _ = self.tx.send(Command::Wait);
    }

    /// A paused plan stays as it is, in the list of plans.
    pub fn leave(&self) {
        let _ = self.tx.send(Command::Leave);
    }

    /// Approves the plan under review for later (`start`).
    pub fn queue(&self, start: Start) {
        let _ = self.tx.send(Command::Queue(start));
    }

    /// Where its window is, if it has one.
    pub fn place(&self) -> Option<agents::Place> {
        self.listed.as_ref()?.place()
    }

    /// Runs the helper under review once the user has said yes to `shown`.
    pub(crate) fn help(&self, shown: Shown, limit: Option<Duration>) {
        let _ = self.tx.send(Command::Help(shown, limit));
    }

    /// Its window is gone; it goes on without one.
    pub fn unplaced(&self) {
        if let Ok(mut g) = self.waker.lock() {
            *g = None;
        }
        if let Some(l) = &self.listed {
            l.unplaced(&self.view);
        }
    }

    pub fn set_waker(&self, w: AppWaker) {
        if let Ok(mut g) = self.waker.lock() {
            *g = Some(w);
        }
    }

    fn shared(&self) -> Shared {
        Shared {
            view: Arc::clone(&self.view),
            waker: Arc::clone(&self.waker),
            listed: self.listed.clone(),
            lines: Arc::clone(&self.lines),
            keeper: self.keeper.clone(),
            plans: self.ctx.plans.clone(),
            project: self.ctx.project.clone(),
        }
    }

    /// Tells the agent of a task something while it works. It reads it as soon
    /// as it can; [`TaskView::told`] says when.
    pub fn tell(&self, task: &str, text: &str) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("there is nothing to say".into());
        }
        let line = self.lines.lock().ok().and_then(|l| l.get(task).cloned());
        let line = line.ok_or("only a task of a running plan can be told something")?;
        self.shared()
            .update(|v| {
                let t = v.tasks.iter_mut().find(|t| t.task.id == task);
                let t = t.filter(|t| !t.state.is_final());
                let t = t.ok_or("that task is over")?;
                // Under the lock: it must not be read before it is there.
                let id = line.tell(text);
                t.told.push(Told {
                    id,
                    text: text.to_owned(),
                    read: false,
                });
                t.note(format!("you: {}", events::one_line(text, 200)));
                Ok(())
            })
            .unwrap_or(Err("the plan is gone"))
            .map_err(str::to_owned)
    }

    /// Answers what an agent asks for: only for a person's key or click.
    pub fn allow(&self, question: agents::QuestionId, yes: bool) -> Result<(), agents::Gone> {
        let list = self.ctx.list.as_ref().ok_or(agents::Gone)?;
        let answer = if yes {
            agents::Answer::Allow
        } else {
            agents::Answer::Deny
        };
        list.answer(question, answer)
    }

    /// The window's pane, for the list of agents.
    pub fn placed(&self, place: &agents::Place) {
        if let Some(l) = &self.listed {
            l.placed(place, &self.view);
        }
    }

    /// The user has looked at what [`RunView::attention`] says.
    pub fn seen(&self) {
        if let Some(l) = &self.listed {
            l.seen(&self.view);
        }
    }

    /// The window asks about the project's own commands, or has its answer
    /// ([`Harness::trust`]).
    pub fn asks_trust(&self, asks: bool) {
        self.shared().update(|v| v.asks_trust = asks);
    }

    pub fn project(&self) -> &Path {
        &self.ctx.project
    }

    pub fn config(&self) -> &Config {
        &self.ctx.config
    }

    /// What the project would run by itself, and the user's answer: asked
    /// before the first plan, which a CLI may make (D-131).
    pub fn trust(&self) -> termos_devkit::trust::Check {
        termos_devkit::trust::check(self.ctx.data_dir.as_deref(), &self.ctx.project)
    }

    /// What the project has for agents, when some backend here would be told of
    /// it, and the user's answer: the question after [`Harness::trust`].
    pub fn rules(&self) -> Option<termos_devkit::trust::Check> {
        let found = termos_core::rules::ForAgents::find(&self.ctx.project);
        let trusted = found.is_empty() || self.trust().allowed();
        crate::backends::passes(&self.ctx.config, trusted, &found).then(|| {
            let data = self.ctx.data_dir.as_deref();
            termos_devkit::trust::for_agents(data, &self.ctx.project, &found.what())
        })
    }

    /// Keeps the user's answer to [`Harness::trust`] or [`Harness::rules`].
    pub fn set_trust(
        &self,
        check: &termos_devkit::trust::Check,
        trusted: bool,
    ) -> Result<(), String> {
        match &self.ctx.data_dir {
            Some(d) => check.save(d, trusted).map_err(|e| e.to_string()),
            None => Err("there is nowhere to keep the answer".into()),
        }
    }

    /// Makes a plan for `goal` (replacing one not yet run).
    pub fn plan(&self, goal: &str) {
        let _ = self.tx.send(Command::Plan(goal.trim().to_owned()));
    }

    /// Uses `plan` as it is (`termos harness run --plan`), for review.
    pub fn load(&self, plan: Plan) -> Result<(), String> {
        self.load_for(plan, None)
    }

    /// `who`: the agent that asks for it ([`crate::helper`]). It is never seen
    /// without that.
    pub(crate) fn load_for(&self, plan: Plan, who: Option<&str>) -> Result<(), String> {
        plan.check(self.ctx.config.harness.max_tasks)
            .map_err(|e| e.to_string())?;
        let routes = planned_routes(&self.ctx, &plan.tasks);
        self.shared().update(|v| {
            *v = RunView::fresh(&self.ctx.config);
            v.id = termos_ai::history::new_id();
            v.asked_by = who.map(str::to_owned);
            v.goal.clone_from(&plan.goal);
            v.summary.clone_from(&plan.summary);
            v.tasks = plan
                .tasks
                .into_iter()
                .zip(routes)
                .map(|(t, r)| TaskView::new(t, r))
                .collect();
            v.phase = Phase::Review;
        });
        Ok(())
    }

    /// Runs the plan under review.
    pub fn run(&self) {
        let _ = self.tx.send(Command::Run);
    }

    /// Best-of-N: `prompt` to each backend of `spec` ([`best::parse_spec`]),
    /// each in a worktree of its own (D-114).
    pub fn best(&self, prompt: &str, spec: Vec<(String, usize)>) {
        let _ = self.tx.send(Command::Best(prompt.trim().to_owned(), spec));
    }

    /// Answers [`RunView::question`].
    pub fn answer(&self, a: Answer) {
        let _ = self.tx.send(Command::Answer(a));
    }

    /// Keeps attempt `index` of a best-of-N run; the others' worktrees go.
    pub fn keep(&self, index: usize) {
        let _ = self.tx.send(Command::Keep(index));
    }

    /// Stops one task (`Some(id)`) or the whole run.
    pub fn stop(&self, task: Option<&str>) {
        let _ = self.tx.send(Command::Stop(task.map(str::to_owned)));
    }

    /// Changes the plan under review; the routes are worked out again.
    /// Refused (with why) when the result is not a valid plan.
    pub fn edit(&self, f: impl FnOnce(&mut Plan)) -> Result<(), String> {
        let mut plan = self
            .shared()
            .read(|v| (v.phase == Phase::Review).then(|| v.plan()))
            .flatten()
            .ok_or("only a plan waiting to run can be changed")?;
        f(&mut plan);
        plan.check(self.ctx.config.harness.max_tasks)
            .map_err(|e| e.to_string())?;
        let routes = planned_routes(&self.ctx, &plan.tasks);
        self.shared().update(|v| {
            v.tasks = plan
                .tasks
                .into_iter()
                .zip(routes)
                .map(|(t, r)| TaskView::new(t, r))
                .collect();
        });
        Ok(())
    }

    /// Forgets the plan.
    pub fn clear(&self) {
        let busy = self
            .shared()
            .read(|v| {
                matches!(
                    v.phase,
                    Phase::Planning(_) | Phase::Running | Phase::Paused { .. }
                )
            })
            .unwrap_or(false);
        if !busy {
            self.shared()
                .update(|v| *v = RunView::fresh(&self.ctx.config));
        }
    }
}

/// Settings that point at nothing.
fn settings_notes(config: &Config) -> Vec<String> {
    route::unknown_names(config)
        .into_iter()
        .map(|n| format!("[harness] names `{n}`, which is not a backend"))
        .collect()
}

/// The CLIs that reached their plan's limit in this run, and when that resets
/// (Unix seconds), where they said so.
type Limits = BTreeMap<String, Option<i64>>;

/// The end of the limit that this one has reached; `None`: it can work.
fn limit_of(limits: &Limits, b: &Backend) -> Option<Option<i64>> {
    let until = *limits.get(kind_key(b.kind))?;
    (!until.is_some_and(|t| t <= kept::now())).then_some(until)
}

/// What blocks a backend now.
struct Live<'a> {
    ctx: &'a Context,
    /// CLIs that reached their plan limit in this run.
    exhausted: &'a Limits,
    spent: f64,
    /// For a task that changes files.
    writes: bool,
}

fn kind_key(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Claude => "claude",
        BackendKind::Codex => "codex",
        BackendKind::Api => "api",
    }
}

impl Availability for Live<'_> {
    fn unavailable(&self, b: &Backend) -> Option<String> {
        match b.kind {
            BackendKind::Claude | BackendKind::Codex => {
                if limit_of(self.exhausted, b).is_some() {
                    return Some(
                        "it reached its plan's limit in this run (TermOS does not switch accounts by itself)"
                            .into(),
                    );
                }
                let program = match self.ctx.programs.cli(b.kind, b.account.as_deref()) {
                    Ok(p) => p,
                    Err(e) => return Some(e),
                };
                let h = &self.ctx.config.harness;
                if (b.kind != BackendKind::Claude || h.claude_box == SandboxMode::Off)
                    && let Some(why) = program.not_outside()
                {
                    return Some(why);
                }
                if b.kind != BackendKind::Claude {
                    return None;
                }
                if h.claude_box == SandboxMode::Required
                    && let Some(why) = claude_box::why_not(
                        &program,
                        &claude_box::Wanted::of(h),
                        Some(&self.ctx.project),
                        false,
                    )
                {
                    return Some(claude_box::required(&why));
                }
                (self.writes && h.claude_sandbox == SandboxMode::Required)
                    .then(|| claude_sandbox::available(&program).err())
                    .flatten()
                    .map(|why| claude_sandbox::required(&why))
            }
            BackendKind::Api => {
                if self.ctx.api.is_none() {
                    return Some("TermOS's agent is not available here".into());
                }
                let provider = b.provider.as_deref().unwrap_or(&b.name);
                if !self.ctx.config.agents.providers.contains_key(provider) {
                    return Some(format!(
                        "no provider named {provider} in [agents.providers]"
                    ));
                }
                let budget = self.ctx.config.harness.budget_usd;
                (budget > 0.0 && self.spent >= budget).then(|| {
                    format!("the plan's API budget (${budget:.2}, [harness] budget-usd) is spent")
                })
            }
        }
    }
}

/// Where each task would go if the plan ran now.
fn planned_routes(ctx: &Context, tasks: &[Task]) -> Vec<Route> {
    let all = route::backends(&ctx.config);
    let none = Limits::new();
    tasks
        .iter()
        .map(|t| {
            route::route(
                &ctx.config.harness,
                &all,
                t.kind,
                t.backend.as_deref(),
                &Live {
                    ctx,
                    exhausted: &none,
                    spent: 0.0,
                    writes: t.kind.writes(),
                },
            )
        })
        .collect()
}

/// Where the tasks that change files would go first.
fn writers(ctx: &Context, tasks: &[Task]) -> Vec<(TaskKind, Choice)> {
    planned_routes(ctx, tasks)
        .into_iter()
        .zip(tasks)
        .filter(|(_, t)| t.kind.writes())
        .filter_map(|(r, t)| Some((t.kind, r.choices.into_iter().next()?)))
        .collect()
}

/// The commands tasks that change files may run: the settings' and
/// [`project_commands`].
pub fn allowed_commands(config: &Config, project: &Path, trusted: bool) -> Vec<String> {
    let mut out: Vec<String> = config.harness.allow_commands.clone();
    out.extend(project_commands(config, project, trusted));
    out.sort();
    out.dedup();
    out
}

/// The project's own part of them: its build, test, lint, check and format
/// tasks (the repository's own `[tasks]` only when it is `trusted`, D-131).
/// They run the code that agents write, so not without a sandbox unless the
/// user said yes.
pub fn project_commands(config: &Config, project: &Path, trusted: bool) -> Vec<String> {
    let mut out = Vec::new();
    if config.harness.allow_project_tasks
        && let Ok(Some(p)) = termos_devkit::tasks::find_as(project, trusted)
    {
        use termos_devkit::tasks::Kind;
        for (name, task) in &p.tasks {
            if matches!(Kind::of(name), None | Some(Kind::Run)) {
                continue;
            }
            let shape = termos_ai::policy::classify(&task.command);
            // As words, which TermOS's agent compares, and as written,
            // which Claude Code does.
            for seg in shape.segments.into_iter().chain(shape.written) {
                out.push(seg.clone());
                // Not `make test deploy`, which runs `deploy` too.
                if termos_devkit::tasks::takes_arguments(&seg) {
                    out.push(format!("{seg} *"));
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// A task's prompt: its own, what plan it belongs to, and the results it
/// depends on.
fn task_prompt(goal: &str, project: &Path, task: &Task, inputs: &[(String, String)]) -> String {
    let mut p = task.prompt.clone();
    p.push_str(&format!(
        "\n\nThis is task {} ({}) of a plan for: {goal}\nProject folder: {}\n",
        task.id,
        task.kind.name(),
        project.display()
    ));
    if !task.kind.writes() {
        p.push_str("Do not change any files.\n");
    }
    if task.kind == TaskKind::Review {
        // What is found goes back to the author, once (D-141).
        p.push_str(
            "Number what you find, the worst first, each with its file and line. End with a line `Findings: N`, N being how many have to be fixed (0 for none).\n",
        );
    }
    if !inputs.is_empty() {
        p.push_str("\nResults of the tasks this one builds on:\n");
        for (head, result) in inputs {
            let short: String = result.chars().take(1500).collect();
            let cut = if result.chars().count() > 1500 {
                " […]"
            } else {
                ""
            };
            p.push_str(&format!("- {head}: {short}{cut}\n"));
        }
    }
    p
}

/// The worker: one command at a time; a run listens for stops.
async fn worker(
    ctx: Arc<Context>,
    shared: Shared,
    mut rx: mpsc::UnboundedReceiver<Command>,
    me: mpsc::WeakUnboundedSender<Command>,
) {
    let hold = || {
        // From here on it is there without its window.
        if let (Some(plans), Some(tx)) = (&ctx.plans, me.upgrade()) {
            plans.hold(Harness {
                view: Arc::clone(&shared.view),
                ctx: Arc::clone(&ctx),
                tx,
                waker: Arc::clone(&shared.waker),
                listed: shared.listed.clone(),
                lines: Arc::clone(&shared.lines),
                keeper: shared.keeper.clone(),
            });
        }
    };
    let paused = |v: &RunView| matches!(v.phase, Phase::Paused { .. });
    if shared.read(paused) == Some(true) {
        hold();
    }
    loop {
        let until = shared.read(|v| match v.phase {
            Phase::Paused {
                until, waits: true, ..
            } => until,
            _ => None,
        });
        let until = until.flatten();
        let cmd = tokio::select! {
            cmd = rx.recv() => cmd,
            () = going_on::reaches(until), if until.is_some() => Some(Command::GoOn),
        };
        let Some(cmd) = cmd else { return };
        match cmd {
            Command::Plan(goal) => {
                let busy = shared
                    .read(|v| matches!(v.phase, Phase::Running | Phase::Paused { .. }))
                    .unwrap_or(true);
                if busy || goal.is_empty() {
                    continue;
                }
                let start = make_plan(&ctx, &shared, &goal).await;
                if start {
                    execute(&ctx, &shared, &mut rx, &hold).await;
                }
            }
            Command::Run => {
                let ready = shared
                    .read(|v| v.phase == Phase::Review && !v.tasks.is_empty())
                    .unwrap_or(false);
                if ready {
                    execute(&ctx, &shared, &mut rx, &hold).await;
                }
            }
            Command::GoOn => {
                if shared.read(paused) == Some(true) {
                    execute(&ctx, &shared, &mut rx, &hold).await;
                }
            }
            Command::Wait => {
                shared.update(|v| {
                    if let Phase::Paused { waits, until, .. } = &mut v.phase {
                        *waits = until.is_some();
                    }
                });
                shared.keep();
            }
            Command::Leave => {
                if shared.read(paused) == Some(true) {
                    leave(&ctx, &shared);
                }
            }
            Command::Queue(start) => queue(&ctx, &shared, &mut rx, start).await,
            Command::Help(shown, limit) => {
                if may_help(&ctx, &shared, &mut rx, &shown, limit).await {
                    execute(&ctx, &shared, &mut rx, &hold).await;
                }
            }
            Command::Stop(None) if shared.read(paused) == Some(true) => {
                give_up(&ctx, &shared).await;
            }
            Command::Best(prompt, spec) => {
                let busy = shared
                    .read(|v| {
                        matches!(
                            v.phase,
                            Phase::Running | Phase::Planning(_) | Phase::Paused { .. }
                        )
                    })
                    .unwrap_or(true);
                if !busy && !prompt.is_empty() {
                    best::run(&ctx, &shared, &mut rx, prompt, spec).await;
                }
            }
            Command::Keep(i) => best::keep(&ctx, &shared, i).await,
            Command::Stop(_) | Command::Answer(_) => {}
        }
    }
}

/// The plan is not this program's any more; its file stays.
fn leave(ctx: &Context, shared: &Shared) {
    shared.let_go();
    let id = shared.read(|v| v.id.clone()).unwrap_or_default();
    // Before the window shows it: a command may end then.
    if let Some(p) = &ctx.plans {
        p.put_off(&id);
    }
    shared.update(|v| *v = RunView::fresh(&ctx.config));
}

/// Keeps the plan under review for its turn, once what a run would ask is
/// answered: nobody may be there then.
async fn queue(
    ctx: &Arc<Context>,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Command>,
    start: Start,
) {
    let Some(plans) = &ctx.plans else { return };
    let ready = |v: &RunView| (v.phase == Phase::Review).then(|| (v.id.clone(), v.plan().tasks));
    let Some((id, tasks)) = shared.read(ready).flatten() else {
        return;
    };
    let said = asking::settle(ctx, shared, rx, writers(ctx, &tasks), checked(ctx, &tasks)).await;
    if said.is_none() {
        return;
    }
    if let Err(why) = shared.begin_keeping(ctx, &id) {
        shared.update(|v| v.notes.push(why));
        return;
    }
    let records = open_records(ctx, shared, &id);
    records.note("approved, and kept for later".into());
    shared.keep_as(Stand::Queued, Some(start));
    shared.let_go();
    plans.poke();
    shared.update(|v| *v = RunView::fresh(&ctx.config));
}

/// Whether the helper may start. Without a yes it is over.
async fn may_help(
    ctx: &Context,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Command>,
    shown: &Shown,
    limit: Option<Duration>,
) -> bool {
    /// Its line, beside those of tasks.
    const APPROVAL: &str = "";
    let (id, who) = shared
        .read(|v| (v.id.clone(), v.asked_by.clone().unwrap_or_default()))
        .unwrap_or_default();
    let records = open_records(ctx, shared, &id);
    records.note(format!(
        "{who} asks for a helper: {}",
        events::masked_line(&shown.text, 300)
    ));
    let Some(limit) = limit else {
        records.note("allowed by [harness] helpers".into());
        return true;
    };
    let line = Line::new(Some(limit).filter(|l| !l.is_zero() && ctx.list.is_some()));
    if let Ok(mut l) = shared.lines.lock() {
        l.insert(APPROVAL.into(), line.clone());
    }
    let own = shared.clone();
    let show = move |p: Progress| {
        own.update(|v| match p {
            Progress::Asks(q) => v.approval = Some(*q),
            _ => v.approval = None,
        });
        own.told_plans();
    };
    let stopped = async {
        loop {
            if matches!(rx.recv().await, Some(Command::Stop(None)) | None) {
                return;
            }
        }
    };
    let settled = tokio::select! {
        s = line.ask(Some(shown), &show) => Some(s),
        () = stopped => None,
    };
    if let Ok(mut l) = shared.lines.lock() {
        l.remove(APPROVAL);
    }
    let why = match settled {
        Some(Settled::Allowed) => {
            records.note("you said yes".into());
            return true;
        }
        Some(Settled::Unanswered) => format!(
            "the user did not answer within {} minutes",
            limit.as_secs().div_ceil(60)
        ),
        Some(Settled::NotAsked(why)) => format!("the user could not be asked: {why}"),
        Some(Settled::Refused) | Some(Settled::Withdrawn) | None => "the user said no".into(),
    };
    records.note(format!("it does not start: {why}"));
    if let Some(p) = &ctx.plans {
        p.refuse(&id, &why);
    }
    shared.update(|v| *v = RunView::fresh(&ctx.config));
    false
}

/// The user does not want the rest of a paused plan.
async fn give_up(ctx: &Arc<Context>, shared: &Shared) {
    let id = shared.read(|v| v.id.clone()).unwrap_or_default();
    // An agent that is still at work there first.
    if let Err(why) = end_left(ctx, &id).await {
        shared.becomes(stuck(why));
        return;
    }
    let records = open_records(ctx, shared, &id);
    records.note("stopped by the user".into());
    shared.update(|v| {
        let left = v.tasks.iter_mut().filter(|t| !t.state.is_final());
        for t in left {
            t.state = TaskState::Stopped;
            t.pause = None;
        }
    });
    going_on::put_left(ctx, shared, &records).await;
    let failed = shared.read(|v| {
        let failed = v.tasks.iter().filter(|t| t.state != TaskState::Done);
        failed.count()
    });
    shared.becomes(Phase::Finished {
        failed: failed.unwrap_or(0),
    });
    if let Some(p) = &ctx.plans {
        p.release(&id);
    }
}

/// Ends the agents that an earlier run of the plan has left: two must not work in
/// one folder. `Err`: some are still there.
async fn end_left(ctx: &Context, id: &str) -> Result<(), String> {
    let Some(plans) = &ctx.plans else {
        return Ok(());
    };
    let (store, id) = (plans.store().clone(), id.to_owned());
    let ended = tokio::task::spawn_blocking(move || crate::left::end(&store, &id));
    ended.await.unwrap_or(Ok(()))
}

/// The tasks of a plan, when all of them are done.
pub(crate) fn all_tasks(n: usize) -> String {
    match n {
        1 => "its task".into(),
        n => format!("all {n} tasks"),
    }
}

/// The plan cannot go on now, and says why.
fn stuck(why: String) -> Phase {
    Phase::Paused {
        why,
        until: None,
        waits: false,
    }
}

/// Whether TermOS checks the work of these tasks.
fn checked(ctx: &Context, tasks: &[Task]) -> bool {
    let h = &ctx.config.harness;
    // Without a worktree nothing is checked, so there is nothing to ask.
    h.checks && h.worktrees && tasks.iter().any(|t| t.kind.writes())
}

/// Opens the plan's audit log (continuing it: planning and running
/// write to the same chain).
fn open_records(ctx: &Context, shared: &Shared, id: &str) -> Records {
    let mut lost = None;
    let log = match AuditLog::open(&audit::dir(&ctx.state_dir), &format!("harness-{id}")) {
        Ok(mut l) => {
            if l.head() == audit::GENESIS {
                let _ = l.append(audit::Event::Session {
                    profile: "harness".into(),
                    provider: "harness".into(),
                    model: String::new(),
                    workspace: ctx.project.display().to_string(),
                    sandbox: "each backend's own".into(),
                });
            }
            Some(Arc::new(Mutex::new(l)))
        }
        Err(e) => {
            lost = Some(e);
            None
        }
    };
    let out = Records {
        log,
        shared: shared.clone(),
        journal: ctx.journal.clone(),
        plan: id.to_owned(),
        told: Arc::default(),
    };
    if let Some(e) = lost {
        out.lost(&e);
    }
    out
}

/// Where the hand-off records go.
#[derive(Clone)]
struct Records {
    log: Option<Arc<Mutex<AuditLog>>>,
    /// To tell the user where that fails.
    shared: Shared,
    journal: Option<Arc<Journal>>,
    plan: String,
    /// The lines like [`claude_box::network::QUIET`] that were said.
    told: Arc<Mutex<BTreeSet<String>>>,
}

/// One hand-off: a task, the backend it went to and what came of it.
struct Handoff<'a> {
    task: &'a str,
    kind: TaskKind,
    /// The backend's name, model and account (empty when none).
    backend: &'a str,
    model: &'a str,
    account: &'a str,
}

impl Handoff<'_> {
    fn of<'a>(
        task: &'a str,
        kind: TaskKind,
        c: &'a Choice,
        account: Option<&'a str>,
    ) -> Handoff<'a> {
        Handoff {
            task,
            kind,
            backend: &c.backend.name,
            model: c.model.as_deref().unwrap_or(""),
            account: account.or(c.backend.account.as_deref()).unwrap_or(""),
        }
    }
}

impl Records {
    /// Writes a hand-off to the audit log and the journal.
    fn write(&self, h: &Handoff<'_>, outcome: &str, detail: &str) {
        let detail = termos_ai::redact::Redactor::new().text(&events::one_line(detail, 300));
        if let Some(l) = &self.log
            && let Ok(mut l) = l.lock()
            && let Err(e) = l.append(audit::Event::Handoff {
                task: h.task.to_owned(),
                task_kind: h.kind.name().to_owned(),
                backend: h.backend.to_owned(),
                model: h.model.to_owned(),
                account: h.account.to_owned(),
                outcome: outcome.to_owned(),
                detail,
            })
        {
            self.lost(&e);
        }
        if let Some(j) = &self.journal {
            j.record(journal::Event::Handoff {
                plan: self.plan.clone(),
                task: h.task.to_owned(),
                task_kind: h.kind.name().to_owned(),
                backend: h.backend.to_owned(),
                model: h.model.to_owned(),
                outcome: outcome.to_owned(),
            });
        }
    }

    fn note(&self, text: String) {
        if let Some(l) = &self.log
            && let Ok(mut l) = l.lock()
        {
            let _ = l.append(audit::Event::Note { text });
        }
    }

    /// The audit log cannot be written. Said once.
    fn lost(&self, why: &dyn std::fmt::Display) {
        const LOST: &str = "Not all of this plan is in its audit log";
        tracing::warn!("harness: cannot write the audit log: {why}");
        self.shared.update(|v| {
            if !v.notes.iter().any(|n| n.starts_with(LOST)) {
                v.notes
                    .push(format!("{LOST}, which cannot be written: {why}"));
            }
        });
    }
}

/// How the project's checks run in a checkout of it: `dir` is the project's
/// folder there.
fn checks_policy(
    ctx: &Context,
    dir: &Path,
    env: Vec<(String, String)>,
    cache: &Cache,
    limit: Duration,
) -> Policy {
    let api = ctx.api.as_ref();
    Policy {
        env,
        helper: api.and_then(|a| a.helper.clone()),
        hide: api.and_then(|a| a.record_dir.clone()).into_iter().collect(),
        caps: ctx.sandbox.clone(),
        ..Policy::new(dir, ctx.data_dir.as_deref(), &ctx.state_dir, cache, limit)
    }
}

/// A folder an agent works in.
#[derive(Clone, Copy)]
struct Place<'a> {
    folder: &'a Path,
    /// What the project's setup made there.
    made: Option<&'a Made>,
}

impl<'a> Place<'a> {
    /// One without a setup of TermOS's.
    fn plain(folder: &'a Path) -> Self {
        Self { folder, made: None }
    }
}

/// What an attempt is about, besides who makes it.
struct Go<'a> {
    index: Option<usize>,
    task_id: &'a str,
    kind: TaskKind,
    prompt: String,
    /// Where it works: the project, or a worktree.
    at: Place<'a>,
    /// Goes on with this conversation.
    resume: Option<Resume>,
    stop: watch::Receiver<bool>,
    /// It is the task's own agent, not the author of what a review is about.
    own: bool,
}

/// What the user said about the project's rules for agents.
fn rules_answer(ctx: &Context) -> Option<bool> {
    let c = termos_devkit::trust::for_agents(ctx.data_dir.as_deref(), &ctx.project, "");
    c.items[0].answer
}

/// An attempt at a task of this kind in `project`, without its prompt.
fn attempt_for(
    ctx: &Context,
    project: &Path,
    choice: &Choice,
    kind: TaskKind,
    trusted: bool,
) -> Attempt {
    let h = &ctx.config.harness;
    let writes = kind.writes();
    let only = |commands: Vec<String>| if writes { commands } else { Vec::new() };
    Attempt {
        choice: choice.clone(),
        prompt: String::new(),
        writes,
        project: project.to_owned(),
        commands: only(h.allow_commands.clone()),
        project_commands: only(project_commands(&ctx.config, project, trusted)),
        // As for the checks: it is the same code (D-140).
        unsandboxed_commands: termos_devkit::trust::unsandboxed_checks(
            ctx.data_dir.as_deref(),
            &ctx.project,
        )
        .allowed(),
        claude_sandbox: claude_sandbox::Wanted::of(h),
        claude_box: claude_box::Wanted::of(h),
        trusted,
        rules: rules_answer(ctx),
        resume: None,
        timeout: Duration::from_secs(h.task_minutes.max(1) * 60),
        line: None,
        door: None,
        kept: None,
    }
}

/// One attempt on one backend; what it cost counts.
async fn one_attempt(
    ctx: &Arc<Context>,
    shared: &Shared,
    records: &Records,
    choice: &Choice,
    go: Go<'_>,
) -> Outcome {
    let (index, task_id, kind, project) = (go.index, go.task_id, go.kind, go.at.folder);
    let own = go.own;
    let progress_shared = shared.clone();
    let (progress_records, progress_id) = (records.clone(), task_id.to_owned());
    let progress: Arc<dyn Fn(Progress) + Send + Sync> = Arc::new(move |p| {
        if let Progress::Note(t) = &p {
            // The same for every run, and seldom anybody has to do something.
            if t.starts_with(claude_box::network::QUIET)
                && let Ok(mut told) = progress_records.told.lock()
                && !told.insert(t.clone())
            {
                return;
            }
            // It can quote what a CLI said.
            let t = termos_ai::redact::Redactor::new().notice(t);
            progress_records.note(format!("{progress_id}: {t}"));
        }
        let line = match p {
            Progress::Tool { name, detail } if detail.is_empty() => format!("· {name}"),
            Progress::Tool { name, detail } => format!("· {name} {detail}"),
            Progress::Text(t) => format!("  {t}"),
            Progress::Note(t) => t,
            Progress::Listens(yes) => {
                if let Some(i) = index {
                    progress_shared.update(|v| v.tasks[i].listens = yes);
                }
                return;
            }
            Progress::Read(id) => {
                if let Some(i) = index {
                    progress_shared.update(|v| {
                        let told = v.tasks[i].told.iter_mut().find(|t| t.id == id);
                        let text = told.map(|t| {
                            t.read = true;
                            events::one_line(&t.text, 80)
                        });
                        if let Some(text) = text {
                            v.tasks[i].note(format!("it has read: {text}"));
                        }
                    });
                }
                return;
            }
            Progress::Asks(q) => {
                if let Some(i) = index {
                    progress_shared.update(|v| v.tasks[i].asks.push((*q, Instant::now())));
                    progress_shared.told_plans();
                }
                return;
            }
            Progress::Settled(id) => {
                if let Some(i) = index {
                    progress_shared.update(|v| v.tasks[i].asks.retain(|(q, _)| q.id() != id));
                }
                return;
            }
            Progress::Started { session, account } => {
                if let Some(i) = index {
                    progress_shared.update(|v| {
                        if let Some(a) = &mut v.tasks[i].agent {
                            a.session = Some(session.clone());
                            a.account.clone_from(&account);
                        }
                    });
                    if own {
                        progress_shared.begun(i, |b| {
                            b.session = Some(session);
                            b.account = account;
                        });
                    }
                }
                return;
            }
        };
        if let Some(i) = index {
            progress_shared.update(|v| v.tasks[i].note(line));
        }
    });
    // In the folder it starts in, just before: an earlier task may
    // have added a hook there (D-131).
    let none = Made::default();
    let made = go.at.made.unwrap_or(&none);
    let trust = termos_devkit::trust::check_made(ctx.data_dir.as_deref(), project, made);
    let trusted = trust.allowed();
    if !trusted {
        let why = if trust.unanswered() {
            "you have not been asked about what it runs now"
        } else {
            "you said no"
        };
        let line =
            format!("without the project's own hooks, servers and tasks: {why} (`termos trust`)");
        records.note(format!("{task_id}: {line}"));
        shared.update(|v| match index {
            Some(i) => v.tasks[i].note(line),
            None if !v.notes.contains(&line) => v.notes.push(line),
            None => {}
        });
    }
    let attempt = Attempt {
        prompt: go.prompt,
        resume: go.resume.clone(),
        // Who makes the plan is not talked with: there is no task yet.
        line: index.and_then(|_| shared.line(task_id)),
        kept: ctx.plans.as_ref().zip(index).and_then(|(p, _)| {
            let id = shared.read(|v| v.id.clone())?;
            Some((p.store().clone(), id))
        }),
        ..attempt_for(ctx, project, choice, kind, trusted)
    };
    let mut out = backends::run(
        &attempt,
        ctx.programs.as_ref(),
        ctx.api.as_ref(),
        progress,
        go.stop,
    )
    .await;
    // Claude Code's estimate runs on over a session: here only this
    // attempt's part of it counts.
    if let (Some(all), Some(before)) = (out.estimate, &go.resume)
        && out.session.as_ref() == Some(&before.session)
    {
        out.estimate = Some((all - before.cost.unwrap_or(0.0)).max(0.0));
    }
    if let Some(c) = out.cost {
        shared.update(|v| v.spent += c);
    }
    out
}

/// Remembers that a CLI reached its plan's limit (D-096).
fn exhaust(exhausted: &Mutex<Limits>, choice: &Choice, out: &Outcome) {
    if out.limit
        && choice.backend.is_subscription()
        && let Ok(mut e) = exhausted.lock()
    {
        let until = out.resets.map(|t| t.saturating_add(going_on::MARGIN));
        e.insert(kind_key(choice.backend.kind).to_owned(), until);
    }
}

/// The CLIs that could take a task of this kind if they had not reached their
/// plan's limit: the one that is free first, which may be by now. `None`: the
/// plan does not wait.
fn limited(ctx: &Context, limits: &Limits, kind: TaskKind, pinned: Option<&str>) -> Option<Pause> {
    if ctx.plans.is_none() || !ctx.config.harness.wait_for_limits {
        return None;
    }
    let none = Limits::new();
    let live = Live {
        ctx,
        exhausted: &none,
        spent: 0.0,
        writes: kind.writes(),
    };
    let all = route::backends(&ctx.config);
    let r = route::route(&ctx.config.harness, &all, kind, pinned, &live);
    Pause::first(r.choices.iter().filter_map(|c| {
        Some(Pause {
            who: c.backend.title(),
            until: *limits.get(kind_key(c.backend.kind))?,
        })
    }))
}

/// Runs `prompt` on a route's backends in turn until one answers.
#[allow(clippy::too_many_arguments)]
async fn attempt_all(
    ctx: &Arc<Context>,
    shared: &Shared,
    index: Option<usize>,
    task_id: &str,
    kind: TaskKind,
    pinned: Option<&str>,
    prompt: String,
    exhausted: &Arc<Mutex<Limits>>,
    records: &Records,
    // Backends to try after the others (a review's authors).
    others_first: &[String],
    stop: watch::Receiver<bool>,
    // Where it works: the project, or a worktree.
    at: Place<'_>,
    // Who began with it in an earlier run.
    picked: Option<&Begun>,
) -> (Outcome, Option<Choice>) {
    let all = route::backends(&ctx.config);
    let mut tried: Vec<String> = Vec::new();
    let mut last = Outcome {
        text: "no backend can take it".into(),
        ..Outcome::default()
    };
    // What there is to tell the next one ([`handover`]).
    let mut begun: Option<String> = None;
    if let (Some(b), Some(i)) = (picked, index) {
        let why = if b.limit {
            "its plan's limit was reached"
        } else {
            "TermOS ended while it worked"
        };
        begun = left_by(shared, i, b.backend.clone(), why.to_owned(), at.folder).await;
    }
    // It goes on in its conversation, before any other is tried.
    let mut first = picked
        .filter(|b| b.session.is_some())
        .and_then(|b| Some((going_on::choice_of(ctx, b)?, b)));
    // Of those that reached a limit, who could go on first.
    let mut stopped_by: Option<(i64, Begun)> = None;
    // The task waits for a limit to reset, and is not over.
    let pause = |last: &mut Outcome, stopped_by: &mut Option<(i64, Begun)>| {
        let Some(i) = index.filter(|_| !last.stopped) else {
            return;
        };
        let limits = exhausted.lock().map(|e| e.clone()).unwrap_or_default();
        last.paused = limited(ctx, &limits, kind, pinned);
        if last.paused.is_none() {
            return;
        }
        if let Some((_, b)) = stopped_by.take() {
            shared.begun(i, |now| {
                *now = Begun {
                    worktree: now.worktree.take(),
                    ..b
                };
            });
        }
    };
    // The route is worked out afresh before each try: an earlier try
    // may have spent the budget or reached a plan limit.
    loop {
        let spent = shared.read(|v| v.spent).unwrap_or(0.0);
        let ex = exhausted.lock().map(|e| e.clone()).unwrap_or_default();
        let mut r = route::route(
            &ctx.config.harness,
            &all,
            kind,
            pinned,
            &Live {
                ctx,
                exhausted: &ex,
                spent,
                writes: kind.writes(),
            },
        );
        if !others_first.is_empty() {
            // Stable: the authors keep their order, after the rest.
            r.choices
                .sort_by_key(|c| others_first.contains(&c.backend.name));
        }
        let live = Live {
            ctx,
            exhausted: &ex,
            spent,
            writes: kind.writes(),
        };
        let mine = first
            .take()
            .filter(|(c, _)| live.unavailable(&c.backend).is_none());
        let next = r.choices.iter().find(|c| !tried.contains(&c.backend.name));
        let Some(choice) = mine.as_ref().map(|(c, _)| c).or(next).cloned() else {
            if tried.is_empty() {
                last.text = r.explain();
            }
            pause(&mut last, &mut stopped_by);
            return (last, None);
        };
        if !tried.is_empty() && !ctx.config.harness.fallback {
            pause(&mut last, &mut stopped_by);
            return (last, None);
        }
        tried.push(choice.backend.name.clone());
        let what = choice.describe();
        if let Some(i) = index {
            shared.update(|v| {
                let t = &mut v.tasks[i];
                t.route = r.clone();
                t.state = TaskState::Running;
                t.by = Some(what.clone());
                t.agent = Some(AtWork {
                    who: match choice.backend.kind {
                        BackendKind::Claude => "claude",
                        BackendKind::Codex => "codex",
                        BackendKind::Api => "termos",
                    },
                    account: choice.backend.account.clone(),
                    model: choice.model.clone(),
                    session: None,
                });
                t.started.get_or_insert_with(Instant::now);
                // Why another is passed over stands in the status. This the
                // user has to look at, and would not know.
                for (who, why) in r.skipped.iter().filter(|_| tried.len() == 1) {
                    if why.contains(own_code::SAY_SO) {
                        t.note(format!("not {who}: {why}"));
                    }
                }
                t.note(format!("→ {what}"));
            });
            shared.begun(i, |b| {
                *b = Begun {
                    backend: choice.backend.name.clone(),
                    model: choice.model.clone(),
                    account: choice.backend.account.clone(),
                    worktree: b.worktree.take(),
                    ..Begun::default()
                };
            });
        } else {
            shared.update(|v| v.phase = Phase::Planning(what.clone()));
        }
        records.write(
            &Handoff::of(task_id, kind, &choice, None),
            "started",
            &r.explain(),
        );
        let whole = match &begun {
            Some(b) => format!("{prompt}\n\n{b}"),
            None => prompt.clone(),
        };
        let resume = mine.and_then(|(_, b)| going_on::resume_of(b, whole.clone()));
        let go = Go {
            index,
            task_id,
            kind,
            prompt: match picked.filter(|_| resume.is_some()) {
                Some(b) => going_on::go_on_prompt(b),
                None => whole,
            },
            at,
            resume,
            stop: stop.clone(),
            own: true,
        };
        let out = one_attempt(ctx, shared, records, &choice, go).await;
        if let Some(i) = index {
            shared.begun(i, |b| b.has_used(&out));
        }
        let account = out.account.clone();
        if out.ok || out.stopped {
            let outcome = if out.ok { "done" } else { "stopped" };
            records.write(
                &Handoff::of(task_id, kind, &choice, account.as_deref()),
                outcome,
                &out.text,
            );
            return (out, Some(choice));
        }
        exhaust(exhausted, &choice, &out);
        records.write(
            &Handoff::of(task_id, kind, &choice, account.as_deref()),
            "failed",
            &out.text,
        );
        let line = format!(
            "{}: {}",
            choice.backend.title(),
            events::one_line(&out.text, 200)
        );
        if let Some(i) = index {
            let (who, why) = (choice.backend.title(), out.text.clone());
            // One that did nothing takes nothing away from who came before it.
            begun = left_by(shared, i, who, why, at.folder).await.or(begun);
            let resets = out.resets.unwrap_or(i64::MAX);
            let sooner = stopped_by.as_ref().is_none_or(|(t, _)| resets < *t);
            if out.limit && choice.backend.is_subscription() && sooner {
                let b = shared.read(|v| v.tasks[i].begun.clone()).flatten();
                stopped_by = b.map(|b| (resets, b)).or(stopped_by);
            }
        }
        if let Some(i) = index {
            shared.update(|v| {
                v.tasks[i].tried.push(line.clone());
                let t = &mut v.tasks[i];
                t.note(format!("✗ {line}"));
                t.tokens.add(out.tokens);
                t.cost = backends::sum(t.cost, out.cost);
                t.estimate = backends::sum(t.estimate, out.estimate);
            });
        }
        // The caller adds what it is given.
        last = Outcome {
            tokens: Tokens::default(),
            cost: None,
            estimate: None,
            ..out
        };
        if *stop.borrow() {
            last.stopped = true;
            return (last, None);
        }
    }
}

/// What there is to tell the next agent of a task ([`handover`]).
async fn left_by(
    shared: &Shared,
    index: usize,
    who: String,
    why: String,
    folder: &Path,
) -> Option<String> {
    let t = shared.read(|v| v.tasks[index].clone())?;
    let folder = folder.to_owned();
    let told = blocking(move || Ok(handover::text(&t, &who, &why, &folder)));
    told.await.ok().flatten()
}

/// Plans `goal`; true when the plan may start at once.
async fn make_plan(ctx: &Arc<Context>, shared: &Shared, goal: &str) -> bool {
    let id = termos_ai::history::new_id();
    shared.update(|v| {
        *v = RunView::fresh(&ctx.config);
        v.id.clone_from(&id);
        v.goal = goal.to_owned();
        v.phase = Phase::Planning(String::new());
    });
    let records = open_records(ctx, shared, &id);
    records.note(format!("goal: {}", events::one_line(goal, 300)));
    let h = &ctx.config.harness;
    let prompt = plan::planner_prompt(goal, &ctx.project, h.max_tasks);
    let exhausted = Arc::new(Mutex::new(Limits::new()));
    let (_never, stop) = watch::channel(false);
    let (out, choice) = attempt_all(
        ctx,
        shared,
        None,
        "plan",
        TaskKind::Planning,
        h.planner.as_deref(),
        prompt,
        &exhausted,
        &records,
        &[],
        stop,
        Place::plain(&ctx.project),
        None,
    )
    .await;
    if !out.ok {
        shared.update(|v| v.phase = Phase::Failed(format!("planning failed: {}", out.text)));
        return false;
    }
    // Its last answer that is a plan: an earlier turn may have had a draft.
    let parsed = out
        .answers
        .iter()
        .rev()
        .find_map(|a| plan::parse(goal, a, h.max_tasks).ok())
        .map_or_else(|| plan::parse(goal, &out.text, h.max_tasks), Ok);
    match parsed {
        Ok(p) => {
            let routes = planned_routes(ctx, &p.tasks);
            let auto = h.auto_run > 0 && p.tasks.len() <= h.auto_run;
            records.note(format!(
                "plan: {} ({})",
                p.summary,
                p.tasks
                    .iter()
                    .map(|t| format!("{} {}", t.id, t.kind.name()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            shared.update(|v| {
                v.summary.clone_from(&p.summary);
                v.planner = choice.map(|c| c.describe());
                v.tasks = p
                    .tasks
                    .into_iter()
                    .zip(routes)
                    .map(|(t, r)| TaskView::new(t, r))
                    .collect();
                v.phase = Phase::Review;
            });
            auto
        }
        Err(e) => {
            shared.update(|v| {
                v.raw_plan = Some(out.text.clone());
                v.phase = Phase::Failed(e.to_string());
            });
            false
        }
    }
}

/// A plan's worktree, and where its tasks' worktrees come from (D-113).
struct PlanTrees {
    store: Store,
    repo: Repo,
    plan: Worktree,
    /// Merges into the plan's branch, one at a time.
    merging: tokio::sync::Mutex<()>,
    /// What a review found, one review at a time: two can be about the work
    /// of the same agent, whose conversation cannot go on in two places.
    taking_up: tokio::sync::Mutex<()>,
    /// The project's folder in the repository.
    below: PathBuf,
    /// Who did the tasks merged so far.
    by: Mutex<HashMap<String, Author>>,
    /// What the project's setup made in the plan's worktree, if it ran.
    made: Option<Arc<SetUp>>,
}

impl PlanTrees {
    fn authored(&self, task: &str, kind: TaskKind, choice: &Choice, out: &Outcome) {
        if let (Some(a), Ok(mut by)) = (Author::of(kind, choice, out), self.by.lock()) {
            by.insert(task.to_owned(), a);
        }
    }

    /// The conversation `was` has gone on, or in another one: `now` says
    /// what it has used so far, which does not count again the next time.
    fn went_on(&self, was: &str, now: &Resume) {
        if let Ok(mut by) = self.by.lock() {
            for a in by.values_mut().filter(|a| a.resume.session == was) {
                a.resume = now.clone();
            }
        }
    }

    /// Whose work a review of `tasks` is about: who wrote the code, else the
    /// last of them.
    fn author(&self, tasks: &[&str]) -> Option<Author> {
        let by = self.by.lock().ok()?;
        let all: Vec<&Author> = tasks.iter().filter_map(|t| by.get(*t)).collect();
        all.iter()
            .rfind(|a| a.kind == TaskKind::Coding)
            .or(all.last())
            .map(|a| (*a).clone())
    }
}

/// Runs `f` (git's work) off the worker's thread.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, WorktreeError> + Send + 'static,
) -> Result<T, WorktreeError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(WorktreeError::Invalid(format!("git's work stopped: {e}"))))
}

/// The worktrees of a plan that are no task's: the state before a task, and
/// the result of all of them.
const BEFORE: &str = "before";
const RESULT: &str = "result";

/// A worktree name for a plan's task (`plan-<id>-<task>`, `-2` for its
/// second attempt).
fn tree_name(plan: &str, task: &str, attempt: usize) -> String {
    let mut task: String = worktrees::name_from(task).chars().take(12).collect();
    if task.is_empty() || [BEFORE, RESULT].iter().any(|own| task.starts_with(own)) {
        task.insert_str(0, "task-");
    }
    nth_name(plan, task.trim_end_matches('-'), attempt)
}

/// The name of the plan's worktree for `what`, after `earlier` others for it.
fn nth_name(plan: &str, what: &str, earlier: usize) -> String {
    match earlier {
        0 => format!("{plan}-{what}"),
        n => format!("{plan}-{what}-{}", n + 1),
    }
}

/// The plan's worktree, when the project is in a git repository and
/// `[harness] worktrees` is on; else the tasks edit the project in place.
async fn plan_trees(
    ctx: &Arc<Context>,
    shared: &Shared,
    id: &str,
    goal: &str,
    records: &Records,
    // Nobody is there to see that it would work in the project itself.
    alone: bool,
) -> Result<Option<PlanTrees>, ()> {
    if !ctx.config.harness.worktrees {
        return Ok(None);
    }
    let Some(data_dir) = ctx.data_dir.clone() else {
        return Ok(None);
    };
    let project = ctx.project.clone();
    let config = ctx.config.worktrees.clone();
    let earlier = shared.read(|v| v.tree.clone()).flatten();
    let goes_on = earlier.is_some();
    let base = shared.base();
    let (name, title, origin) = (
        format!("plan-{id}"),
        events::one_line(goal, 120),
        format!("harness:{id}"),
    );
    let made = blocking(move || {
        let top = worktrees::git(&project, &["rev-parse", "--show-toplevel"])
            .map(|t| PathBuf::from(t.trim_end_matches(['\r', '\n'])))
            .unwrap_or_else(|_| project.clone());
        let repo = Repo::find(&project)?;
        let store = Store::new(&data_dir, &config);
        if let Some(name) = earlier {
            let plan = store.get(Some(&repo), &name)?;
            if !plan.active() || !plan.path.exists() {
                return Err(WorktreeError::Unknown(name));
            }
            return Ok((repo, store, plan, false, top));
        }
        let dirty = base.is_none() && worktrees::has_changes(&project);
        let from = base.or_else(|| worktrees::current_branch_at(&project));
        // One that TermOS was making when it ended is in nobody's list.
        let taken = |n: &String| repo.branch_exists(&format!("{}{n}", config.branch_prefix));
        let name = std::iter::once(name.clone())
            .chain((2..10).map(|n| format!("{name}-{n}")))
            .find(|n| !taken(n))
            .unwrap_or(name);
        let plan = store.create(
            &repo,
            &NewWorktree {
                name: Some(name),
                from,
                branch: None,
                title,
                origin,
                ports: false,
                hooks: Hooks::Off,
            },
        )?;
        Ok((repo, store, plan, dirty, top))
    })
    .await;
    match made {
        Ok((repo, store, plan, dirty, top)) => {
            records.note(format!(
                "worktree: {} on {} from {}",
                plan.name, plan.branch, plan.base
            ));
            if goes_on {
                let wanted = |v: &RunView| -> Vec<String> {
                    let begun = v.tasks.iter().filter(|t| !t.state.is_final());
                    let begun = begun.filter_map(|t| t.begun.as_ref());
                    begun.filter_map(|b| b.worktree.clone()).collect()
                };
                let mut wanted = shared.read(wanted).unwrap_or_default();
                // What a task that is over has left was left on purpose.
                let over = |v: &RunView| -> Vec<String> {
                    let over = v.tasks.iter().filter(|t| t.state.is_final());
                    over.map(|t| t.task.id.clone()).collect()
                };
                for id in shared.read(over).unwrap_or_default() {
                    wanted.extend((0..10).map(|n| tree_name(&plan.name, &id, n)));
                }
                for line in going_on::clear_left(&store, &repo, &plan, wanted).await {
                    shared.say(records, line);
                }
            }
            if dirty {
                let line = format!(
                    "Changes not committed in {} are not in the plan's worktree: it starts from {}'s last commit.",
                    ctx.project.display(),
                    plan.base
                );
                shared.say(records, line);
            }
            shared.update(|v| {
                v.worktree = Some(PlanTree {
                    name: plan.name.clone(),
                    branch: plan.branch.clone(),
                    path: plan.path.clone(),
                });
                v.tree = Some(plan.name.clone());
            });
            let by = shared.read(|v| {
                let all = v.tasks.iter();
                all.filter_map(|t| Some((t.task.id.clone(), going_on::author_of(ctx, t)?)))
                    .collect()
            });
            Ok(Some(PlanTrees {
                store,
                repo,
                plan,
                merging: tokio::sync::Mutex::new(()),
                taking_up: tokio::sync::Mutex::new(()),
                below: checked::below(&top, &ctx.project),
                by: Mutex::new(by.unwrap_or_default()),
                made: None,
            }))
        }
        // Not a repository: in place, as always.
        Err(WorktreeError::NotARepo(_)) if !goes_on => Ok(None),
        // What its tasks have done is in there.
        Err(e) if goes_on => {
            let line = format!("Its worktree is not there any more ({e}): it cannot go on.");
            shared.say(records, line);
            Err(())
        }
        Err(e) if alone => {
            let line = format!(
                "The plan's worktree could not be made ({e}). It does not work in the project itself instead."
            );
            shared.say(records, line);
            Err(())
        }
        Err(e) => {
            let line = format!(
                "The plan's worktree could not be made ({e}); its tasks edit the project in place."
            );
            shared.say(records, line);
            Ok(None)
        }
    }
}

/// What a task in a worktree needs from the run.
struct TreeRun<'a> {
    ctx: &'a Arc<Context>,
    shared: &'a Shared,
    index: usize,
    task: &'a Task,
    goal: &'a str,
    inputs: &'a [(String, String)],
    exhausted: &'a Arc<Mutex<Limits>>,
    records: &'a Records,
    authors: &'a [String],
    /// The project's checks, when there are any to run.
    checks: Option<&'a PlanChecks>,
    /// Goes on with the conversation of an earlier task's agent, instead of
    /// a new one on the task's route.
    go_on: Option<&'a Author>,
}

impl TreeRun<'_> {
    /// What the user said meanwhile, for a conversation that begins anew.
    fn said(&self) -> String {
        let said = self.shared.read(|v| handover::said(&v.tasks[self.index]));
        said.flatten().unwrap_or_default()
    }

    /// The limit that keeps the author of its work from going on, when the task
    /// waits for that.
    fn pause_of(&self, author: &Author) -> Option<Pause> {
        // What a review found is not worth it: its task is done.
        if self.go_on.is_some() || self.ctx.plans.is_none() {
            return None;
        }
        let limits = self.exhausted.lock().map(|e| e.clone()).ok()?;
        let wanted = self.ctx.config.harness.wait_for_limits;
        let until = limits.get(kind_key(author.choice.backend.kind));
        let until = *until.filter(|_| wanted)?;
        Some(Pause {
            who: author.choice.backend.title(),
            until,
        })
    }
}

/// The agent that did a task's work, to go on with it.
#[derive(Debug, Clone)]
struct Author {
    kind: TaskKind,
    choice: Choice,
    resume: Resume,
}

impl Author {
    /// `None` when its conversation cannot be taken up again.
    fn of(kind: TaskKind, choice: &Choice, out: &Outcome) -> Option<Self> {
        let mut choice = choice.clone();
        // The account it ran as, also when another is in use by now: only
        // that one has the conversation.
        choice.backend.account = out.account.clone().or(choice.backend.account);
        Some(Self {
            kind,
            choice,
            resume: out.resume(String::new())?,
        })
    }

    /// Its conversation, with `instead` as the prompt for a new one should
    /// it not be there any more.
    fn resume(&self, instead: String) -> Resume {
        Resume {
            instead,
            ..self.resume.clone()
        }
    }
}

/// Commits the task's work in `wt` and runs the project's checks on it.
/// What fails because of it goes back to the agent that did it, until the
/// checks have run `check-rounds` times (D-140). `out` is what the agent
/// said, all in all; `prompt` what it was asked.
#[allow(clippy::too_many_arguments)]
async fn rounds(
    r: &TreeRun<'_>,
    trees: &Arc<PlanTrees>,
    checks: &PlanChecks,
    wt: &Worktree,
    at: Place<'_>,
    out: &mut Outcome,
    choice: &Choice,
    prompt: &str,
    stop: &watch::Receiver<bool>,
) {
    let note = |line: String| {
        r.shared.update(|v| v.tasks[r.index].note(line));
    };
    let most = r.ctx.config.harness.check_rounds.max(1);
    // It cannot go on: what it did until then is looked at once more.
    let mut over = false;
    for round in 1..=most {
        let message = if round == 1 {
            format!("{}: {}", r.task.id, r.task.title)
        } else {
            format!("{}: {} (after its checks)", r.task.id, r.task.title)
        };
        let w = wt.clone();
        let some = blocking(move || {
            worktrees::commit_all(&w, &message)?;
            worktrees::moved(&w)
        })
        .await;
        // What cannot be committed is not checked: who merges says why.
        if !some.is_ok_and(|some| some) {
            return;
        }
        note("checks…".into());
        let steps = &checks.steps.each;
        let run = checked::Around {
            ctx: r.ctx,
            shared: r.shared,
            records: r.records,
            trees,
        };
        let mut found = checks.look(run, wt, &wt.base_commit, steps, stop).await;
        if *stop.borrow() {
            out.ok = false;
            out.stopped = true;
            out.text = "stopped while its checks ran".into();
            return;
        }
        found.rounds = round;
        let words = found.words();
        note(format!("checks: {words}"));
        r.records
            .note(format!("{}: checks {round} of {most}: {words}", r.task.id));
        let failing = found.failing.clone();
        r.shared.update(|v| v.tasks[r.index].checked = Some(found));
        if failing.is_empty() {
            return;
        }
        if round == most || over {
            note(format!(
                "still failing after {round} runs: merged and marked"
            ));
            return;
        }
        let Some(author) = Author::of(r.task.kind, choice, out) else {
            note("its conversation cannot be continued: merged and marked".into());
            return;
        };
        if let Some(why) = cannot_go_on(r, &author) {
            if let Some(p) = r.pause_of(&author) {
                out.ok = false;
                out.paused = Some(p);
                return;
            }
            note(format!("{why}: merged and marked"));
            return;
        }
        note(format!("→ back to {}", author.choice.describe()));
        let message = checked::send_back(&failing, round, most);
        let instead = format!(
            "{prompt}\n\nAnother agent has done this already, in the folder you are in. {message}\n{}",
            r.said()
        );
        let go = Go {
            index: Some(r.index),
            task_id: &r.task.id,
            kind: r.task.kind,
            prompt: message,
            at,
            resume: Some(author.resume(instead)),
            stop: stop.clone(),
            own: r.go_on.is_none(),
        };
        let next = go_on(r, &author, go).await;
        out.add(&next);
        out.take_session(&next);
        if next.stopped {
            out.ok = false;
            out.stopped = true;
            out.text.clone_from(&next.text);
            return;
        }
        if let Some(p) = Some(&next)
            .filter(|n| n.limit)
            .and_then(|_| r.pause_of(&author))
        {
            out.ok = false;
            out.paused = Some(p);
            return;
        }
        if !next.ok {
            note(format!(
                "it could not go on: {}",
                events::one_line(&next.text, 200)
            ));
            over = true;
            continue;
        }
        out.text = format!("{}\n\nAfter its checks failed: {}", out.text, next.text);
    }
}

/// Why the author of some work cannot go on with it now, if so: its plan's
/// limit is reached, or the budget spent.
fn cannot_go_on(r: &TreeRun<'_>, author: &Author) -> Option<String> {
    let ex = r.exhausted.lock().map(|e| e.clone()).unwrap_or_default();
    let live = Live {
        ctx: r.ctx,
        exhausted: &ex,
        spent: r.shared.read(|v| v.spent).unwrap_or(0.0),
        writes: r.task.kind.writes(),
    };
    let why = live.unavailable(&author.choice.backend)?;
    let handoff = Handoff::of(&r.task.id, r.task.kind, &author.choice, None);
    r.records.write(&handoff, "skipped", &why);
    Some(why)
}

/// Lets the author of some work go on in its conversation: a hand-off as any
/// other, which counts and is recorded (D-100).
async fn go_on(r: &TreeRun<'_>, author: &Author, go: Go<'_>) -> Outcome {
    let (id, kind, choice) = (go.task_id, go.kind, &author.choice);
    r.records.write(
        &Handoff::of(id, kind, choice, None),
        "started",
        "goes on with its own work",
    );
    let was = author.resume.session.as_str();
    let out = one_attempt(r.ctx, r.shared, r.records, choice, go).await;
    exhaust(r.exhausted, choice, &out);
    // Whoever takes it up later must not count this again.
    r.shared.went_on(was, &out);
    let how = match (out.ok, out.stopped) {
        (true, _) => "done",
        (false, true) => "stopped",
        (false, false) => "failed",
    };
    let ended = Handoff::of(id, kind, choice, out.account.as_deref());
    r.records.write(&ended, how, &out.text);
    out
}

/// A task that changes files, in a worktree of its own made from the
/// plan's branch: run, committed, checked, merged into the plan's branch. A
/// conflict runs it again on top of the branch as it is now, once; a
/// second leaves the plan to the user (D-113).
async fn run_in_tree(
    r: &TreeRun<'_>,
    trees: &Arc<PlanTrees>,
    stop: watch::Receiver<bool>,
) -> (Outcome, Option<Choice>) {
    let note = |line: String| {
        r.shared.update(|v| v.tasks[r.index].note(line));
    };
    let mut again = String::new();
    let mut author = r.go_on.cloned();
    // Somebody began with it before a pause.
    let mut picked = match r.go_on {
        None => r.shared.read(|v| v.tasks[r.index].begun.clone()).flatten(),
        Some(_) => None,
    };
    for attempt in 0..2 {
        if let Some(why) = author.as_ref().and_then(|a| cannot_go_on(r, a)) {
            let out = Outcome {
                text: why,
                ..Outcome::default()
            };
            return (out, None);
        }
        // Before the worktree: one merged meanwhile may not be in it.
        let began = r.checks.map(PlanChecks::merges);
        let there = match picked.as_ref().and_then(|b| b.worktree.as_ref()) {
            Some(name) => going_on::tree_of(&trees.store, &trees.repo, name).await,
            None => None,
        };
        if let (None, Some(b)) = (&there, &mut picked) {
            // Its agent would look for work that is not there.
            b.session = None;
        }
        let grown = match there {
            // The scripts of the setup as it made them: somebody has written
            // there since.
            Some(wt) => Ok((wt, trees.made.as_ref().map(|m| m.scripts.clone()))),
            None => {
                let name = free_name(trees, &r.task.id, attempt).await;
                let from = &trees.plan.branch;
                trees
                    .grow(r.shared, r.records, name, from, &r.task.title)
                    .await
            }
        };
        let (wt, made) = match grown {
            Ok(all) => all,
            Err(e) => {
                let out = Outcome {
                    text: format!("its worktree could not be made: {e}"),
                    ..Outcome::default()
                };
                return (out, None);
            }
        };
        let at = Place {
            folder: &wt.path,
            made: made.as_ref(),
        };
        note(format!("worktree {}", wt.name));
        if r.go_on.is_none() {
            r.shared
                .begun(r.index, |b| b.worktree = Some(wt.name.clone()));
        }
        let now = r
            .checks
            .and_then(PlanChecks::known_failures)
            .unwrap_or_default()
            + &again;
        // All that a new conversation has to know.
        let whole = task_prompt(r.goal, &wt.path, r.task, r.inputs) + &now + &r.said();
        let (mut out, choice) = match &author {
            Some(author) => {
                note(format!("→ {}", author.choice.describe()));
                let go = Go {
                    index: Some(r.index),
                    task_id: &r.task.id,
                    kind: r.task.kind,
                    prompt: format!("{}{now}", r.task.prompt),
                    at,
                    resume: Some(author.resume(whole.clone())),
                    stop: stop.clone(),
                    own: false,
                };
                let out = go_on(r, author, go).await;
                (out, Some(author.choice.clone()))
            }
            None => {
                attempt_all(
                    r.ctx,
                    r.shared,
                    Some(r.index),
                    &r.task.id,
                    r.task.kind,
                    r.task.backend.as_deref(),
                    whole.clone(),
                    r.exhausted,
                    r.records,
                    r.authors,
                    stop.clone(),
                    at,
                    picked.take().as_ref(),
                )
                .await
            }
        };
        if let (true, Some(checks), Some(choice)) = (out.ok, r.checks, &choice) {
            rounds(r, trees, checks, &wt, at, &mut out, choice, &whole, &stop).await;
        }
        if let (Some(a), Some(now)) = (&mut author, out.resume(String::new())) {
            trees.went_on(&a.resume.session, &now);
            a.resume = now;
        }
        let store = trees.store.clone();
        if out.paused.is_some() {
            let begun = r.shared.read(|v| v.tasks[r.index].begun.clone()).flatten();
            if begun.is_none_or(|b| b.backend.is_empty()) {
                // Nobody has begun with it.
                trees.cut(wt).await;
                r.shared.update(|v| v.tasks[r.index].begun = None);
            }
            return (out, choice);
        }
        let clear = || {
            if r.go_on.is_none() {
                r.shared.begun(r.index, |b| b.worktree = None);
            }
        };
        if !out.ok {
            // Kept for a look (`termos worktree restore`): what it did so
            // far too, when that can be committed.
            clear();
            let gone = wt.clone();
            let left = blocking(move || going_on::put_by(&store, &gone)).await;
            if let Ok(going_on::Put::Stays(why)) = &left {
                note(format!("the worktree {} stays: {why}", wt.name));
            }
            if matches!(left, Ok(going_on::Put::ToRestore)) {
                note(format!(
                    "what it did so far: `termos worktree restore {}`",
                    wt.name
                ));
            }
            return (out, choice);
        }
        let message = format!("{}: {}", r.task.id, r.task.title);
        let committed = {
            let w = wt.clone();
            blocking(move || worktrees::commit_all(&w, &message)).await
        };
        // The agent may have committed its work itself.
        let some = match &committed {
            Ok(None) => worktrees::moved(&wt),
            Ok(Some(_)) | Err(_) => Ok(true),
        };
        let merged = match committed.and(some) {
            Ok(false) => Ok(None),
            Ok(true) => {
                let _one = trees.merging.lock().await;
                let w = wt.clone();
                blocking(move || worktrees::merge_unattended(&w).map(Some)).await
            }
            Err(e) => Err(e),
        };
        // Its worktree goes only when its work is safe, or done again.
        let done = match &merged {
            Ok(_) => true,
            Err(WorktreeError::Conflict { .. }) => attempt == 0,
            Err(_) => false,
        };
        clear();
        if done {
            let gone = wt.clone();
            let tidy = trees.store.clone();
            let kept = blocking(move || {
                if !worktrees::checked_out_inside(&gone)?.is_empty() {
                    return Ok(true);
                }
                let gone = tidy.discard(&gone)?;
                tidy.forget(&gone).map(|()| false)
            })
            .await;
            if kept.is_ok_and(|k| k) {
                note(format!(
                    "the worktree {} stays: there is a repository inside, whose own commits may not be pushed",
                    wt.name
                ));
            }
        }
        match merged {
            Ok(None) => {
                note("no changes to merge".into());
                return (out, choice);
            }
            Ok(Some(_)) => {
                let checked = r
                    .shared
                    .read(|v| v.tasks[r.index].checked.clone())
                    .flatten();
                let mark = checked
                    .as_ref()
                    .filter(|c| !c.failing.is_empty())
                    .map(|c| checked::mark(&c.failing));
                if let (Some(c), Some(began), Some(checked)) = (r.checks, began, &checked) {
                    c.merged(&r.task.id, began, checked);
                }
                note(match &mark {
                    Some(m) => format!("merged into {}, though {m}", trees.plan.branch),
                    None => format!("merged into {}", trees.plan.branch),
                });
                if let Some(c) = checked.filter(|c| !c.failing.is_empty()) {
                    // The tasks that build on it have to know. Which tests
                    // they are, they are told as data ([`PlanChecks`]).
                    let steps: Vec<&str> = c.failing.iter().map(|f| f.done.step.as_str()).collect();
                    out.text = format!(
                        "{}\n\nMerged, but its checks still fail: {}",
                        out.text,
                        steps.join(", ")
                    );
                }
                if let Some(choice) = &choice {
                    trees.authored(&r.task.id, r.task.kind, choice, &out);
                }
                return (out, choice);
            }
            Err(e @ WorktreeError::Conflict { .. }) if attempt == 0 => {
                note(format!("{e}; again on top of {}", trees.plan.branch));
                // Its work is gone, but not what it has used.
                r.shared.update(|v| {
                    let t = &mut v.tasks[r.index];
                    t.tokens.add(out.tokens);
                    t.cost = backends::sum(t.cost, out.cost);
                    t.estimate = backends::sum(t.estimate, out.estimate);
                    t.checked = None;
                });
                again = format!(
                    "\n\nA first attempt at this task conflicted with changes that other tasks made meanwhile ({e}). \
                     The folder now has their changes: do the task on top of them.\n"
                );
            }
            Err(e) => {
                out.ok = false;
                // The user decides; the tasks after it would work without
                // its changes.
                out.conflict = true;
                out.text = not_merged(&e, &wt.name, &trees.plan.branch);
                return (out, choice);
            }
        }
    }
    let out = Outcome {
        text: "it conflicted twice".into(),
        conflict: true,
        ..Outcome::default()
    };
    (out, None)
}

/// A name for the worktree of a task that no worktree has yet: one of an
/// earlier run can still be brought back.
async fn free_name(trees: &PlanTrees, task: &str, attempt: usize) -> String {
    let store = trees.store.clone();
    let all = blocking(move || store.list()).await.unwrap_or_default();
    let mut names = (attempt..).map(|n| tree_name(&trees.plan.name, task, n));
    let free = names.find(|n| !all.iter().any(|w| w.name == *n));
    free.unwrap_or_default()
}

/// A review that found something: its findings go back to the agent whose
/// work it is, once, and the checks run again. Whether they are right is for
/// that agent to say, and for the user, who reviews the plan (D-141).
async fn address_findings(
    r: &TreeRun<'_>,
    trees: &Arc<PlanTrees>,
    out: &mut Outcome,
    stop: watch::Receiver<bool>,
) {
    let found = checked::findings(&out.text);
    if !out.ok || found == Some(0) {
        return;
    }
    let note = |line: &str| {
        r.shared.update(|v| v.tasks[r.index].note(line.to_owned()));
    };
    let about: Vec<&str> = r.task.depends_on.iter().map(String::as_str).collect();
    if found.is_none() {
        if trees.author(&about).is_some() {
            note(
                "it does not end with a line `Findings: N`, so nothing it says went back to the author",
            );
        }
        return;
    }
    let Some(_one) = checked::turn(&trees.taking_up, &stop).await else {
        out.ok = false;
        out.stopped = true;
        return;
    };
    let Some(author) = trees.author(&about) else {
        note("no agent here can take up what it found");
        return;
    };
    let task = Task {
        kind: author.kind,
        title: format!("What the review found ({})", r.task.title),
        prompt: checked::to_author(&out.text, &trees.plan.path),
        ..r.task.clone()
    };
    let run = TreeRun {
        task: &task,
        go_on: Some(&author),
        ..*r
    };
    // A review needs hardly more than this; the box keeps the two apart.
    let (fixed, _) = Box::pin(run_in_tree(&run, trees, stop)).await;
    out.add(&fixed);
    out.stopped |= fixed.stopped;
    if fixed.conflict {
        out.ok = false;
        out.conflict = true;
        out.text = fixed.text;
        return;
    }
    if fixed.stopped {
        out.ok = false;
    }
    let who = author.choice.backend.title();
    out.text = if fixed.ok {
        format!("{}\n\n{who} on these findings: {}", out.text, fixed.text)
    } else {
        format!(
            "{}\n\n{who} did not take them up: {}",
            out.text,
            events::one_line(&fixed.text, 300)
        )
    };
}

/// All checks, once, on what the plan has merged.
async fn check_result(
    ctx: &Arc<Context>,
    shared: &Shared,
    trees: &Arc<PlanTrees>,
    checks: &PlanChecks,
    records: &Records,
    stop: &watch::Receiver<bool>,
) {
    if !some_work(shared, Some(trees)).await {
        return;
    }
    shared.update(|v| v.checking = true);
    let run = checked::Around {
        ctx,
        shared,
        records,
        trees,
    };
    let found = checks.look_at_all(run, stop).await;
    if let Some(found) = &found {
        records.note(format!("checks on the result: {}", found.words()));
    }
    shared.update(|v| {
        v.checking = false;
        v.checked = found;
    });
}

/// Once the user stops it.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|s| *s).await.is_err() {
        // Nobody can any more.
        std::future::pending::<()>().await;
    }
}

/// Does `work`, which ends early once `stopper` tells it to: when the user
/// stops the run, or the last task that waited for it, or nobody is there any
/// more. Whether that was so.
async fn unless_stopped(
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Command>,
    stopper: watch::Sender<bool>,
    work: impl Future<Output = ()>,
) -> bool {
    tokio::pin!(work);
    let (mut stopped, mut open) = (false, true);
    loop {
        tokio::select! {
            () = &mut work => return stopped,
            cmd = rx.recv(), if open => {
                open = cmd.is_some();
                let stop = match cmd {
                    Some(Command::Stop(Some(task))) => !others_wait(shared, &task),
                    Some(Command::Stop(None)) | None => true,
                    Some(_) => false,
                };
                if stop {
                    stopped = true;
                    let _ = stopper.send(true);
                }
            }
        }
    }
}

/// Stops `task` if it waits; whether others still do.
fn others_wait(shared: &Shared, task: &str) -> bool {
    stop_waiting(shared, task);
    shared
        .read(|v| v.tasks.iter().any(|t| t.state == TaskState::Waiting))
        .unwrap_or(false)
}

/// Stops a task that has not begun.
fn stop_waiting(shared: &Shared, task: &str) {
    shared.update(|v| {
        let mut waiting = v.tasks.iter_mut().filter(|t| t.state == TaskState::Waiting);
        if let Some(t) = waiting.find(|t| t.task.id == task) {
            t.state = TaskState::Stopped;
        }
    });
}

/// Why a task's work is not in the plan's branch: in short on the first
/// line, then how to go on.
fn not_merged(e: &WorktreeError, name: &str, branch: &str) -> String {
    let (why, how) = match e {
        WorktreeError::Secrets(l) => (
            format!(
                "credentials in its changes, {}",
                termos_devkit::leaks::list(l)
            ),
            format!(
                "Look at them there and {}, then:\n  termos worktree commit {name}\n  termos worktree merge {name}\nWhen they are meant to be there, add --allow-secrets to both.",
                termos_devkit::leaks::advice(l)
            ),
        ),
        WorktreeError::Conflict { .. } => (
            format!("{e}, twice"),
            format!(
                "Settle it there (`git merge {branch}`), then:\n  termos worktree merge {name}"
            ),
        ),
        e => (
            format!("its changes could not be merged into {branch}: {e}"),
            format!(
                "When that is settled:\n  termos worktree commit {name}\n  termos worktree merge {name}"
            ),
        ),
    };
    format!("Not merged; its work is in the worktree {name}: {why}\n{how}")
}

/// What a task waits for: its dependencies, and (editing in place) every
/// earlier task that changes files.
fn needs(tasks: &[TaskView], i: usize, in_place: bool) -> Vec<usize> {
    let mut out: Vec<usize> = tasks[i]
        .task
        .depends_on
        .iter()
        .filter_map(|d| tasks[..i].iter().position(|t| &t.task.id == d))
        .collect();
    for (j, t) in tasks[..i].iter().enumerate() {
        if in_place && t.task.kind.writes() && !out.contains(&j) {
            out.push(j);
        }
    }
    out.sort_unstable();
    out
}

/// Runs the plan under review.
async fn execute(
    ctx: &Arc<Context>,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Command>,
    // The run outlives its window from now on.
    hold: &dyn Fn(),
) {
    let Some((id, goal, tasks, goes_on)) = shared.read(|v| {
        (
            v.id.clone(),
            v.goal.clone(),
            v.tasks.iter().map(|t| t.task.clone()).collect::<Vec<_>>(),
            v.phase != Phase::Review,
        )
    }) else {
        return;
    };
    let writes = tasks.iter().any(|t| t.kind.writes());
    let ask = checked(ctx, &tasks);
    let Some(said) = asking::settle(ctx, shared, rx, writers(ctx, &tasks), ask).await else {
        if goes_on {
            leave(ctx, shared);
        }
        return;
    };
    if let Err(why) = shared.begin_keeping(ctx, &id) {
        shared.update(|v| v.notes.push(why));
        return;
    }
    if goes_on && let Err(why) = end_left(ctx, &id).await {
        shared.becomes(stuck(why));
        return;
    }
    hold();
    let before = shared.update(|v| {
        v.phase = Phase::Running;
        for t in &mut v.tasks {
            t.pause = None;
        }
        v.tasks
            .iter()
            .filter(|t| t.state == TaskState::Done)
            .count()
    });
    shared.keep();
    let records = open_records(ctx, shared, &id);
    if goes_on {
        records.note("goes on".into());
    }
    records.note(format!(
        "run: {}",
        tasks
            .iter()
            .map(|t| format!("{} {}", t.id, t.kind.name()))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    for line in said {
        shared.say(&records, line);
    }
    let alone = goes_on || shared.read(|v| v.asked_by.is_some()) == Some(true);
    let trees = plan_trees(ctx, shared, &id, &goal, &records, alone).await;
    shared.keep();
    let mut stopping = trees.is_err();
    let mut trees = trees.unwrap_or_default();
    if let Some(t) = trees.as_mut().filter(|_| writes) {
        let (stopper, stop) = watch::channel(false);
        let work = setup::run(ctx, shared, &records, t, stop);
        stopping |= unless_stopped(shared, rx, stopper, work).await;
    }
    let trees = trees.map(Arc::new);
    let checks = match &trees {
        Some(t) if writes && !stopping => {
            PlanChecks::of(ctx, shared, &records, t).await.map(Arc::new)
        }
        _ => None,
    };
    let exhausted = Arc::new(Mutex::new(Limits::new()));
    let lines = shared.open_lines(ctx, tasks.iter());
    let parallel = ctx.config.harness.parallel.max(1);
    let mut stops: Vec<watch::Sender<bool>> =
        tasks.iter().map(|_| watch::channel(false).0).collect();
    let mut running: tokio::task::JoinSet<(usize, Outcome, Option<Choice>)> =
        tokio::task::JoinSet::new();
    // Whether somebody can still say something.
    let mut open = true;
    // The tasks that wait for a plan's limit.
    let mut paused: BTreeMap<usize, Pause> = BTreeMap::new();
    loop {
        // Start what can start.
        let snapshot = shared.read(|v| v.tasks.clone()).unwrap_or_default();
        let writes_running = snapshot
            .iter()
            .any(|t| t.state == TaskState::Running && t.task.kind.writes());
        let mut reads_running = snapshot
            .iter()
            .filter(|t| t.state == TaskState::Running && !t.task.kind.writes())
            .count();
        let mut started_write = false;
        let mut running_now = snapshot
            .iter()
            .filter(|t| t.state == TaskState::Running)
            .count();
        for i in 0..snapshot.len() {
            if snapshot[i].state != TaskState::Waiting {
                continue;
            }
            if stopping {
                shared.update(|v| v.tasks[i].state = TaskState::Stopped);
                continue;
            }
            if paused.contains_key(&i) {
                continue;
            }
            let deps = needs(&snapshot, i, trees.is_none());
            if let Some(&d) = deps.iter().find(|&&d| {
                matches!(
                    snapshot[d].state,
                    TaskState::Failed(_) | TaskState::Skipped(_) | TaskState::Stopped
                )
            }) {
                let why = format!("it needs {}, which did not finish", snapshot[d].task.id);
                shared.update(|v| {
                    v.tasks[i].state = TaskState::Skipped(why.clone());
                });
                let h = Handoff {
                    task: &snapshot[i].task.id,
                    kind: snapshot[i].task.kind,
                    backend: "",
                    model: "",
                    account: "",
                };
                records.write(&h, "skipped", &why);
                continue;
            }
            if !deps.iter().all(|&d| snapshot[d].state == TaskState::Done) {
                continue;
            }
            let writes = snapshot[i].task.kind.writes();
            if trees.is_some() {
                // Each in its own worktree: as many as `parallel`.
                if running_now >= parallel {
                    continue;
                }
                running_now += 1;
            } else if (writes && (writes_running || started_write))
                || (!writes && reads_running >= parallel)
            {
                continue;
            }
            if writes {
                started_write = true;
            } else {
                reads_running += 1;
            }
            // Mark it running before the next look, then start it.
            shared.update(|v| {
                v.tasks[i].state = TaskState::Running;
                v.tasks[i].started = Some(Instant::now());
            });
            let task = snapshot[i].task.clone();
            let inputs: Vec<(String, String)> = deps
                .iter()
                .filter(|&&d| {
                    task.depends_on.contains(&snapshot[d].task.id) || snapshot[d].task.kind.writes()
                })
                .map(|&d| {
                    let t = &snapshot[d];
                    (
                        format!("{} ({}, {})", t.task.id, t.task.kind.name(), t.task.title),
                        t.result.clone().unwrap_or_default(),
                    )
                })
                .collect();
            let goal2 = goal.clone();
            // A review goes first to someone other than its authors, unless
            // the user or the route chose the backend.
            let authors: Vec<String> = if task.kind == TaskKind::Review
                && ctx.config.harness.cross_review
                && task.backend.is_none()
                && ctx
                    .config
                    .harness
                    .routes
                    .get(&task.kind)
                    .is_none_or(|r| r.backends().is_empty())
            {
                deps.iter()
                    .filter(|&&d| snapshot[d].task.kind.writes())
                    .filter_map(|&d| snapshot[d].backend.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let (ctx2, shared2, exhausted2, records2) = (
                Arc::clone(ctx),
                shared.clone(),
                Arc::clone(&exhausted),
                records.clone(),
            );
            let stop = stops[i].subscribe();
            let trees2 = trees.clone();
            let checks2 = checks.clone();
            running.spawn_local(async move {
                let run = TreeRun {
                    ctx: &ctx2,
                    shared: &shared2,
                    index: i,
                    task: &task,
                    goal: &goal2,
                    inputs: &inputs,
                    exhausted: &exhausted2,
                    records: &records2,
                    authors: &authors,
                    checks: checks2.as_deref(),
                    go_on: None,
                };
                let (out, choice) = match &trees2 {
                    Some(t) if task.kind.writes() => run_in_tree(&run, t, stop).await,
                    _ => {
                        // Read-only tasks look at the plan's worktree.
                        let at = match &trees2 {
                            Some(t) => Place {
                                folder: &t.plan.path,
                                made: t.made.as_ref().map(|m| &m.scripts),
                            },
                            None => Place::plain(&ctx2.project),
                        };
                        let prompt = task_prompt(&goal2, at.folder, &task, &inputs);
                        let picked = shared2.read(|v| v.tasks[i].begun.clone()).flatten();
                        let (mut out, choice) = attempt_all(
                            &ctx2,
                            &shared2,
                            Some(i),
                            &task.id,
                            task.kind,
                            task.backend.as_deref(),
                            prompt,
                            &exhausted2,
                            &records2,
                            &authors,
                            stop.clone(),
                            at,
                            picked.as_ref(),
                        )
                        .await;
                        if let Some(t) = trees2.as_ref().filter(|_| task.kind == TaskKind::Review) {
                            address_findings(&run, t, &mut out, stop).await;
                        }
                        (out, choice)
                    }
                };
                (i, out, choice)
            });
        }
        if running.is_empty() {
            break;
        }
        tokio::select! {
            joined = running.join_next() => {
                let Some(Ok((i, out, choice))) = joined else { continue };
                shared.hang_up(&tasks[i].id);
                let pause = out.paused.clone().filter(|_| !stopping);
                paused.extend(pause.clone().map(|p| (i, p)));
                shared.update(|v| {
                    let t = &mut v.tasks[i];
                    t.finished = Some(Instant::now());
                    t.tokens.add(out.tokens);
                    t.cost = backends::sum(t.cost, out.cost);
                    t.estimate = backends::sum(t.estimate, out.estimate);
                    t.session.clone_from(&out.session);
                    for d in &out.denied {
                        t.note(format!("! not allowed: {d}"));
                    }
                    if let Some(c) = &choice {
                        t.by = Some(c.describe());
                        t.backend = Some(c.backend.name.clone());
                    }
                    t.result = Some(out.text.clone());
                    t.pause.clone_from(&pause);
                    if let Some(p) = &pause {
                        t.note(format!("it waits: {} reached its plan's limit", p.who));
                    }
                    t.state = if out.ok {
                        TaskState::Done
                    } else if pause.is_some() {
                        TaskState::Waiting
                    } else if out.stopped {
                        TaskState::Stopped
                    } else {
                        TaskState::Failed(events::one_line(&out.text, 300))
                    };
                });
                shared.keep();
                if out.conflict && !stopping {
                    // Its work is not merged: the user decides (D-113).
                    stopping = true;
                    records.note(format!("stopped: {}", events::one_line(&out.text, 500)));
                }
            }
            cmd = rx.recv(), if open => match cmd {
                Some(Command::Stop(None)) | None => {
                    open = cmd.is_some();
                    stopping = true;
                    for s in &stops {
                        let _ = s.send(true);
                    }
                }
                Some(Command::Stop(Some(task))) => {
                    let found = shared.read(|v| v.tasks.iter().position(|t| t.task.id == task)).flatten();
                    if let Some(i) = found {
                        let _ = stops[i].send(true);
                        stop_waiting(shared, &task);
                        // Nobody waits for its limit any more.
                        paused.remove(&i);
                    }
                }
                // Planning or running again waits for this run.
                Some(
                    Command::Plan(_)
                    | Command::Run
                    | Command::Best(..)
                    | Command::Keep(_)
                    | Command::GoOn
                    | Command::Wait
                    | Command::Leave
                    | Command::Queue(_)
                    | Command::Help(..)
                    | Command::Answer(_),
                ) => {}
            },
        }
    }
    stops.clear();
    drop(lines);
    if let Some(pause) = Pause::first(paused.into_values()).filter(|_| !stopping) {
        if let Some(c) = checks {
            c.close();
        }
        let waited = shared.update(|v| {
            let done = v.tasks.iter().filter(|t| t.state == TaskState::Done);
            v.waited = if Some(done.count()) > before {
                1
            } else {
                v.waited + 1
            };
            v.waited
        });
        let phase = going_on::pause_phase(pause, waited.unwrap_or(1), kept::now());
        if let Phase::Paused { why, until, .. } = &phase {
            let until = until.map(|t| format!("; it can go on at {}", crate::when::at(t)));
            records.note(format!("paused: {why}{}", until.unwrap_or_default()));
        }
        shared.becomes(phase);
        return;
    }
    going_on::put_left(ctx, shared, &records).await;
    let unchecked = checks.is_none() && some_work(shared, trees.as_deref()).await;
    if let (Some(t), Some(c)) = (&trees, checks) {
        if !stopping {
            let (stopper, stop) = watch::channel(false);
            let work = check_result(ctx, shared, t, &c, &records, &stop);
            unless_stopped(shared, rx, stopper, work).await;
        }
        // The last one who has it.
        c.close();
    }
    let failed = shared
        .read(|v| {
            v.tasks
                .iter()
                .filter(|t| t.state != TaskState::Done)
                .count()
        })
        .unwrap_or(0);
    records.note(format!(
        "finished: {failed} of {} tasks did not finish",
        tasks.len()
    ));
    if let Some(t) = &trees {
        records.note(format!(
            "result: branch {} in worktree {} ({})",
            t.plan.branch,
            t.plan.name,
            t.plan.path.display()
        ));
    }
    if unchecked {
        records.note("the work is unchecked".into());
    }
    shared.update(|v| {
        v.unchecked = unchecked;
        v.waited = 0;
    });
    shared.becomes(Phase::Finished { failed });
    if let Some(p) = &ctx.plans {
        p.release(&id);
    }
}

/// Whether the plan has changed something: its branch, or (in place) what
/// its tasks were allowed to.
async fn some_work(shared: &Shared, trees: Option<&PlanTrees>) -> bool {
    match trees {
        Some(t) => {
            let plan = t.plan.clone();
            blocking(move || worktrees::moved(&plan))
                .await
                .unwrap_or(false)
        }
        None => shared
            .read(|v| {
                v.tasks
                    .iter()
                    .any(|t| t.task.kind.writes() && t.state == TaskState::Done)
            })
            .unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state before a task and the result have worktrees too.
    #[test]
    fn no_task_has_the_name_of_another_worktree_of_the_plan() {
        let names = |task: &str| [0, 1].map(|n| tree_name("plan-1", task, n));
        assert_eq!(names("t1"), ["plan-1-t1", "plan-1-t1-2"]);
        assert_eq!(names("?"), ["plan-1-task", "plan-1-task-2"]);
        assert_eq!(names("before")[0], "plan-1-task-before");
        assert_ne!(names("before-2")[0], nth_name("plan-1", BEFORE, 1));
        assert_ne!(names("Result")[0], nth_name("plan-1", RESULT, 0));
    }

    /// Claude Code compares a rule with the command as it is typed.
    #[test]
    fn allowed_commands_keep_their_quotes_and_get_no_more_words() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("termos.toml"),
            "[tasks]\ntest = \"pytest -k 'a or b'\"\nlint = \"dotnet build\"\nrun = \"./deploy\"\n",
        )
        .expect("write");
        let got = allowed_commands(&Config::default(), dir.path(), true);
        assert_eq!(
            got,
            [
                "dotnet build",
                "pytest -k 'a or b'",
                "pytest -k 'a or b' *",
                "pytest -k a or b",
                "pytest -k a or b *",
            ]
        );
        assert_eq!(
            backends::claude_rule(&got[2]).as_deref(),
            Some("Bash(pytest -k 'a or b':*)")
        );
    }
}
