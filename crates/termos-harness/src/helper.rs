// SPDX-License-Identifier: GPL-3.0-or-later
//! Helpers: a task that an agent in a window hands to another CLI
//! (`delegate_task`, D-179, D-181).
//!
//! A helper is a plan of one task that nobody planned: it is in the list of
//! plans, runs and is recorded like any other. What is different:
//!
//! - **the user says yes to each,** in the command center, and reads there all
//!   that the helper is told. `[harness] helpers = "allow"` starts them without,
//!   but never for an agent that TermOS keeps in a sandbox: a helper works
//!   outside of that one;
//! - it runs on the CLI that was asked for, or the other one, **never on an API**
//!   that costs money, and on no other when that fails: who asked decides then;
//! - one that changes files works in a worktree, whatever the settings say, and
//!   its result waits there for the user;
//! - it is in no window, so it cannot ask for a helper itself.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_core::config::harness::{BackendKind, HarnessConfig, Helpers, TaskKind};
use termos_devkit::worktrees::{self, Repo};

use crate::live::Shown;
use crate::plan::{Plan, Task};
use crate::queue::Plans;
use crate::route;
use crate::runner::{Harness, Phase, RunView, TaskState};

/// The most at work or waiting for the user's yes at once.
const MOST: usize = 3;
/// The most that is remembered, and of an answer.
const REMEMBERED: usize = 64;
const ANSWER: usize = 24 * 1024;

/// What an agent asks for.
#[derive(Clone)]
pub struct Wanted {
    /// Who asks, and where: "claude in 1:api".
    pub who: String,
    /// The agent's own name (`claude`): the other one is asked first.
    pub cli: Option<String>,
    pub pane: u64,
    /// TermOS keeps it in a sandbox.
    pub boxed: bool,
    /// `claude` or `codex`.
    pub to: Option<String>,
    pub kind: String,
    pub title: String,
    pub prompt: String,
    pub folder: PathBuf,
    /// Where a sandboxed agent may be: no link in there leads anywhere else.
    pub within: Option<PathBuf>,
}

impl std::fmt::Debug for Wanted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wanted")
            .field("who", &self.who)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// What is known of one for who asked.
#[derive(Debug, Clone)]
pub(crate) struct Known {
    pub(crate) id: String,
    pane: u64,
    /// The user is asked first.
    asks: bool,
    /// How it ended.
    end: Option<Value>,
}

/// What holds for every helper, whatever the settings say, and also when it goes
/// on after a restart.
pub(crate) fn fixed(h: &mut HarnessConfig, kind: TaskKind) {
    // It ends when its CLI cannot do it: who asked goes on then.
    h.fallback = false;
    h.wait_for_limits = false;
    // Nobody is asked about the project's checks for it.
    h.checks = false;
    h.worktrees = kind.writes();
}

/// How it stands, for the agent; the flag: it is over. `asks`: it does not begin
/// before the user has said yes.
fn stands(v: &RunView, asks: bool) -> (Value, bool) {
    let Some(t) = v.tasks.first() else {
        return (json!({ "state": "failed", "text": "it is gone" }), true);
    };
    let mut out = json!({ "state": "working" });
    if let Some(by) = &t.by {
        out["by"] = Value::from(by.as_str());
    }
    let over = match &v.phase {
        Phase::Finished { .. } => true,
        Phase::Paused { .. } => {
            out["state"] = "paused".into();
            false
        }
        Phase::Review if asks => {
            out["state"] = "asking".into();
            false
        }
        _ => false,
    };
    if over {
        out["state"] = if t.state == TaskState::Done {
            "done"
        } else {
            "failed"
        }
        .into();
        let text = t.result.clone().unwrap_or_default();
        let text = termos_ai::redact::Redactor::new().text(&text);
        let cut: String = text.chars().take(ANSWER).collect();
        out["text"] = cut.into();
        out["tokens"] = t.tokens.total().into();
        out["notes"] = v.notes.clone().into();
        if let Some(w) = &v.worktree {
            out["branch"] = w.branch.as_str().into();
            out["worktree"] = w.name.as_str().into();
        }
    }
    (out, over)
}

impl Plans {
    /// Asks the user for a helper; its id. It starts when they say yes.
    pub fn ask_helper(&self, w: &Wanted) -> Result<String, String> {
        let folder = &w.folder;
        let project = folder
            .canonicalize()
            .ok()
            .filter(|f| f.is_dir())
            .ok_or_else(|| format!("{} is not a folder", folder.display()))?;
        let outside = |own: &PathBuf| {
            let own = own.canonicalize();
            !own.is_ok_and(|own| project.starts_with(own))
        };
        if w.boxed && w.within.as_ref().is_none_or(outside) {
            return Err(format!(
                "{} is outside of the folder you work in",
                project.display()
            ));
        }
        let kind = TaskKind::ALL.into_iter().find(|k| k.name() == w.kind);
        let kind = kind.ok_or_else(|| {
            let all: Vec<&str> = TaskKind::ALL.iter().map(|k| k.name()).collect();
            format!("`{}` is no kind of task: {}", w.kind, all.join(", "))
        })?;
        if w.prompt.trim().is_empty() {
            return Err("the task is empty".into());
        }
        let mut ctx = self.context(&project)?;
        let h = &mut ctx.config.harness;
        let asks = match h.helpers {
            Helpers::Off => {
                return Err(
                    "the user has switched this off ([harness] helpers = \"off\"): do it yourself"
                        .into(),
                );
            }
            Helpers::Allow if !w.boxed => false,
            Helpers::Allow | Helpers::Ask => true,
        };
        let limit = Duration::from_secs(h.ask_minutes * 60);
        fixed(h, kind);
        let no_copy = |why: &str| {
            let at = project.display();
            Err(format!(
                "a helper changes files only in a copy that git makes, and {at} {why}"
            ))
        };
        if kind.writes() {
            if ctx.data_dir.is_none() || Repo::find(&project).is_err() {
                return no_copy("is in no git repository");
            }
            if worktrees::git(&project, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_err() {
                return no_copy("has no commit yet");
            }
        }
        let to = match w.to.as_deref() {
            None => None,
            Some("claude") => Some(BackendKind::Claude),
            Some("codex") => Some(BackendKind::Codex),
            Some(other) => return Err(format!("`{other}` is neither `claude` nor `codex`")),
        };
        let all = route::backends(&ctx.config);
        // Never one that costs money by the token.
        let mut subscriptions: Vec<_> = all
            .iter()
            .filter(|b| b.is_subscription() && to.is_none_or(|k| b.kind == k))
            .collect();
        let own = |k: BackendKind| match k {
            BackendKind::Claude => w.cli.as_deref() == Some("claude"),
            BackendKind::Codex => w.cli.as_deref() == Some("codex"),
            BackendKind::Api => false,
        };
        subscriptions.sort_by_key(|b| own(b.kind));
        let mut why = "neither Claude Code nor Codex is a backend here".to_owned();
        let backend = subscriptions.into_iter().find(|b| {
            let found = ctx.programs.cli(b.kind, b.account.as_deref());
            found.inspect_err(|e| why.clone_from(e)).is_ok()
        });
        let Some(backend) = backend.cloned() else {
            return Err(why);
        };
        let title = match crate::events::masked_line(&w.title, 100) {
            t if t.is_empty() => crate::events::masked_line(&w.prompt, 60),
            t => t,
        };
        let at = project.display();
        let may = if kind.writes() {
            format!("change files in a copy of {at}, which you review")
        } else {
            format!("read {at}, and change nothing")
        };
        let shown = Shown {
            text: format!(
                "a helper, {}: {title}\n{}",
                backend.title(),
                w.prompt.trim()
            ),
            more: vec![("asked by".into(), w.who.clone()), ("it may".into(), may)],
        };
        let task = Task {
            id: "t1".into(),
            kind,
            title: title.clone(),
            prompt: w.prompt.trim().to_owned(),
            depends_on: Vec::new(),
            backend: Some(backend.name),
        };
        // One at a time: they are counted here.
        let mut helpers = self.helpers();
        let open = helpers.iter().filter(|k| k.end.is_none()).count();
        if open >= MOST {
            return Err(format!(
                "{MOST} helpers are at work or wait for the user already: wait for one of them (wait_for_task)"
            ));
        }
        let h = Harness::start(ctx).map_err(|e| e.to_string())?;
        let plan = Plan {
            goal: title,
            summary: format!("for {}", w.who),
            tasks: vec![task],
        };
        h.load_for(plan, Some(&w.who))?;
        let id = h.view.lock().map(|v| v.id.clone());
        let id = id.map_err(|_| "it is gone".to_owned())?;
        if helpers.len() >= REMEMBERED {
            let old = helpers.iter().position(|k| k.end.is_some());
            helpers.remove(old.unwrap_or(0));
        }
        helpers.push(Known {
            id: id.clone(),
            pane: w.pane,
            asks,
            end: None,
        });
        drop(helpers);
        self.hold(h.clone());
        h.help(shown, asks.then_some(limit));
        Ok(id)
    }

    /// It does not start: why.
    pub(crate) fn refuse(&self, id: &str, why: &str) {
        if let Some(k) = self.helpers().iter_mut().find(|k| k.id == id) {
            k.end = Some(json!({ "state": "refused", "text": why }));
        }
        self.release(id);
    }

    /// The run of a helper is over: what who asked can still be told.
    pub(crate) fn ended(&self, h: &Harness) {
        let end = h.view.lock().map(|v| (v.id.clone(), stands(&v, false).0));
        let Ok((id, end)) = end else {
            return;
        };
        if let Some(k) = self.helpers().iter_mut().find(|k| k.id == id) {
            k.end.get_or_insert(end);
        }
    }

    /// How the helper `id` stands, for the pane that asked for it.
    fn helper(&self, pane: u64, id: &str) -> Result<(Value, bool), String> {
        let known = self.helpers().iter().find(|k| k.id == id).cloned();
        let known = known
            .filter(|k| k.pane == pane)
            .ok_or("this window has asked for no such task since TermOS started")?;
        if let Some(end) = known.end {
            return Ok((end, true));
        }
        let now = self.get(id).and_then(|h| {
            let v = h.view.lock().ok()?;
            Some(stands(&v, known.asks))
        });
        // Between its end and what is remembered of it.
        Ok(now.unwrap_or_else(|| (json!({ "state": "working" }), false)))
    }

    /// Waits until the helper is over, `limit` at most.
    pub fn wait_for_helper(&self, pane: u64, id: &str, limit: Duration) -> Result<Value, String> {
        let until = Instant::now() + limit;
        let (tx, rx) = std::sync::mpsc::channel();
        let _watch = self.watch(move || {
            let _ = tx.send(());
        });
        loop {
            let (now, over) = self.helper(pane, id)?;
            let left = until.saturating_duration_since(Instant::now());
            if over || left.is_zero() || rx.recv_timeout(left).is_err() && Instant::now() < until {
                return Ok(now);
            }
        }
    }
}
