// SPDX-License-Identifier: GPL-3.0-or-later
//! The question before code an agent wrote runs without a sandbox (D-140):
//! asked once for each project, before the first task that changes files, and
//! only when something would run so here. The window and the command line
//! show it ([`super::RunView::question`]) and answer
//! ([`super::Harness::answer`]); the run waits for them.

use std::sync::Arc;

use termos_core::config::harness::TaskKind;
use termos_devkit::{checks as rules, trust};
use tokio::sync::mpsc;

use super::{Command, Context, Shared, attempt_for, project_commands};
use crate::backends::{self, Sandboxed};
use crate::checks;
use crate::route::Choice;

/// What would run without a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// For what there is none, and why: "what Claude Code runs (…)".
    pub missing: Vec<String>,
    /// What would run so: the project's own commands.
    pub commands: Vec<String>,
    /// The project's checks are among them.
    pub checks: bool,
    /// Now, each of them would run in the sandbox that TermOS puts around
    /// Claude Code, only without one of its own.
    pub around: bool,
}

impl Question {
    /// What a yes means, for both who ask. There is one answer for a project,
    /// and it is kept: it holds as well where nothing is around them, in
    /// another plan or for `termos check`.
    pub fn means(&self) -> &'static str {
        if self.around {
            "They run this project's code, also what an agent has just written. Now they are in TermOS's sandbox around Claude Code, and do not see your keys. A yes also holds where that sandbox is not (claude-box = \"off\", `termos check`): there they run as you, with your files, keys and network."
        } else {
            "They run this project's code, also what an agent has just written, as you: with your files, keys and network."
        }
    }

    /// The question in one line.
    pub fn title(&self) -> &'static str {
        if self.around {
            "Some commands have no sandbox of their own here. May they run without one?"
        } else {
            "There is no sandbox here for some commands. May they run without one?"
        }
    }

    /// What goes on without a yes.
    pub fn without(&self) -> &'static str {
        if self.checks {
            "they do not run, and the work is merged unchecked"
        } else {
            "they do not run, and the agents work without them; TermOS's own checks of the work are not among them"
        }
    }
}

/// The user's answer to a [`Question`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// Nobody can answer here: without them, and asked again next time.
    NotNow,
    /// The run does not start.
    Cancel,
}

/// The question, if there is one: `choices` are where the tasks that change
/// files would go, `checked` says that TermOS would run the project's checks
/// on their work. Starts programs to find out.
fn question(ctx: &Context, choices: &[(TaskKind, Choice)], checked: bool) -> Option<Question> {
    let data = ctx.data_dir.as_deref()?;
    let dir = &ctx.project;
    if !trust::unsandboxed_checks(Some(data), dir).unanswered() {
        return None;
    }
    let trusted = trust::check(Some(data), dir).allowed();
    let mut q = Question {
        missing: Vec::new(),
        commands: Vec::new(),
        checks: false,
        around: true,
    };
    if checked {
        let steps = match termos_core::project::repository(dir) {
            // In place, there are none.
            None => rules::Checks::default(),
            Some(top) => rules::find(&top, &super::checked::below(&top, dir), trusted),
        };
        let helper = ctx.api.as_ref().and_then(|a| a.helper.as_deref());
        if !steps.is_empty()
            && let Some(why) = checks::no_sandbox(helper, ctx.sandbox.as_ref())
        {
            q.missing.push(format!("the project's checks ({why})"));
            q.commands.extend(steps.all().map(|s| s.command.clone()));
            q.checks = true;
            q.around = false;
        }
    }
    let own: Vec<String> = project_commands(&ctx.config, dir, trusted)
        .into_iter()
        .filter(|c| !c.ends_with(" *"))
        .collect();
    if !own.is_empty() {
        let mut seen: Vec<&str> = Vec::new();
        for (kind, c) in choices {
            if seen.contains(&c.backend.name.as_str()) {
                continue;
            }
            seen.push(&c.backend.name);
            let attempt = attempt_for(ctx, dir, c, *kind, trusted);
            let how = backends::sandboxed(&attempt, ctx.programs.as_ref(), ctx.api.as_ref());
            q.around &= !matches!(how, Sandboxed::No(_));
            if let Sandboxed::No(why) | Sandboxed::Around(why) = how {
                q.missing
                    .push(format!("what {} runs ({why})", c.backend.title()));
                q.commands.extend(own.iter().cloned());
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    q.commands.retain(|c| seen.insert(c.clone()));
    (!q.missing.is_empty()).then_some(q)
}

/// Asks when there is something to ask, and waits for the answer. What there
/// is to say of that; `None`: the user does not want the run any more.
pub(super) async fn settle(
    ctx: &Arc<Context>,
    shared: &Shared,
    rx: &mut mpsc::UnboundedReceiver<Command>,
    choices: Vec<(TaskKind, Choice)>,
    checked: bool,
) -> Option<Vec<String>> {
    if shared.read(|v| v.asked_by.is_some()) == Some(true) {
        // One question for a helper is enough: without what nobody has allowed.
        return Some(Vec::new());
    }
    let own = Arc::clone(ctx);
    let found = tokio::task::spawn_blocking(move || question(&own, &choices, checked)).await;
    let Ok(Some(q)) = found else {
        return Some(Vec::new());
    };
    shared.update(|v| v.question = Some(q));
    shared.told_plans();
    let answer = loop {
        match rx.recv().await {
            Some(Command::Answer(a)) => break a,
            Some(Command::Stop(None)) | None => break Answer::Cancel,
            Some(_) => {}
        }
    };
    let kept = match (&ctx.data_dir, answer) {
        (Some(d), Answer::Yes | Answer::No) => {
            trust::unsandboxed_checks(Some(d), &ctx.project).save(d, answer == Answer::Yes)
        }
        _ => Ok(()),
    };
    shared.update(|v| v.question = None);
    let lost = kept
        .err()
        .map(|e| format!("The answer could not be kept: {e}"));
    (answer != Answer::Cancel).then(|| lost.into_iter().collect())
}
