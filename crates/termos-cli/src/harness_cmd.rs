// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos harness`: the coding harness from a terminal (M11c, D-099,
//! D-100): make a plan, look at it, run it; and where each kind of task
//! would go.

use std::collections::HashMap;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use clap::Subcommand;
use termos_ai::agent::SecretSlot;
use termos_ai::secrets::SecretStore;
use termos_core::config::Config;
use termos_core::config::agents::SandboxMode;
use termos_core::config::harness::{BackendKind, TaskKind};
use termos_core::paths::Paths;
use termos_core::trust::visible;
use termos_devkit::accounts::{self, Account};
use termos_devkit::cli_agents::Tool;
use termos_harness::backends::{ApiContext, Program, Programs};
use termos_harness::claude_box::{self, Around};
use termos_harness::claude_sandbox;
use termos_harness::kept::Start;
use termos_harness::plan::Plan;
use termos_harness::queue::Plans;
use termos_harness::route;
use termos_harness::runner::{
    Answer, CheckResult, Context, Harness, Phase, Question, RunView, TaskState, best,
};
use termos_harness::when;

#[derive(Debug, Subcommand)]
pub(crate) enum HarnessCmd {
    /// Make a plan for a goal and print it (nothing runs).
    Plan {
        /// Print the plan as JSON (for `termos harness run --plan`).
        #[arg(long)]
        json: bool,
        /// The project folder (default: the current one).
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Trust the project's own hooks, servers and tasks, and use its rules for
        /// agents, without asking.
        #[arg(long)]
        trust: bool,
        #[arg(required = true, trailing_var_arg = true)]
        goal: Vec<String>,
    },
    /// Plan a goal (or load a plan), show it, and run it once you agree.
    Run {
        /// Run without asking.
        #[arg(long, short)]
        yes: bool,
        /// Run this plan (JSON, as `termos harness plan --json` writes it)
        /// instead of making one.
        #[arg(long, value_name = "FILE")]
        plan: Option<PathBuf>,
        /// The project folder (default: the current one).
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Trust the project's own hooks, servers and tasks, and use its rules for
        /// agents, without asking.
        #[arg(long)]
        trust: bool,
        /// Keep the plan for later: in its turn, or `--later=22:30`,
        /// `--later="in 2h"`, `--later="after PLAN"`. TermOS starts it.
        #[arg(long, value_name = "WHEN", num_args = 0..=1, require_equals = true, default_missing_value = "")]
        later: Option<String>,
        #[arg(trailing_var_arg = true)]
        goal: Vec<String>,
    },
    /// All plans: at work, waiting, cut off and done.
    Plans,
    /// Go on with a plan that waits or was cut off (`termos harness plans`).
    GoOn { id: String },
    /// Drop a plan that nobody works on.
    Drop { id: String },
    /// Best-of-N: one prompt to several backends at once, each in a
    /// worktree of its own; their changes and the project's tests side by
    /// side (D-114).
    Best {
        /// The backends and how many attempts each: `claude:2,codex:1`.
        #[arg(long = "with", value_name = "BACKENDS")]
        with: String,
        /// The project folder (default: the current one).
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Trust the project's own hooks, servers and tasks, and use its rules for
        /// agents, without asking.
        #[arg(long)]
        trust: bool,
        #[arg(required = true, trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// The backends, their accounts and models, and where each kind of
    /// task goes.
    Status {
        /// The project folder (default: the current one).
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
    },
}

/// Claude Code and Codex as TermOS's shims would run them: TermOS's
/// install or the one on `PATH`, as the account.
pub(crate) struct ShimPrograms {
    pub paths: Paths,
    /// Where pane recordings go, if the config says so.
    pub record_dir: Option<PathBuf>,
}

impl Programs for ShimPrograms {
    fn cli(&self, kind: BackendKind, account: Option<&str>) -> Result<Program, String> {
        let tool = match kind {
            BackendKind::Claude => Tool::Claude,
            BackendKind::Codex => Tool::Codex,
            BackendKind::Api => return Err("not a CLI".into()),
        };
        let l = crate::shim::plan(&self.paths, tool, account).map_err(|e| format!("{e:#}"))?;
        // Another one on `PATH` is asked when it matters.
        let version = termos_devkit::cli_agents::installed(&self.paths.data_dir, tool)
            .filter(|i| i.path == l.program)
            .map(|i| i.version);
        let (config_dir, hide) = if tool == Tool::Claude {
            self.claude_folders(l.account.as_ref())
                .map_err(|e| format!("{e:#}"))?
        } else {
            let (get, home) = (&crate::coding_agents::env, crate::coding_agents::home());
            let dir = match &l.account {
                Some(a) => a.home(get, home.as_deref()),
                None => accounts::default_home(tool, get, home.as_deref()),
            };
            (dir, Vec::new())
        };
        let around = (tool == Tool::Claude)
            .then(|| self.around(l.account.as_ref()))
            .flatten();
        Ok(Program {
            path: l.program,
            env: l.env,
            unset: l.unset,
            secrets: l.secrets,
            account: l.account.map(|a| a.name),
            version,
            config_dir,
            state_dir: Some(self.paths.state_dir.clone()),
            hide,
            around,
        })
    }
}

impl ShimPrograms {
    /// The folder of the Claude Code account in use, and those with other
    /// sign-ins, which a task's commands must not read.
    fn claude_folders(
        &self,
        account: Option<&Account>,
    ) -> anyhow::Result<(Option<PathBuf>, Vec<PathBuf>)> {
        let (get, home) = (&crate::coding_agents::env, crate::coding_agents::home());
        let home = home.as_deref();
        let dir = match account {
            Some(a) => a.home(get, home),
            None => accounts::default_home(Tool::Claude, get, home),
        };
        let all = crate::coding_agents::accounts(&self.paths)?;
        let hide = claude_sandbox::other_sign_ins(&all, dir.as_deref(), get, home);
        Ok((dir, hide))
    }

    /// For TermOS's sandbox around Claude Code (D-159).
    fn around(&self, account: Option<&Account>) -> Option<Around> {
        let (get, home) = (&crate::coding_agents::env, crate::coding_agents::home());
        let state_file = match account {
            Some(a) => a.claude_settings(get, home.as_deref()),
            None => termos_devkit::cli_agents::claude_settings(get, home.as_deref()),
        };
        Some(Around {
            helper: std::env::current_exe().ok()?,
            paths: self.paths.clone(),
            record_dir: self.record_dir.clone(),
            state_file,
            shared: account
                .map(|a| a.shared(get, home.as_deref()))
                .unwrap_or_default(),
            profile: anthropic_profiles(home.as_deref()),
            home,
        })
    }
}

/// The folder where Claude Code and Anthropic's other programs keep sign-ins
/// of the Console and renew them, if there is one.
pub(crate) fn anthropic_profiles(home: Option<&Path>) -> Option<PathBuf> {
    crate::coding_agents::env("ANTHROPIC_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(home?.join(".config/anthropic")))
        .filter(|d| d.is_dir())
}

/// The API backends' providers that need a key.
fn keys(config: &Config) -> Vec<String> {
    route::backends(config)
        .iter()
        .filter(|b| b.kind == BackendKind::Api)
        .filter_map(|b| {
            let p = config.agents.providers.get(b.provider.as_ref()?)?;
            Some(p.key.as_ref()?.name().to_owned())
        })
        .collect()
}

/// Everything the harness needs, for the terminal.
fn context(
    paths: &Paths,
    config_path: &Path,
    project: Option<&PathBuf>,
) -> anyhow::Result<Context> {
    let config = Config::load(config_path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let project = match project {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let project = project
        .canonicalize()
        .with_context(|| format!("cannot open {}", project.display()))?;
    let store = SecretStore::open(config.secrets.store, &paths.data_dir);
    if keys(&config).iter().any(|k| store.needs_passphrase(k))
        && (std::io::stdin().is_terminal() || std::io::stderr().is_terminal())
    {
        store.unlock(crate::agents::read_hidden(&format!(
            "Passphrase for {} (for the API backends)",
            store.file().display()
        ))?)?;
    }
    let journal = Arc::new(termos_core::journal::Journal::new(
        &paths.state_dir,
        config.center.keep_days,
    ));
    Ok(Context {
        api: Some(ApiContext {
            agents: config.agents.clone(),
            secrets: Arc::new(SecretSlot::with(store)),
            paths: paths.clone(),
            helper: std::env::current_exe().ok(),
            config_file: Some(config_path.to_owned()),
            home: crate::coding_agents::home(),
            record_dir: config.record.folder(config_path),
            journal: Some(Arc::clone(&journal)),
        }),
        programs: Arc::new(ShimPrograms {
            paths: paths.clone(),
            record_dir: config.record.folder(config_path),
        }),
        data_dir: Some(paths.data_dir.clone()),
        sandbox: None,
        list: None,
        plans: Some(Plans::new(&paths.state_dir)),
        state_dir: paths.state_dir.clone(),
        journal: Some(journal),
        project,
        config,
    })
}

/// Asks a question that a line answers; `None` when the user stopped the
/// command instead: then nobody waits for a line any more.
fn ask_line(question: &str) -> Option<String> {
    let _waits = crate::pane::Waits::begins(termos_term::program_status::Kind::Question);
    eprint!("{question} ");
    let _ = std::io::stderr().flush();
    let (tx, rx) = std::sync::mpsc::channel();
    if let Ok(mut asking) = ASKING.lock() {
        *asking = Some(tx.clone());
    }
    // It may have come before.
    if STOPPED.load(Ordering::SeqCst) {
        return None;
    }
    // Reading cannot be given up: this thread goes with the command.
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        let _ = tx.send(Some(line));
    });
    let line = rx.recv().ok().flatten();
    if let Ok(mut asking) = ASKING.lock() {
        *asking = None;
    }
    line.filter(|_| !STOPPED.load(Ordering::SeqCst))
}

/// Whether code of the project may run without a sandbox: asked in a
/// terminal; elsewhere it does not, and TermOS asks the next time.
fn ask_unsandboxed(q: &Question) -> Answer {
    match q.around {
        true => eprintln!("There is no sandbox of its own here for:"),
        false => eprintln!("There is no sandbox here for:"),
    }
    for m in &q.missing {
        eprintln!("  {}", visible(m));
    }
    let commands: Vec<String> = q
        .commands
        .iter()
        .map(|c| format!("`{}`", visible(c)))
        .collect();
    eprintln!("It is about {}.", commands.join(", "));
    eprintln!("{}", q.means());
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "termos: nobody can answer here (in a terminal, TermOS asks): {}",
            q.without()
        );
        return Answer::NotNow;
    }
    eprintln!("Without a yes {}.", q.without());
    match ask_line("Run them without a sandbox, here and from now on? [y/N]") {
        None => Answer::Cancel,
        // The terminal is gone.
        Some(line) if line.is_empty() => Answer::NotNow,
        Some(line) => match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => Answer::Yes,
            _ => Answer::No,
        },
    }
}

/// Waits for the view to change (or a second to pass) until `done`; a
/// question of the run is asked meanwhile.
fn follow(h: &Harness, rx: &std::sync::mpsc::Receiver<()>, mut on: impl FnMut(&RunView) -> bool) {
    let mut asked = None;
    loop {
        let question = h.view.lock().ok().and_then(|v| v.question.clone());
        if question.is_some() && question != asked && !was_stopped() {
            h.answer(question.as_ref().map_or(Answer::NotNow, ask_unsandboxed));
        }
        asked = question;
        let finished = h.view.lock().map(|v| on(&v)).unwrap_or(true);
        if finished {
            return;
        }
        let _ = rx.recv_timeout(Duration::from_secs(1));
        while rx.try_recv().is_ok() {}
    }
}

fn print_plan(v: &RunView) {
    println!(
        "Plan: {}",
        if v.summary.is_empty() {
            &v.goal
        } else {
            &v.summary
        }
    );
    if let Some(p) = &v.planner {
        println!("  planned by {p}");
    }
    for t in &v.tasks {
        let deps = if t.task.depends_on.is_empty() {
            String::new()
        } else {
            format!("  (after {})", t.task.depends_on.join(", "))
        };
        println!(
            "  {:<4} {:<11} {}{deps}",
            t.task.id,
            t.task.kind.name(),
            t.task.title
        );
        let tries: Vec<String> = t.route.choices.iter().map(|c| c.describe()).collect();
        println!(
            "       → {}",
            if tries.is_empty() {
                format!("no backend can take it ({})", t.route.explain())
            } else {
                tries.join(", then ")
            }
        );
    }
    for n in &v.notes {
        println!("  note: {}", visible(n));
    }
}

fn ask_yes() -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    // Without a line at all the terminal is gone, which is no yes.
    let answer = ask_line("Run it? [Y/n]").filter(|a| !a.is_empty());
    answer.is_some_and(|a| ["", "y", "yes"].contains(&a.trim().to_ascii_lowercase().as_str()))
}

/// Whether the user stopped the command.
fn was_stopped() -> bool {
    STOPPED.load(Ordering::SeqCst)
}

fn seconds(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// Plans `goal`, waiting; `Err` with the reason when planning failed.
fn plan_goal(h: &Harness, rx: &std::sync::mpsc::Receiver<()>, goal: &str) -> anyhow::Result<()> {
    h.plan(goal);
    let mut said = String::new();
    let mut failed = None;
    follow(h, rx, |v| match &v.phase {
        Phase::Planning(by) => {
            if !by.is_empty() && *by != said {
                eprintln!("termos: planning with {by}…");
                said.clone_from(by);
            }
            false
        }
        Phase::Failed(why) => {
            failed = Some((why.clone(), v.raw_plan.clone()));
            true
        }
        Phase::Idle => false,
        _ => true,
    });
    if let Some((why, raw)) = failed {
        if let Some(raw) = raw {
            eprintln!("The planner answered:\n{raw}");
        }
        bail!("{why}");
    }
    Ok(())
}

pub(crate) fn harness_command(
    action: &HarnessCmd,
    paths: &Paths,
    config_path: &Path,
) -> anyhow::Result<ExitCode> {
    match action {
        HarnessCmd::Status { project } => status(paths, config_path, project.as_ref()),
        HarnessCmd::Best {
            with,
            project,
            trust,
            prompt,
        } => {
            settle(paths, config_path, project.as_ref(), *trust)?;
            let (h, rx) = start(paths, config_path, project.as_ref())?;
            let spec = termos_harness::runner::best::parse_spec(with, h.config())
                .map_err(anyhow::Error::msg)?;
            h.best(&prompt.join(" "), spec);
            // Under way before the printer looks for its end.
            follow(&h, &rx, |v| v.phase != Phase::Idle || was_stopped());
            let code = run_to_end(&h, &rx, 0)?;
            let v = h
                .view
                .lock()
                .map(|v| v.clone())
                .map_err(|_| anyhow::anyhow!("the run is gone"))?;
            if !v.tasks.is_empty() {
                print_attempts(&v);
            }
            Ok(code)
        }
        HarnessCmd::Plan {
            json,
            project,
            trust,
            goal,
        } => {
            settle(paths, config_path, project.as_ref(), *trust)?;
            let (h, rx) = start(paths, config_path, project.as_ref())?;
            plan_goal(&h, &rx, &goal.join(" "))?;
            let v = h
                .view
                .lock()
                .map(|v| v.clone())
                .map_err(|_| anyhow::anyhow!("the plan is gone"))?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&v.plan())?);
            } else {
                print_plan(&v);
            }
            Ok(ExitCode::SUCCESS)
        }
        HarnessCmd::Run {
            yes,
            plan,
            project,
            trust,
            later,
            goal,
        } => {
            // Before anything is planned.
            let when = later.as_deref().map(when::read).transpose();
            let when = when.map_err(anyhow::Error::msg)?;
            settle(paths, config_path, project.as_ref(), *trust)?;
            let (h, rx) = start(paths, config_path, project.as_ref())?;
            match plan {
                Some(file) => {
                    let text = std::fs::read_to_string(file)
                        .with_context(|| format!("cannot read {}", file.display()))?;
                    let mut p: Plan = serde_json::from_str(&text)
                        .with_context(|| format!("{} is not a plan", file.display()))?;
                    if !goal.is_empty() {
                        p.goal = goal.join(" ");
                    }
                    h.load(p).map_err(|e| anyhow::anyhow!("{e}"))?;
                }
                None if goal.is_empty() => bail!("give a goal, or a plan with --plan FILE"),
                None => plan_goal(&h, &rx, &goal.join(" "))?,
            }
            let v = h
                .view
                .lock()
                .map(|v| v.clone())
                .map_err(|_| anyhow::anyhow!("the plan is gone"))?;
            print_plan(&v);
            if v.phase == Phase::Review {
                if !*yes && !ask_yes() {
                    if was_stopped() {
                        return Ok(ExitCode::FAILURE);
                    }
                    println!("Not run (`--yes` runs without asking).");
                    return Ok(ExitCode::SUCCESS);
                }
                if let Some(when) = when {
                    return keep_for_later(&h, &rx, &v.id, when, paths);
                }
                h.run();
            }
            run_to_end(&h, &rx, v.notes.len())
        }
        HarnessCmd::Plans => {
            print_plans(&Plans::new(&paths.state_dir));
            Ok(ExitCode::SUCCESS)
        }
        HarnessCmd::GoOn { id } => {
            let plans = Plans::new(&paths.state_dir);
            let project = plans.store().load(id).map_err(|e| no_plan(id, &e))?.project;
            let ctx = context(paths, config_path, Some(&project))?;
            plans.can_run(Arc::new(move |_| Ok(ctx.clone())));
            let h = plans.take(id, false).map_err(anyhow::Error::msg)?;
            let rx = listen(&h)?;
            h.go_on();
            run_to_end(&h, &rx, 0)
        }
        HarnessCmd::Drop { id } => {
            let plans = Plans::new(&paths.state_dir);
            plans.store().load(id).map_err(|e| no_plan(id, &e))?;
            if !plans.store().remove(id)? {
                bail!("a TermOS works on it: stop it there first");
            }
            plans.poke();
            println!("Dropped.");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn no_plan(id: &str, e: &termos_harness::kept::KeptError) -> anyhow::Error {
    anyhow::anyhow!("there is no plan {id} (`termos harness plans`): {e}")
}

fn keep_for_later(
    h: &Harness,
    rx: &std::sync::mpsc::Receiver<()>,
    id: &str,
    when: Start,
    paths: &Paths,
) -> anyhow::Result<ExitCode> {
    h.queue(when);
    let mut why = None;
    follow(h, rx, |v| {
        why = v.notes.last().cloned();
        v.phase == Phase::Idle || was_stopped()
    });
    if Plans::new(&paths.state_dir).store().load(id).is_err() {
        bail!("it could not be kept: {}", why.unwrap_or_default());
    }
    println!("Kept as {id}: TermOS starts it (`termos harness plans`, plans.open).");
    Ok(ExitCode::SUCCESS)
}

fn print_plans(plans: &Plans) {
    let all = termos_harness::plans_app::listed(plans);
    if all.is_empty() {
        println!("No plans yet (`termos harness run`).");
    }
    for p in all {
        println!("{}  {}", p.id, visible(&p.goal));
        println!("{:<w$}  {}", "", visible(&p.stands), w = p.id.len());
    }
}

/// The questions about the project's own commands, before a CLI starts there
/// (D-131), and about its rules, when some backend would be told of them.
fn settle(
    paths: &Paths,
    config_path: &Path,
    project: Option<&PathBuf>,
    trust: bool,
) -> anyhow::Result<()> {
    let dir = match project {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let trusted = crate::trust_cmd::settle(paths, &dir, trust)?;
    let config = Config::load(config_path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let found = termos_core::rules::ForAgents::find(&dir);
    if termos_harness::backends::passes(&config, trusted, &found) {
        crate::trust_cmd::settle_rules(paths, &dir, &found, trust)?;
    }
    Ok(())
}

fn start(
    paths: &Paths,
    config_path: &Path,
    project: Option<&PathBuf>,
) -> anyhow::Result<(Harness, std::sync::mpsc::Receiver<()>)> {
    let ctx = context(paths, config_path, project)?;
    let h = Harness::start(ctx)?;
    let rx = listen(&h)?;
    Ok((h, rx))
}

/// Told when it changes; Ctrl-C stops it.
fn listen(h: &Harness) -> anyhow::Result<std::sync::mpsc::Receiver<()>> {
    let (tx, rx) = std::sync::mpsc::channel();
    h.set_waker(termos_core::app::AppWaker::new(move || {
        let _ = tx.send(());
    }));
    // Ctrl-C stops the run (and the CLIs it started), then exits.
    let stopper = h.clone();
    std::thread::Builder::new()
        .name("termos-harness-ctrl-c".into())
        .spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(async {
                    if asked_to_stop().await {
                        STOPPED.store(true, Ordering::SeqCst);
                        eprintln!("\ntermos: stopping…");
                        // One that only waits is kept as it is.
                        let paused = stopper
                            .view
                            .lock()
                            .is_ok_and(|v| matches!(v.phase, Phase::Paused { .. }));
                        match paused {
                            true => stopper.leave(),
                            false => stopper.stop(None),
                        }
                        if let Ok(asking) = ASKING.lock()
                            && let Some(answer) = asking.as_ref()
                        {
                            let _ = answer.send(None);
                        }
                    }
                });
            }
        })?;
    Ok(rx)
}

/// The user stopped the run, so it did not succeed.
static STOPPED: AtomicBool = AtomicBool::new(false);

/// Who waits for an answer now ([`ask_line`]): stopping is one too.
static ASKING: Mutex<Option<std::sync::mpsc::Sender<Option<String>>>> = Mutex::new(None);

/// Whether a closed terminal is to be ignored, as `nohup` asks.
#[cfg(unix)]
#[allow(unsafe_code)]
fn ignores_hang_up() -> bool {
    let mut now = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: with no new action it only writes the current one to `now`,
    // which is as large as it must be; all zeroes is a valid value of it.
    unsafe {
        libc::sigaction(libc::SIGHUP, std::ptr::null(), now.as_mut_ptr()) == 0
            && now.assume_init().sa_sigaction == libc::SIG_IGN
    }
}

/// Waits for Ctrl-C, for the terminal to close, or for a request to end.
/// What the run started has sessions of its own, so it would go on.
pub(crate) async fn asked_to_stop() -> bool {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let hang_up = if ignores_hang_up() {
            None
        } else {
            signal(SignalKind::hangup()).ok()
        };
        let hung_up = async {
            match hang_up {
                Some(mut h) => h.recv().await,
                None => std::future::pending().await,
            }
        };
        let Ok(mut end) = signal(SignalKind::terminate()) else {
            return tokio::signal::ctrl_c().await.is_ok();
        };
        tokio::select! {
            c = tokio::signal::ctrl_c() => c.is_ok(),
            _ = hung_up => {
                // Nobody reads what is printed there now, and printing must
                // not end this before the rest has stopped.
                use std::io::IsTerminal as _;
                if let Ok(null) = std::fs::File::options().write(true).open("/dev/null") {
                    if std::io::stdout().is_terminal() {
                        let _ = rustix::stdio::dup2_stdout(&null);
                    }
                    if std::io::stderr().is_terminal() {
                        let _ = rustix::stdio::dup2_stderr(&null);
                    }
                }
                true
            }
            _ = end.recv() => true,
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.is_ok()
}

/// The attempts of a best-of-N side by side, and how to keep one.
fn print_attempts(v: &RunView) {
    println!();
    println!("Attempts:");
    for t in &v.tasks {
        let changes = t
            .changes
            .map(|(a, r, f)| format!("+{a} -{r} in {f} file{}", if f == 1 { "" } else { "s" }))
            .unwrap_or_else(|| "no changes".into());
        let tests = match &t.check {
            Some(c) => match c.result {
                CheckResult::Passed => "tests passed",
                CheckResult::Failed => "tests failed",
                CheckResult::NoTests => "no tests",
            },
            None if t.log.iter().any(|l| l.starts_with(best::NOT_RUN)) => "tests not run",
            None => "no test task",
        };
        println!(
            "  {:<3} {:<34} {:<22} {:<13} {}",
            t.task.id,
            t.by.as_deref().unwrap_or(&t.task.title),
            changes,
            tests,
            t.worktree.as_deref().unwrap_or("(no worktree)")
        );
        if let Some(held) = &t.held {
            println!("      {held}");
        }
        if let Some(id) = t.check.as_ref().and_then(|c| c.log.as_ref()) {
            println!(
                "      all of its tests' output: run {id}, which agents read with `read_output`"
            );
        }
    }
    println!();
    println!(
        "Keep the one you want: look at it (`termos worktree status NAME`, or `worktree.review NAME` in TermOS), \
         merge it or open a pull request (`termos worktree merge NAME`, `termos worktree pr NAME`), \
         and discard the others (`termos worktree discard NAME --yes`). In TermOS's harness window, ⏎ keeps one."
    );
}

/// Prints the run as it goes, `notes` of its notes being printed already;
/// exits non-zero when a task did not finish, or the merged work fails its
/// checks.
fn run_to_end(
    h: &Harness,
    rx: &std::sync::mpsc::Receiver<()>,
    mut notes: usize,
) -> anyhow::Result<ExitCode> {
    // What was printed of each task: log lines and its state.
    let mut printed: HashMap<String, (usize, String)> = HashMap::new();
    let mut end = None;
    let mut checking = false;
    let mut setting_up = None;
    let mut pause = None;
    let mut id = String::new();
    follow(h, rx, |v| {
        let now = Instant::now();
        if v.setting_up != setting_up {
            setting_up.clone_from(&v.setting_up);
            if let Some(command) = &setting_up {
                println!("Setting up the plan's worktree: {}", visible(command));
            }
        }
        for n in v.notes.iter().skip(notes) {
            println!("note: {}", visible(n));
        }
        notes = notes.max(v.notes.len());
        if v.checking && !std::mem::replace(&mut checking, true) {
            println!("Checking the result…");
        }
        for t in &v.tasks {
            let entry = printed.entry(t.task.id.clone()).or_default();
            for line in t.log.iter().skip(entry.0) {
                println!("[{}] {line}", t.task.id);
            }
            entry.0 = t.log.len();
            let state = format!("{:?}", t.state);
            if state != entry.1 {
                entry.1 = state;
                let took = t.elapsed(now).map(seconds).unwrap_or_default();
                match &t.state {
                    TaskState::Done if t.failing() => {
                        println!(
                            "[{}] merged after {took}, though its checks fail",
                            t.task.id
                        );
                    }
                    TaskState::Done => println!(
                        "[{}] done in {took}: {}",
                        t.task.id,
                        termos_harness::events::one_line(t.result.as_deref().unwrap_or(""), 160)
                    ),
                    TaskState::Failed(why) => {
                        println!("[{}] failed after {took}: {why}", t.task.id)
                    }
                    TaskState::Skipped(why) => println!("[{}] not run: {why}", t.task.id),
                    TaskState::Stopped => println!("[{}] stopped", t.task.id),
                    TaskState::Waiting | TaskState::Running => {}
                }
            }
        }
        if !v.id.is_empty() {
            id.clone_from(&v.id);
        }
        if let Phase::Paused { why, until, waits } = &v.phase
            && pause.as_ref() != Some(&v.phase)
        {
            pause = Some(v.phase.clone());
            let until = until.map(when::at);
            match until.filter(|_| *waits) {
                Some(t) => println!("{}: it goes on at {t} (Ctrl+C: later)", visible(why)),
                None => println!("It stopped in the middle: {}", visible(why)),
            }
        }
        match v.phase {
            // Nobody waits here for what is far away.
            Phase::Paused { waits: false, .. } if v.question.is_none() => {
                end = Some((usize::MAX, v.clone()));
                true
            }
            Phase::Finished { failed } => {
                end = Some((failed, v.clone()));
                true
            }
            Phase::Failed(_) | Phase::Idle => {
                end = Some((usize::MAX, v.clone()));
                true
            }
            // Stopped before it began.
            Phase::Review if was_stopped() => {
                end = Some((usize::MAX, v.clone()));
                true
            }
            _ => false,
        }
    });
    let Some((failed, v)) = end else {
        bail!("the harness stopped");
    };
    if matches!(v.phase, Phase::Paused { .. }) || (v.phase == Phase::Idle && pause.is_some()) {
        println!(
            "It is kept with all it has done. Go on: `termos harness go-on {id}`, or in TermOS (plans.open)."
        );
        return Ok(ExitCode::FAILURE);
    }
    if matches!(v.phase, Phase::Review | Phase::Idle) {
        println!("Not run.");
        return Ok(ExitCode::FAILURE);
    }
    let tokens = v.tokens();
    let estimate: f64 = v.tasks.iter().filter_map(|t| t.estimate).sum();
    println!();
    println!(
        "{} of {} tasks done · {} tokens · API ${:.4}{}",
        v.tasks.len() - failed.min(v.tasks.len()),
        v.tasks.len(),
        tokens.total(),
        v.spent,
        if estimate > 0.0 {
            format!(" (the CLIs' own estimate: ${estimate:.4}, under your plans)")
        } else {
            String::new()
        }
    );
    println!("Hand-offs: `termos audit show harness-{}`", v.id);
    match &v.checked {
        Some(c) => println!("Checks on the result: {}", c.words()),
        None if v.unchecked => println!("The work is unchecked: TermOS ran no check on it."),
        None if v.not_checked().is_some() => println!("Checks on the result: not run"),
        None => {}
    }
    if v.failing() {
        for t in v.tasks.iter().filter(|t| t.failing()) {
            let how = t.checked.as_ref().map(|c| c.words()).unwrap_or_default();
            println!("! {} {}: {how}", t.task.id, t.task.title);
        }
    }
    if let Some(w) = &v.worktree {
        println!(
            "{} on branch {} in {}: `termos worktree status {}`, then merge, pr or discard it.",
            if failed == 0 {
                "The result is"
            } else {
                "What was merged so far is"
            },
            w.branch,
            w.path.display(),
            w.name
        );
    }
    for t in &v.tasks {
        // A failure's text says where its work is and how to go on.
        let how = match t.state {
            TaskState::Done => t.by.as_deref().unwrap_or(""),
            TaskState::Failed(_) => "failed",
            _ => continue,
        };
        if let Some(r) = &t.result {
            println!();
            println!("── {} {} ({how})", t.task.id, t.task.title);
            println!("{}", r.trim());
        }
    }
    Ok(if failed == 0 && !was_stopped() && !v.failing() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn status(
    paths: &Paths,
    config_path: &Path,
    project: Option<&PathBuf>,
) -> anyhow::Result<ExitCode> {
    let ctx = context(paths, config_path, project)?;
    let all = route::backends(&ctx.config);
    println!("Backends, in the order they are tried:");
    for b in &all {
        let state = match b.kind {
            BackendKind::Claude | BackendKind::Codex => {
                match ctx.programs.cli(b.kind, b.account.as_deref()) {
                    Ok(p) => format!("ready ({})", p.path.display()),
                    Err(e) => e,
                }
            }
            BackendKind::Api => {
                let p = b.provider.as_deref().unwrap_or(&b.name);
                if ctx.config.agents.providers.contains_key(p) {
                    format!("API, provider {p}")
                } else {
                    format!("no provider named {p} in [agents.providers]")
                }
            }
        };
        println!("  {:<14} {}", b.name, b.title());
        println!("  {:<14} {state}", "");
        let models: Vec<String> = termos_core::config::harness::Tier::ALL
            .iter()
            .map(|t| {
                format!(
                    "{} {}",
                    t.name(),
                    b.models.get(*t).unwrap_or(if b.is_subscription() {
                        "(its default)"
                    } else {
                        "(unset)"
                    })
                )
            })
            .collect();
        println!("  {:<14} {}", "", models.join(" · "));
    }
    println!();
    println!("Where each kind of task goes:");
    let live = LiveNow { ctx: &ctx };
    for kind in TaskKind::ALL {
        let r = route::route(&ctx.config.harness, &all, kind, None, &live);
        println!("  {}", r.explain());
    }
    let trusted = termos_devkit::trust::check(ctx.data_dir.as_deref(), &ctx.project).allowed();
    let commands = termos_harness::runner::allowed_commands(&ctx.config, &ctx.project, trusted);
    println!();
    if commands.is_empty() {
        println!("Commands tasks may run: none (add some with [harness] allow-commands)");
    } else {
        println!("Commands tasks may run: {}", commands.join(", "));
    }
    for b in all.iter().filter(|b| b.kind == BackendKind::Claude) {
        let Ok(p) = ctx.programs.cli(b.kind, b.account.as_deref()) else {
            continue;
        };
        let h = &ctx.config.harness;
        let how = claude_sandbox::describe(h.claude_sandbox, &p);
        println!("{} runs them {how}", b.title());
        let how = claude_box::describe(h, &p, &ctx.project);
        println!("{} itself runs {how}", b.title());
    }
    for n in route::unknown_names(&ctx.config) {
        println!("note: [harness] names `{n}`, which is not a backend");
    }
    let h = &ctx.config.harness;
    println!(
        "Settings: fallback {} · {} reads at a time · at most {} tasks · {} minutes a task · API budget {}{}",
        if h.fallback { "on" } else { "off" },
        h.parallel,
        h.max_tasks,
        h.task_minutes,
        if h.budget_usd > 0.0 {
            format!("${:.2} a plan", h.budget_usd)
        } else {
            "none".into()
        },
        if h.auto_run > 0 {
            format!(
                " · plans of up to {} tasks start without asking",
                h.auto_run
            )
        } else {
            String::new()
        }
    );
    Ok(ExitCode::SUCCESS)
}

/// Availability as `termos harness status` sees it.
struct LiveNow<'a> {
    ctx: &'a Context,
}

impl route::Availability for LiveNow<'_> {
    fn unavailable(&self, b: &route::Backend) -> Option<String> {
        match b.kind {
            BackendKind::Claude | BackendKind::Codex => {
                let program = self.ctx.programs.cli(b.kind, b.account.as_deref());
                let boxed = b.kind == BackendKind::Claude
                    && self.ctx.config.harness.claude_box != SandboxMode::Off;
                program.map_or_else(Some, |p| p.not_outside().filter(|_| !boxed))
            }
            BackendKind::Api => {
                let p = b.provider.as_deref().unwrap_or(&b.name);
                (!self.ctx.config.agents.providers.contains_key(p))
                    .then(|| format!("no provider named {p} in [agents.providers]"))
            }
        }
    }
}
