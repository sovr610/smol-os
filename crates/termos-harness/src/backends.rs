// SPDX-License-Identifier: GPL-3.0-or-later
//! Running one task on one backend (D-099, D-100).
//!
//! - **Claude Code:** `claude -p --output-format stream-json --verbose`,
//!   the prompt on standard input. A task that changes files gets
//!   `--permission-mode acceptEdits` and `--allowedTools` with the allowed
//!   commands; a read-only one has editing and shell tools taken away.
//!   Headless, anything else it would ask for is refused (and reported).
//! - **Codex CLI:** `codex exec --json`, the prompt on standard input, in
//!   its own sandbox: `workspace-write` (no network) for tasks that change
//!   files, `read-only` otherwise.
//! - **API:** TermOS's own agent ([`termos_ai::agent::ask`]), unattended:
//!   edits in the project and the allowed commands, or read-only.
//!
//! The CLIs run as the backend's account (their folder variable, through
//! [`Programs`]), in the project folder, and are stopped (with what they
//! started) when the task is stopped or runs out of time.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use termos_ai::agent::{SecretSlot, View};
use termos_ai::tools::Headless;
use termos_core::config::agents::AgentsConfig;
use termos_core::config::harness::BackendKind;
use termos_core::journal::Journal;
use termos_core::paths::Paths;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::watch;

use crate::events::{self, Event, Failure, Tokens};
use crate::route::Choice;

/// How to start a CLI as an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub path: PathBuf,
    pub env: Vec<(String, String)>,
    /// Variables removed from the inherited environment (credentials that
    /// would override the account's own sign-in, D-112).
    pub unset: Vec<String>,
    /// The account's API key, when it uses one.
    pub secrets: termos_core::secret_env::SecretEnv,
    /// The account it runs as, for showing (`work`; `None`: the default).
    pub account: Option<String>,
}

/// Where the CLIs are: the `termos` binary finds them through its shims'
/// logic (TermOS's install or `PATH`, with the account's folder); tests
/// give stand-ins.
pub trait Programs: Send + Sync {
    /// `kind` (Claude Code or Codex) as `account` (`None`: the one in
    /// use), or why it cannot run.
    fn cli(&self, kind: BackendKind, account: Option<&str>) -> Result<Program, String>;
}

/// What TermOS's own agent needs for API tasks.
#[derive(Clone)]
pub struct ApiContext {
    pub agents: AgentsConfig,
    pub secrets: Arc<SecretSlot>,
    pub paths: Paths,
    /// The `termos` binary (sandbox helper, model router).
    pub helper: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// Where pane recordings go, if the config says so.
    pub record_dir: Option<PathBuf>,
    pub journal: Option<Arc<Journal>>,
}

impl std::fmt::Debug for ApiContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiContext").finish_non_exhaustive()
    }
}

/// One try of a task on one backend.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub choice: Choice,
    pub prompt: String,
    /// The task may change files.
    pub writes: bool,
    pub project: PathBuf,
    /// Commands it may run (patterns), for tasks that change files.
    pub commands: Vec<String>,
    /// The project may run its own hooks and MCP servers (D-131). Claude
    /// Code runs them in `-p` without asking; Codex does not in a project
    /// it does not trust.
    pub trusted: bool,
    pub timeout: Duration,
}

/// What came of an attempt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    /// The answer, or what went wrong.
    pub text: String,
    /// The answers of its turns, the last one last: work left in the
    /// background opens another turn. Empty with one answer.
    pub answers: Vec<String>,
    /// A plan's usage or rate limit was reached.
    pub limit: bool,
    pub stopped: bool,
    pub tokens: Tokens,
    /// US dollars charged (API backends, where prices are known).
    pub cost: Option<f64>,
    /// The CLI's own estimate (not charged under a plan).
    pub estimate: Option<f64>,
    /// Its session, to continue it (`claude --resume`, `codex resume`, an
    /// agent window).
    pub session: Option<String>,
    pub account: Option<String>,
    /// What it was not allowed to do.
    pub denied: Vec<String>,
    /// Its changes are not in the plan's branch: they conflicted, even on
    /// top of it (worktrees, D-113), or have credentials in them, or a
    /// repository (D-131). The plan stops for the user.
    pub conflict: bool,
}

/// Something to show while a task runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// A tool it used: its name and what on.
    Tool { name: String, detail: String },
    /// Text from the model (its latest message).
    Text(String),
}

/// Reads one line a CLI printed.
type LineReader = fn(&str) -> Vec<Event>;

/// The tools Claude Code may not use in a read-only task.
const CLAUDE_EDIT_TOOLS: &[&str] = &[
    "Edit",
    "Write",
    "MultiEdit",
    "NotebookEdit",
    "Bash",
    // An MCP server's tools may change anything.
    "mcp__*",
];

/// The most of a project's rules passed as text.
const MAX_RULES: usize = 32 * 1024;

/// The project's `CLAUDE.md`, for a prompt: Claude Code does not read it
/// itself when the project's settings are left out.
fn project_rules(project: &Path) -> Option<String> {
    let mut out = String::new();
    let top = project.ancestors().find(|d| d.join(".git").exists());
    let mut folders = vec![project];
    if let Some(t) = top.filter(|t| *t != project) {
        folders.insert(0, t);
    }
    for d in folders {
        for name in ["CLAUDE.md", ".claude/CLAUDE.md"] {
            // Not through a link out of the repository: it could name a
            // file with keys, and this goes to the model.
            let from = top.unwrap_or(project);
            let Some(text) = termos_devkit::trust::read_inside(from, &d.join(name), 1 << 20) else {
                continue;
            };
            let room = MAX_RULES.saturating_sub(out.len());
            out.extend(text.chars().scan(0usize, |used, c| {
                *used += c.len_utf8();
                (*used <= room).then_some(c)
            }));
            out.push('\n');
        }
    }
    (!out.trim().is_empty()).then(|| {
        format!("\n\nThe project's CLAUDE.md, its conventions for work on it:\n<project-rules>\n{out}</project-rules>\n")
    })
}

/// A command pattern as a Claude Code permission rule: `cargo test*` →
/// `Bash(cargo test:*)`, `make` → `Bash(make)`. `None` for a pattern it
/// cannot say as narrowly (a `*` inside).
pub fn claude_rule(pattern: &str) -> Option<String> {
    let p = pattern.trim();
    if p.is_empty() {
        return None;
    }
    match p.strip_suffix('*') {
        Some(prefix) if !prefix.contains('*') => {
            let prefix = prefix.trim_end();
            (!prefix.is_empty()).then(|| format!("Bash({prefix}:*)"))
        }
        Some(_) => None,
        None if p.contains('*') => None,
        None => Some(format!("Bash({p})")),
    }
}

/// `claude`'s arguments for an attempt (the prompt goes on stdin).
/// Without `trusted`, only the user's own settings count: the project's
/// hooks, variables and MCP servers stay out (TermOS's hooks and server
/// are in the user's).
pub fn claude_args(
    model: Option<&str>,
    writes: bool,
    commands: &[String],
    trusted: bool,
) -> Vec<String> {
    let mut a: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose"]
        .map(String::from)
        .to_vec();
    if let Some(m) = model {
        a.extend(["--model".into(), m.to_owned()]);
    }
    if !trusted {
        a.extend(["--setting-sources".into(), "user".into()]);
    }
    if writes {
        a.extend(["--permission-mode".into(), "acceptEdits".into()]);
        let rules: Vec<String> = commands.iter().filter_map(|c| claude_rule(c)).collect();
        if !rules.is_empty() {
            a.push("--allowedTools".into());
            a.extend(rules);
        }
    } else {
        a.extend(["--permission-mode".into(), "default".into()]);
        a.push("--disallowedTools".into());
        a.extend(CLAUDE_EDIT_TOOLS.iter().map(|t| (*t).to_owned()));
    }
    a
}

/// `codex`'s arguments for an attempt (the prompt goes on stdin).
pub fn codex_args(model: Option<&str>, writes: bool, project: &Path) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "exec".into(),
        "--json".into(),
        "--skip-git-repo-check".into(),
        "--cd".into(),
        project.display().to_string(),
        "--sandbox".into(),
        if writes {
            "workspace-write"
        } else {
            "read-only"
        }
        .into(),
    ];
    if let Some(m) = model {
        a.extend(["--model".into(), m.to_owned()]);
    }
    // The prompt, from standard input.
    a.push("-".into());
    a
}

/// Runs an attempt. `stop` turning true stops it.
pub async fn run(
    a: &Attempt,
    programs: &dyn Programs,
    api: Option<&ApiContext>,
    progress: Arc<dyn Fn(Progress) + Send + Sync>,
    stop: watch::Receiver<bool>,
) -> Outcome {
    let b = &a.choice.backend;
    let model = a.choice.model.as_deref();
    match b.kind {
        BackendKind::Claude | BackendKind::Codex => {
            let program = match programs.cli(b.kind, b.account.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    return Outcome {
                        text: e,
                        ..Outcome::default()
                    };
                }
            };
            let (args, parse): (Vec<String>, LineReader) = if b.kind == BackendKind::Claude {
                (
                    claude_args(model, a.writes, &a.commands, a.trusted),
                    events::claude_line,
                )
            } else {
                (codex_args(model, a.writes, &a.project), events::codex_line)
            };
            let mut prompt = a.prompt.clone();
            if b.kind == BackendKind::Claude
                && !a.trusted
                && let Some(rules) = project_rules(&a.project)
            {
                prompt.push_str(&rules);
            }
            let mut out = run_cli(&program, &args, a, prompt, parse, &progress, stop).await;
            out.account = program.account;
            out
        }
        BackendKind::Api => match api {
            Some(api) => run_api(a, api, progress, stop).await,
            None => Outcome {
                text: "API backends are not available here".into(),
                ..Outcome::default()
            },
        },
    }
}

/// The last lines a program wrote to stderr, for its error.
fn tail(lines: &[String]) -> String {
    let start = lines.len().saturating_sub(3);
    lines[start..].join(" / ")
}

async fn run_cli(
    program: &Program,
    args: &[String],
    a: &Attempt,
    prompt: String,
    parse: LineReader,
    progress: &Arc<dyn Fn(Progress) + Send + Sync>,
    mut stop: watch::Receiver<bool>,
) -> Outcome {
    let mut cmd = tokio::process::Command::new(&program.path);
    cmd.args(args)
        .current_dir(&a.project)
        .envs(program.env.iter().map(|(k, v)| (k, v)))
        .envs(program.secrets.exposed())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        // Their hooks would report to the pane the harness was started
        // in, as if its own agent waited (D-116).
        .env_remove("TERMOS_PANE");
    for v in termos_core::outer_terminal::inherited()
        .iter()
        .chain(&program.unset)
    {
        cmd.env_remove(v);
    }
    // Its own process group (Unix) or job (Windows, started suspended
    // until it is in the job), so stopping it stops what it started.
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(termos_devkit::job::CREATE_SUSPENDED);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Outcome {
                text: format!("cannot start {}: {e}", program.path.display()),
                ..Outcome::default()
            };
        }
    };
    #[cfg(windows)]
    let job = match child
        .raw_handle()
        .zip(child.id())
        .ok_or_else(|| std::io::Error::other("the program exited before it started"))
        .and_then(|(process, pid)| termos_devkit::job::Job::start(process, pid))
    {
        Ok(job) => job,
        Err(e) => {
            let _ = child.start_kill();
            return Outcome {
                text: format!("cannot start {}: {e}", program.path.display()),
                ..Outcome::default()
            };
        }
    };
    #[cfg(not(windows))]
    let job = ();
    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move {
            let _ = stdin.write_all(prompt.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
    }
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    if let Some(stderr) = child.stderr.take() {
        let errors = Arc::clone(&errors);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if let Ok(mut e) = errors.lock() {
                    if e.len() >= 200 {
                        e.remove(0);
                    }
                    e.push(l);
                }
            }
        });
    }
    let mut out = Outcome::default();
    let mut last_text = String::new();
    // Claude Code's results, one for each turn, and whether it failed.
    let mut results: Vec<(String, bool)> = Vec::new();
    let mut completed = false;
    let mut problem: Option<Failure> = None;
    let mut failures: Vec<String> = Vec::new();
    let deadline = tokio::time::sleep(a.timeout);
    tokio::pin!(deadline);
    let mut lines = child.stdout.take().map(|s| BufReader::new(s).lines());
    let mut ended_early: Option<&str> = None;
    if let Some(lines) = lines.as_mut() {
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    for e in parse(&line) {
                        match e {
                            Event::Started { session, .. } => out.session = session.or(out.session.take()),
                            Event::Text(t) => {
                                progress(Progress::Text(events::one_line(&t, 200)));
                                last_text = t;
                            }
                            Event::Tool { name, detail } => progress(Progress::Tool { name, detail }),
                            Event::Usage(t) => out.tokens.add(t),
                            Event::Result { text, error, cost, tokens, denied } => {
                                out.tokens.add(tokens);
                                // Its estimate runs on; the rest is per turn.
                                out.estimate = cost.or(out.estimate);
                                out.denied.extend(denied);
                                results.push((text, error));
                            }
                            Event::Failed(m) => failures.push(m),
                            Event::Completed => completed = true,
                            Event::Problem(p) => {
                                // A plan's limit explains the errors after it.
                                if problem != Some(Failure::Limit) {
                                    problem = Some(p);
                                }
                            }
                        }
                    }
                }
                _ = stop.changed() => {
                    if *stop.borrow() {
                        ended_early = Some("stopped");
                        break;
                    }
                }
                () = &mut deadline => {
                    ended_early = Some("timed out");
                    break;
                }
            }
        }
    }
    // How its last turn ended decides; what it said before counts too.
    let result = results.last().cloned();
    if result.as_ref().is_some_and(|(_, error)| !error) {
        results.retain(|(t, error)| !error && !t.is_empty());
        out.answers = results.into_iter().map(|(t, _)| t).collect();
        out.answers.dedup();
    }
    if let Some(why) = ended_early {
        stop_child(&mut child, &job).await;
        // It answered, and only something it left running (a dev server)
        // kept it open.
        if why == "timed out" && !out.answers.is_empty() {
            progress(Progress::Text(
                "it was done; what it left running was stopped".into(),
            ));
            out.ok = true;
            out.text = out.answers.join("\n\n");
            return out;
        }
        out.answers.clear();
        out.stopped = why == "stopped";
        out.text = if out.stopped {
            "stopped".into()
        } else {
            format!(
                "stopped after {} minutes ([harness] task-minutes)",
                a.timeout.as_secs() / 60
            )
        };
        return out;
    }
    let status = child.wait().await;
    let errors = errors.lock().map(|e| e.clone()).unwrap_or_default();
    let exit_ok = status.as_ref().is_ok_and(std::process::ExitStatus::success);
    match result {
        // Claude Code: its last line says it all.
        Some((text, error)) => {
            out.ok = !error && exit_ok;
            out.text = if out.ok {
                out.answers.join("\n\n")
            } else if text.is_empty() && !exit_ok {
                tail(&errors)
            } else {
                text
            };
        }
        // Codex (or a CLI that stopped before its last line).
        None => {
            // What Codex reported on the way (a lost connection, another
            // model) did not matter when its turn was completed.
            out.ok = exit_ok && (completed || failures.is_empty()) && !last_text.is_empty();
            out.text = if out.ok {
                last_text
            } else if let Some(f) = failures.last() {
                f.clone()
            } else if !errors.is_empty() {
                tail(&errors)
            } else {
                match status {
                    Ok(s) if s.success() => "it gave no answer".into(),
                    Ok(s) => format!("it exited with {s}"),
                    Err(e) => e.to_string(),
                }
            };
        }
    }
    if !out.ok {
        out.limit = match problem {
            Some(Failure::Limit) => true,
            // It said what it was; the words only where they are clear.
            Some(_) => events::is_plan_limit(&out.text),
            None => events::is_limit(&out.text),
        };
        if problem == Some(Failure::SignedOut) {
            out.text
                .push_str(" (signed out: `termos account status` shows how to sign in)");
        }
    }
    out
}

/// Stops a CLI and everything it started: its process group on Unix, its
/// job on Windows.
#[cfg(windows)]
async fn stop_child(child: &mut tokio::process::Child, job: &Option<termos_devkit::job::Job>) {
    if let Some(job) = job {
        job.terminate();
    }
    let _ = child.kill().await;
}

/// Stops a CLI and everything it started: its process group on Unix, its
/// job on Windows.
#[cfg(not(windows))]
async fn stop_child(child: &mut tokio::process::Child, _job: &()) {
    #[cfg(unix)]
    if let Some(pid) = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::TERM);
        if tokio::time::timeout(Duration::from_secs(3), child.wait())
            .await
            .is_ok()
        {
            return;
        }
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill().await;
}

async fn run_api(
    a: &Attempt,
    api: &ApiContext,
    progress: Arc<dyn Fn(Progress) + Send + Sync>,
    mut stop: watch::Receiver<bool>,
) -> Outcome {
    let b = &a.choice.backend;
    let launch = termos_ai::agent::Launch {
        agents: api.agents.clone(),
        secrets: Arc::clone(&api.secrets),
        paths: api.paths.clone(),
        profile: "default".into(),
        workspace: a.project.clone(),
        resume: None,
        helper: api.helper.clone(),
        config_file: api.config_file.clone(),
        home: api.home.clone(),
        record_dir: api.record_dir.clone(),
        journal: api.journal.clone(),
        registry: None,
        provider: b.provider.clone(),
        model: a.choice.model.clone(),
        headless: if a.writes {
            Headless::Edits {
                commands: a.commands.clone(),
            }
        } else {
            Headless::ReadOnly
        },
    };
    // Each tool once, when it finishes.
    let shown = Mutex::new(std::collections::HashSet::<String>::new());
    let watcher = move |v: &View| {
        use termos_ai::agent::{Item, ToolState};
        let Ok(mut shown) = shown.lock() else { return };
        for item in &v.items {
            let Item::Tool(t) = item else { continue };
            if matches!(t.state, ToolState::Asking | ToolState::Running) {
                continue;
            }
            if shown.insert(t.id.clone()) {
                progress(Progress::Tool {
                    name: t.tool.clone(),
                    detail: t.summary.clone(),
                });
            }
        }
    };
    let asked = termos_ai::agent::ask(launch, a.prompt.clone(), watcher);
    let answer = tokio::select! {
        r = asked => r,
        () = async {
            while stop.changed().await.is_ok() {
                if *stop.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        } => {
            return Outcome { stopped: true, text: "stopped".into(), ..Outcome::default() };
        }
        () = tokio::time::sleep(a.timeout) => {
            return Outcome {
                text: format!("stopped after {} minutes ([harness] task-minutes)", a.timeout.as_secs() / 60),
                ..Outcome::default()
            };
        }
    };
    match answer {
        Ok(ans) => Outcome {
            ok: true,
            text: ans.text,
            tokens: Tokens {
                input: ans.usage.input,
                output: ans.usage.output,
                cache_read: ans.usage.cache_read,
                cache_write: ans.usage.cache_write,
            },
            cost: ans.cost,
            session: Some(ans.session),
            denied: ans.notes,
            ..Outcome::default()
        },
        Err(e) => Outcome {
            limit: events::is_limit(&e),
            text: e,
            ..Outcome::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_patterns_become_claude_rules() {
        assert_eq!(
            claude_rule("cargo test*").as_deref(),
            Some("Bash(cargo test:*)")
        );
        assert_eq!(
            claude_rule("npm run lint *").as_deref(),
            Some("Bash(npm run lint:*)")
        );
        assert_eq!(claude_rule("make").as_deref(), Some("Bash(make)"));
        assert_eq!(claude_rule("go * ./..."), None, "too broad to say");
        assert_eq!(claude_rule("*"), None);
        assert_eq!(claude_rule(" "), None);
    }

    #[test]
    fn the_clis_are_given_their_permissions() {
        let w = claude_args(
            Some("fixture"),
            true,
            &["cargo test*".into(), "go * x".into()],
            true,
        );
        assert_eq!(
            w,
            [
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "fixture",
                "--permission-mode",
                "acceptEdits",
                "--allowedTools",
                "Bash(cargo test:*)"
            ]
        );
        let r = claude_args(None, false, &["cargo test*".into()], false);
        assert!(r.windows(2).any(|w| w == ["--setting-sources", "user"]));
        assert!(r.contains(&"mcp__*".to_owned()));
        assert!(r.windows(2).any(|w| w == ["--permission-mode", "default"]));
        assert!(r.contains(&"--disallowedTools".to_owned()) && r.contains(&"Bash".to_owned()));
        assert!(!r.contains(&"--model".to_owned()));
        let c = codex_args(None, true, Path::new("/p"));
        assert!(c.windows(2).any(|w| w == ["--sandbox", "workspace-write"]));
        assert_eq!(c.last().map(String::as_str), Some("-"));
        let c = codex_args(Some("m"), false, Path::new("/p"));
        assert!(c.windows(2).any(|w| w == ["--sandbox", "read-only"]));
        assert!(c.windows(2).any(|w| w == ["--model", "m"]));
    }
}
