// SPDX-License-Identifier: GPL-3.0-or-later
//! `[worktree] setup` for a plan, and the worktrees made for it (D-113,
//! D-141).
//!
//! The setup runs **once, in the plan's worktree, before any task starts**:
//! run later, it could run what an agent wrote. Every other worktree of the
//! plan gets a copy of what it made, also when the project has no checks:
//! the agents need it too.
//!
//! Then the plan's worktree goes back to its commit. Many setups write a
//! lock file anew; the tasks' work could not be merged into a worktree with
//! such changes.

use std::sync::Arc;

use termos_devkit::run::{End, Run, Runner};
use termos_devkit::trust::{self, Made};
use termos_devkit::worktrees::{self, Hooks, NewWorktree, ProjectSettings, Worktree};
use tokio::sync::watch;

use super::checked::limit;
use super::{Context, PlanTrees, Records, Shared, TaskState, WorktreeError, blocking};
use crate::events;
use crate::kept::SetUp;

/// Runs the project's setup, if it has one that the user trusts. `stop`
/// stops it, with all it started.
pub(super) async fn run(
    ctx: &Arc<Context>,
    shared: &Shared,
    records: &Records,
    trees: &mut PlanTrees,
    stop: watch::Receiver<bool>,
) {
    if let Some(made) = shared.set_up() {
        // An agent's work can be there by now, which a setup would run.
        trees.made = Some(Arc::new(made));
        return;
    }
    if shared.read(|v| v.tasks.iter().any(|t| t.state == TaskState::Done)) != Some(false) {
        return;
    }
    let (data, plan) = (ctx.data_dir.clone(), trees.plan.clone());
    let found = tokio::task::spawn_blocking(move || {
        let trusted = trust::check(data.as_deref(), &plan.path).allowed();
        let commands = ProjectSettings::load(&plan).unwrap_or_default().setup;
        (trusted, commands)
    });
    let (trusted, commands) = found.await.unwrap_or_default();
    if commands.is_empty() {
        return;
    }
    if !trusted {
        let line = "The project's setup does not run: you have not said that you trust it (`termos trust`).";
        shared.say(records, line.into());
        return;
    }
    for command in commands {
        shared.update(|v| v.setting_up = Some(command.clone()));
        records.note(format!("setup: {command}"));
        let failed = one(ctx, &trees.plan, &command, stop.clone()).await;
        if *stop.borrow() {
            break;
        }
        if let Some(why) = failed {
            let line = format!("Setup in the plan's worktree: `{command}` {why}");
            shared.say(records, line);
            break;
        }
    }
    let plan = trees.plan.clone();
    let settled = tokio::task::spawn_blocking(move || {
        let written = worktrees::written(&plan);
        let back = written.and_then(|w| worktrees::back_to_commit(&plan).map(|()| w));
        let made = SetUp {
            files: worktrees::ignored(&plan).unwrap_or_default(),
            scripts: Made::of(&plan.path),
        };
        (back, made)
    })
    .await;
    shared.update(|v| v.setting_up = None);
    let Ok((back, made)) = settled else {
        return;
    };
    shared.keep_set_up(&made);
    trees.made = Some(Arc::new(made));
    let line = match back {
        Ok(written) if written.is_empty() => return,
        Ok(written) => format!(
            "The setup also wrote {}, which git does not ignore. That is taken back: the tasks start from the last commit.",
            a_few(&written)
        ),
        Err(e) => format!("What the setup wrote in the plan's worktree is still there: {e}"),
    };
    shared.say(records, line);
}

/// `a, b and 3 more`
fn a_few(all: &[String]) -> String {
    const SHOWN: usize = 5;
    let some = all.iter().take(SHOWN).cloned().collect::<Vec<_>>();
    match all.len() {
        0..=SHOWN => some.join(", "),
        n => format!("{} and {} more", some.join(", "), n - SHOWN),
    }
}

/// Runs one command of it; why it failed, if so.
async fn one(
    ctx: &Arc<Context>,
    plan: &Worktree,
    command: &str,
    mut stop: watch::Receiver<bool>,
) -> Option<String> {
    let runner = Runner::new();
    let stopper = runner.stopper();
    let (plan, command) = (plan.clone(), command.to_owned());
    let (state, data) = (ctx.state_dir.clone(), ctx.data_dir.clone());
    let limit = limit(ctx);
    let mut work = tokio::task::spawn_blocking(move || {
        runner.run(&Run {
            command: &command,
            argv: None,
            live: None,
            dir: &plan.path,
            env: &plan.env(),
            limit,
            data_dir: data.as_deref(),
            logs: &termos_core::runs::RunLogs::new(&state),
            tail: 3,
        })
    });
    let ran = tokio::select! {
        ran = &mut work => ran,
        () = super::stopped(&mut stop) => {
            stopper.stop();
            work.await
        }
    };
    let ran = match ran {
        Ok(r) => r,
        Err(e) => return Some(format!("failed: {e}")),
    };
    let how = match ran.end {
        End::Exited(Some(0)) => return None,
        End::Exited(Some(code)) => format!("failed (exit status {code})"),
        End::TimedOut => format!("took longer than {} minutes", limit.as_secs() / 60),
        End::Exited(None) | End::Stopped | End::NotStarted => "failed".to_owned(),
    };
    let said = events::one_line(&ran.output.tail.join(" "), 200);
    Some(if said.is_empty() {
        how
    } else {
        format!("{how}: {said}")
    })
}

impl PlanTrees {
    /// A worktree of the plan's, made from `from`, with a copy of what the
    /// setup made. Without the user's hooks: what is checked out can have an
    /// agent's work in it, and hooks run what the project has.
    pub(super) async fn grow(
        &self,
        shared: &Shared,
        records: &Records,
        name: String,
        from: &str,
        title: &str,
    ) -> Result<(Worktree, Option<Made>), WorktreeError> {
        let (store, repo) = (self.store.clone(), self.repo.clone());
        let source = self.made.clone().map(|made| (self.plan.clone(), made));
        let req = NewWorktree {
            name: Some(name),
            from: Some(from.to_owned()),
            branch: None,
            title: title.to_owned(),
            origin: self.plan.origin.clone(),
            ports: false,
            hooks: Hooks::Off,
        };
        let (wt, made, missing) = blocking(move || {
            let wt = store.create(&repo, &req)?;
            let Some((plan, set_up)) = source else {
                return Ok((wt, None, None));
            };
            let missing = worktrees::copy_setup(&plan, &wt, &set_up.files).err();
            // A script that somebody has changed there since is not the
            // setup's any more.
            let as_left = Made::of(&plan.path) == set_up.scripts;
            let made = as_left.then(|| Made::of(&wt.path));
            Ok((wt, made, missing))
        })
        .await?;
        if let Some(e) = missing {
            let line = format!("{}: what the setup made is not all there: {e}", wt.name);
            shared.say(records, line);
        }
        Ok((wt, made))
    }

    /// Removes a worktree of [`PlanTrees::grow`] that nobody has worked in.
    pub(super) async fn cut(&self, wt: Worktree) {
        let store = self.store.clone();
        let name = wt.name.clone();
        let gone = blocking(move || {
            let gone = store.discard(&wt)?;
            store.forget(&gone)
        });
        if let Err(e) = gone.await {
            tracing::warn!("the worktree {name} stays: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_list_is_cut() {
        let names = |n: usize| (0..n).map(|i| format!("f{i}")).collect::<Vec<_>>();
        assert_eq!(a_few(&names(2)), "f0, f1");
        assert_eq!(a_few(&names(8)), "f0, f1, f2, f3, f4 and 3 more");
    }
}
