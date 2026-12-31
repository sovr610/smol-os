// SPDX-License-Identifier: GPL-3.0-or-later
//! Best-of-N (M12a, D-114): one prompt to several backends at once
//! (`claude:2,codex:1`), each attempt in a worktree of its own made from
//! the branch the project is on. Each attempt's changes are committed
//! there, and the project's test task runs on them. Their diffs, test
//! results, time and tokens are shown side by side; the attempt kept stays
//! a worktree to review, merge or open as a pull request, and the others
//! are discarded.

use super::{
    Arc, Check, CheckResult, Context, Instant, Limits, Mutex, Outcome, Phase, Place, RunView,
    Shared, TaskView, attempt_all, blocking, checks_policy, events, open_records, planned_routes,
    watch,
};
use crate::checks::{self, Cache, Policy};
use crate::plan::Task;
use crate::route;
use termos_core::config::Config;
use termos_core::config::harness::TaskKind;
use termos_devkit::checks::Outcome as Came;
use termos_devkit::worktrees::{self, Hooks, NewWorktree, Repo, Store, Worktree};
use tokio::sync::mpsc;

/// The last lines of an attempt's tests that are shown.
const TAIL: usize = 200;

/// How the line about tests that did not run begins in an attempt's log.
pub const NOT_RUN: &str = "tests not run";

/// The most attempts at once.
pub const MAX: usize = 8;

/// `claude:2,codex:1` (or `claude,codex`): each backend and how many
/// attempts it makes. Names are the harness's backends (`claude`,
/// `codex`, an API backend's name).
pub fn parse_spec(spec: &str, config: &Config) -> Result<Vec<(String, usize)>, String> {
    let names: Vec<String> = route::backends(config)
        .into_iter()
        .map(|b| b.name)
        .collect();
    let mut out: Vec<(String, usize)> = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, n) = match part.split_once(':') {
            Some((name, n)) => (
                name.trim(),
                n.trim()
                    .parse::<usize>()
                    .map_err(|_| format!("{part:?}: the count after ':' is a number"))?,
            ),
            None => (part, 1),
        };
        if !names.iter().any(|x| x == name) {
            return Err(format!(
                "no backend named {name:?} (there are {})",
                names.join(", ")
            ));
        }
        if n == 0 {
            return Err(format!("{part:?}: at least one attempt"));
        }
        match out.iter_mut().find(|(x, _)| x == name) {
            Some((_, m)) => *m += n,
            None => out.push((name.to_owned(), n)),
        }
    }
    let total: usize = out.iter().map(|(_, n)| n).sum();
    if total < 2 {
        return Err("best-of-N needs at least two attempts (`claude:2` or `claude,codex`)".into());
    }
    if total > MAX {
        return Err(format!("at most {MAX} attempts at once"));
    }
    Ok(out)
}

/// The attempts: one task per attempt, pinned to its backend.
fn attempts(prompt: &str, spec: &[(String, usize)]) -> Vec<Task> {
    let mut tasks = Vec::new();
    for (name, n) in spec {
        for k in 1..=*n {
            tasks.push(Task {
                id: format!("a{}", tasks.len() + 1),
                kind: TaskKind::Coding,
                title: if *n > 1 {
                    format!("{name} ({k} of {n})")
                } else {
                    name.clone()
                },
                prompt: prompt.to_owned(),
                depends_on: Vec::new(),
                backend: Some(name.clone()),
            });
        }
    }
    tasks
}

/// Runs a best-of-N: every attempt at once, then their checks.
pub(super) async fn run(
    ctx: &Arc<Context>,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<super::Command>,
    prompt: String,
    spec: Vec<(String, usize)>,
) {
    let id = termos_ai::history::new_id();
    let tasks = attempts(&prompt, &spec);
    let writers = super::writers(ctx, &tasks);
    let Some(said) = super::asking::settle(ctx, shared, rx, writers, true).await else {
        return;
    };
    let routes = planned_routes(ctx, &tasks);
    let summary = format!(
        "Best of {}: {}",
        tasks.len(),
        spec.iter()
            .map(|(b, n)| if *n > 1 {
                format!("{b} ×{n}")
            } else {
                b.clone()
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    shared.update(|v| {
        *v = RunView::fresh(&ctx.config);
        v.id.clone_from(&id);
        v.goal.clone_from(&prompt);
        v.summary.clone_from(&summary);
        v.best = true;
        v.tasks = tasks
            .iter()
            .cloned()
            .zip(routes)
            .map(|(t, r)| TaskView::new(t, r))
            .collect();
        v.phase = Phase::Running;
    });
    let records = open_records(ctx, shared, &id);
    records.note(format!(
        "best of {}: {}",
        tasks.len(),
        events::one_line(&prompt, 300)
    ));
    for line in said {
        shared.say(&records, line);
    }
    let Some(data_dir) = ctx.data_dir.clone() else {
        shared.update(|v| {
            v.phase =
                Phase::Failed("best-of-N needs worktrees, which this build does not keep".into())
        });
        return;
    };
    let (project, config) = (ctx.project.clone(), ctx.config.worktrees.clone());
    let setup = blocking(move || {
        let repo = Repo::find(&project)?;
        let from = worktrees::current_branch_at(&project);
        Ok((repo, Store::new(&data_dir, &config), from))
    })
    .await;
    let (repo, store, from) = match setup {
        Ok(s) => s,
        Err(e) => {
            shared.update(|v| {
                v.phase = Phase::Failed(format!(
                    "best-of-N works in a git repository, each attempt in a worktree: {e}"
                ));
            });
            return;
        }
    };
    if worktrees::has_changes(&ctx.project) {
        let line = format!(
            "Changes not committed in {} are not in the attempts' worktrees.",
            ctx.project.display()
        );
        shared.say(&records, line);
    }
    let exhausted = Arc::new(Mutex::new(Limits::new()));
    let mut stops: Vec<watch::Sender<bool>> =
        tasks.iter().map(|_| watch::channel(false).0).collect();
    let mut running: tokio::task::JoinSet<(usize, Outcome, Option<route::Choice>)> =
        tokio::task::JoinSet::new();
    let ids: Vec<String> = tasks.iter().map(|t| t.id.clone()).collect();
    let lines = shared.open_lines(ctx, tasks.iter());
    for (i, task) in tasks.into_iter().enumerate() {
        shared.update(|v| {
            v.tasks[i].state = super::TaskState::Running;
            v.tasks[i].started = Some(Instant::now());
        });
        let one = Attempt {
            ctx: Arc::clone(ctx),
            shared: shared.clone(),
            index: i,
            task,
            id: id.clone(),
            repo: repo.clone(),
            store: store.clone(),
            from: from.clone(),
            exhausted: Arc::clone(&exhausted),
            records: records.clone(),
        };
        let stop = stops[i].subscribe();
        running.spawn_local(async move {
            let (out, choice) = one.run(stop).await;
            (one.index, out, choice)
        });
    }
    // Whether somebody can still say something.
    let mut open = true;
    loop {
        if running.is_empty() {
            break;
        }
        tokio::select! {
            joined = running.join_next() => {
                let Some(Ok((i, out, choice))) = joined else { continue };
                shared.hang_up(&ids[i]);
                shared.update(|v| {
                    let t = &mut v.tasks[i];
                    t.finished = Some(Instant::now());
                    t.tokens.add(out.tokens);
                    t.cost = out.cost.or(t.cost);
                    t.estimate = out.estimate.or(t.estimate);
                    t.session.clone_from(&out.session);
                    if let Some(c) = &choice {
                        t.by = Some(c.describe());
                        t.backend = Some(c.backend.name.clone());
                    }
                    t.result = Some(out.text.clone());
                    t.state = if out.ok {
                        super::TaskState::Done
                    } else if out.stopped {
                        super::TaskState::Stopped
                    } else {
                        super::TaskState::Failed(events::one_line(&out.text, 200))
                    };
                });
            }
            cmd = rx.recv(), if open => match cmd {
                Some(super::Command::Stop(None)) | None => {
                    open = cmd.is_some();
                    for s in &stops {
                        let _ = s.send(true);
                    }
                }
                Some(super::Command::Stop(Some(task))) => {
                    let found = shared.read(|v| v.tasks.iter().position(|t| t.task.id == task)).flatten();
                    if let Some(i) = found {
                        let _ = stops[i].send(true);
                    }
                }
                Some(_) => {}
            },
        }
    }
    stops.clear();
    drop(lines);
    let failed = shared
        .read(|v| {
            v.tasks
                .iter()
                .filter(|t| t.state != super::TaskState::Done)
                .count()
        })
        .unwrap_or(0);
    records.note(format!("finished: {failed} attempts did not finish"));
    shared.update(|v| v.phase = Phase::Finished { failed });
}

/// One attempt and what it needs.
struct Attempt {
    ctx: Arc<Context>,
    shared: Shared,
    index: usize,
    task: Task,
    id: String,
    repo: Repo,
    store: Store,
    from: Option<String>,
    exhausted: Arc<Mutex<Limits>>,
    records: super::Records,
}

impl Attempt {
    fn note(&self, line: String) {
        self.shared.update(|v| v.tasks[self.index].note(line));
    }

    async fn run(&self, stop: watch::Receiver<bool>) -> (Outcome, Option<route::Choice>) {
        let (store, repo) = (self.store.clone(), self.repo.clone());
        let req = NewWorktree {
            name: Some(format!("best-{}-{}", self.id, self.task.id)),
            from: self.from.clone(),
            branch: None,
            title: events::one_line(&self.task.prompt, 120),
            origin: format!("best:{}", self.id),
            ports: true,
            // They can run what the project has, unasked and with nobody
            // there.
            hooks: Hooks::Off,
        };
        let wt = match blocking(move || store.create(&repo, &req)).await {
            Ok(w) => w,
            Err(e) => {
                let out = Outcome {
                    text: format!("its worktree could not be made: {e}"),
                    ..Outcome::default()
                };
                return (out, None);
            }
        };
        self.shared
            .update(|v| v.tasks[self.index].worktree = Some(wt.name.clone()));
        self.note(format!("worktree {}", wt.name));
        let prompt = format!(
            "{}\n\nProject folder: {}\n",
            self.task.prompt,
            wt.path.display()
        );
        let (out, choice) = attempt_all(
            &self.ctx,
            &self.shared,
            Some(self.index),
            &self.task.id,
            self.task.kind,
            self.task.backend.as_deref(),
            prompt,
            &self.exhausted,
            &self.records,
            &[],
            stop.clone(),
            Place::plain(&wt.path),
            None,
        )
        .await;
        if !out.ok {
            let (store, gone) = (self.store.clone(), wt.clone());
            let _ = blocking(move || {
                let gone = store.discard(&gone)?;
                store.forget(&gone)
            })
            .await;
            self.shared.update(|v| v.tasks[self.index].worktree = None);
            return (out, choice);
        }
        let by = choice.as_ref().map_or_else(String::new, |c| c.describe());
        let message = format!(
            "{} (best of N, {})",
            events::one_line(&self.task.prompt, 60),
            by
        );
        let w = wt.clone();
        // What it changed counts too when it could not be committed.
        let held = blocking(move || worktrees::commit_all(&w, &message)).await;
        if let Err(e) = &held {
            let why = format!("not committed: {e}");
            self.note(why.clone());
            self.shared.update(|v| v.tasks[self.index].held = Some(why));
        }
        let w = wt.clone();
        let changed = blocking(move || termos_devkit::changes::of(&w)).await;
        if let Ok(c) = &changed {
            let stat = (c.added(), c.removed(), c.files.len());
            self.shared
                .update(|v| v.tasks[self.index].changes = Some(stat));
        }
        match check(&self.ctx, &wt, stop).await {
            None => {}
            Some(Err(why)) => {
                let line = format!("{NOT_RUN}: {why}");
                self.shared.say(&self.records, line.clone());
                self.note(line);
            }
            Some(Ok(check)) => {
                self.note(format!(
                    "tests {}: {}{}",
                    check.result.word(),
                    check.command,
                    check.whole()
                ));
                self.shared
                    .update(|v| v.tasks[self.index].check = Some(check));
            }
        }
        (out, choice)
    }
}

/// The project's tests, run in the attempt's worktree with its ports, in the
/// sandbox (D-140); `None` when the project has none, an error when they did
/// not run. `stop` stops them with the attempt.
async fn check(
    ctx: &Context,
    wt: &Worktree,
    stop: watch::Receiver<bool>,
) -> Option<Result<Check, String>> {
    let (data, state) = (ctx.data_dir.clone(), ctx.state_dir.clone());
    let (top, project) = (wt.path.clone(), ctx.project.clone());
    let limit = std::time::Duration::from_secs(ctx.config.harness.check_minutes.max(1) * 60);
    let ready = tokio::task::spawn_blocking(move || {
        // The project can be a folder of the repository.
        let below = termos_core::project::repository(&project)
            .and_then(|t| Some(project.strip_prefix(t).ok()?.to_owned()))
            .unwrap_or_default();
        let dir = top.join(&below);
        let trusted = termos_devkit::trust::check(data.as_deref(), &dir).allowed();
        let found = termos_devkit::checks::find(&top, &below, trusted);
        let test = found.all().find(|s| s.name.starts_with("test")).cloned()?;
        // Attempts do not see each other's: this one goes with the run.
        let cache = Cache::new(&state).map_err(|e| format!("no folder for its caches: {e}"));
        Some(cache.map(|c| (test, dir, c)))
    });
    let (step, dir, cache) = match ready.await.ok()?? {
        Ok(all) => all,
        Err(why) => return Some(Err(why)),
    };
    let policy = Policy {
        tail: TAIL,
        ..checks_policy(ctx, &dir, wt.env(), &cache, limit)
    };
    let done = checks::run(&wt.path, &[step], &policy, stop, None).await;
    drop(cache);
    let done = done.into_iter().next()?;
    let mut output = done.tail.join("\n");
    let result = match done.outcome {
        Came::Passed => CheckResult::Passed,
        Came::NoTests => CheckResult::NoTests,
        Came::Failed => CheckResult::Failed,
        Came::TimedOut => {
            output.push_str(&format!("\nstopped after {} minutes", limit.as_secs() / 60));
            CheckResult::Failed
        }
        Came::Stopped => return Some(Err("stopped".into())),
        // Nobody is there to ask while the attempts run.
        Came::NotRun(why) if why.starts_with(checks::NO_SANDBOX) => {
            return Some(Err(format!("{why} (`termos check` asks)")));
        }
        Came::NotRun(why) => return Some(Err(why)),
    };
    Some(Ok(Check {
        result,
        command: done.command,
        output: output.trim_start().to_owned(),
        log: done.log,
    }))
}

/// Keeps attempt `index`: the other attempts' worktrees are discarded and
/// forgotten; the kept one stays, to review and merge (D-114).
pub(super) async fn keep(ctx: &Arc<Context>, shared: &Shared, index: usize) {
    let Some((best, finished, names, kept)) = shared.read(|v| {
        (
            v.best,
            matches!(v.phase, Phase::Finished { .. }),
            v.tasks
                .iter()
                .map(|t| t.worktree.clone())
                .collect::<Vec<_>>(),
            v.kept,
        )
    }) else {
        return;
    };
    let chosen = names.get(index).cloned().flatten();
    if !best || !finished || kept.is_some() || chosen.is_none() {
        return;
    }
    let Some(data_dir) = ctx.data_dir.clone() else {
        return;
    };
    let (project, config) = (ctx.project.clone(), ctx.config.worktrees.clone());
    let others: Vec<String> = names
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .filter_map(|(_, n)| n.clone())
        .collect();
    let gone = blocking(move || {
        let repo = Repo::find(&project).ok();
        let store = Store::new(&data_dir, &config);
        let mut gone = Vec::new();
        for name in others {
            let w = store.get(repo.as_ref(), &name)?;
            let w = store.discard(&w)?;
            store.forget(&w)?;
            gone.push(name);
        }
        Ok(gone)
    })
    .await;
    shared.update(|v| match &gone {
        Ok(names) => {
            for t in &mut v.tasks {
                if t.worktree.as_ref().is_some_and(|w| names.contains(w)) {
                    t.worktree = None;
                }
            }
            v.kept = Some(index);
        }
        Err(e) => v
            .notes
            .push(format!("the other attempts could not all be removed: {e}")),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_name_backends_and_counts() {
        let c = Config::default();
        assert_eq!(
            parse_spec("claude:2, codex:1", &c).expect("ok"),
            [("claude".to_owned(), 2), ("codex".to_owned(), 1)]
        );
        assert_eq!(
            parse_spec("claude,codex,claude", &c).expect("ok"),
            [("claude".to_owned(), 2), ("codex".to_owned(), 1)]
        );
        assert!(
            parse_spec("claude", &c)
                .unwrap_err()
                .contains("at least two")
        );
        // Antigravity CLI is for the user alone (D-156).
        for none in ["aider:2", "antigravity:1,claude:1"] {
            let e = parse_spec(none, &c).unwrap_err();
            assert!(e.contains("no backend named"), "{none}: {e}");
        }
        assert!(parse_spec("claude:x", &c).is_err());
        assert!(parse_spec("claude:0,codex:2", &c).is_err());
        assert!(parse_spec("claude:9", &c).unwrap_err().contains("at most"));
        let tasks = attempts("do it", &[("claude".into(), 2), ("codex".into(), 1)]);
        let ids: Vec<(&str, &str, Option<&str>)> = tasks
            .iter()
            .map(|t| (t.id.as_str(), t.title.as_str(), t.backend.as_deref()))
            .collect();
        assert_eq!(
            ids,
            [
                ("a1", "claude (1 of 2)", Some("claude")),
                ("a2", "claude (2 of 2)", Some("claude")),
                ("a3", "codex", Some("codex"))
            ]
        );
    }
}
