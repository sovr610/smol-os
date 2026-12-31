// SPDX-License-Identifier: GPL-3.0-or-later
//! Running one task on one backend (D-099, D-100).
//!
//! - **Claude Code:** `claude -p --output-format stream-json --verbose`,
//!   the prompt on standard input. A task that changes files gets
//!   `--permission-mode acceptEdits` and `--allowedTools` with the allowed
//!   commands, which run in its own sandbox where there is one
//!   ([`crate::claude_sandbox`]); a read-only one has editing and shell
//!   tools taken away. Headless, anything else it would ask for is refused
//!   (and reported).
//!   On Linux all of it, its hooks and servers too, runs in TermOS's own
//!   sandbox ([`crate::claude_box`]).
//! - **Codex CLI:** `codex exec --json`, the prompt on standard input, in
//!   its own sandbox: `workspace-write` (no network) for tasks that change
//!   files, `read-only` otherwise.
//! - **API:** TermOS's own agent ([`termos_ai::agent::ask`]), unattended:
//!   edits in the project and the allowed commands, or read-only.
//!
//! With a [`Line`] to the user both CLIs are talked with while they work
//! ([`crate::live`]): `claude -p --input-format stream-json` and
//! `codex app-server`. A version that does not speak that gets its task as above,
//! and the log says so.
//!
//! An attempt can go on in the session of an earlier one ([`Resume`]): as
//! the same account, and with every flag again, as none is kept.
//!
//! The CLIs run as the backend's account (their folder variable, through
//! [`Programs`]), in the project folder, and are stopped (with what they
//! started) when the task is stopped or runs out of time.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use termos_ai::agent::{SecretSlot, View};
use termos_ai::sandbox;
use termos_ai::sandbox::around::{CANNOT_RUN, STARTED};
use termos_ai::tools::Headless;
use termos_ai::wall::Found;
use termos_core::agents::{Question, QuestionId};
use termos_core::config::Config;
use termos_core::config::agents::{AgentsConfig, SandboxMode};
use termos_core::config::harness::{BackendKind, ClaudeNetwork, Tier};
use termos_core::journal::Journal;
use termos_core::paths::Paths;
use termos_core::rules::{ForAgents, MOST, Rules};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::watch;

use crate::asks;
use crate::claude_box::{self, Around, Boxed};
use crate::claude_sandbox::{self, How};
use crate::events::{self, Event, Failure, Tokens};
use crate::line::Line;
use crate::live::{self, MessageId, Talk, Wish};
use crate::own_code;
use crate::route::Choice;

/// How to start a CLI as an account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Program {
    pub path: PathBuf,
    pub env: Vec<(String, String)>,
    /// Variables removed from the inherited environment (credentials that
    /// would override the account's own sign-in, D-112).
    pub unset: Vec<String>,
    /// The account's API key, when it uses one.
    pub secrets: termos_core::secret_env::SecretEnv,
    /// The name of the account it runs as (`default`, `work`), to run as
    /// it again. `None`: the user's own variable names the folder.
    pub account: Option<String>,
    /// Its version, where TermOS knows it without asking (its own install).
    pub version: Option<String>,
    /// The account's folder: for what Claude Code's `settings.json` does to the
    /// sandbox, and for what a program in the sandbox changed there. Without
    /// it, that is not known.
    pub config_dir: Option<PathBuf>,
    /// TermOS's state folder, where it is written down what changed
    /// ([`own_code`]).
    pub state_dir: Option<PathBuf>,
    /// Claude Code: folders with other sign-ins, to be hidden from its
    /// commands ([`claude_sandbox::other_sign_ins`]).
    pub hide: Vec<PathBuf>,
    /// Claude Code: what TermOS's sandbox around it needs to know. `None`:
    /// there is none for it.
    pub around: Option<Around>,
}

impl Program {
    /// Why it is not started outside of TermOS's sandbox where nobody watches: a
    /// program in the sandbox changed what it starts or allows.
    pub fn not_outside(&self) -> Option<String> {
        let (state, folder) = (self.state_dir.as_ref()?, self.config_dir.as_ref()?);
        let changed = own_code::changed(state, folder);
        (!changed.is_empty()).then(|| own_code::not_outside(&changed))
    }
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

/// The session an attempt goes on in, from the outcome of an earlier one
/// ([`Outcome::resume`]).
#[derive(Clone, PartialEq)]
pub struct Resume {
    pub session: String,
    /// The account it belongs to: another one does not find it.
    pub account: Option<String>,
    /// What the session has used so far, as its backend counts. Codex and
    /// API totals run on over a session, so this is taken off.
    pub tokens: Tokens,
    /// US dollars so far: charged (API), or Claude Code's estimate.
    pub cost: Option<f64>,
    /// The prompt for a new session, when this one cannot be continued: the
    /// whole task, as the new one knows nothing of it.
    pub instead: String,
}

/// Without the prompt.
impl std::fmt::Debug for Resume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resume")
            .field("session", &self.session)
            .field("account", &self.account)
            .finish_non_exhaustive()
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
    /// Commands the user lets it run (`[harness] allow-commands`,
    /// patterns), for tasks that change files.
    pub commands: Vec<String>,
    /// The project's own test, lint and build commands. They run what an
    /// agent wrote, so without a sandbox only with
    /// [`Attempt::unsandboxed_commands`].
    pub project_commands: Vec<String>,
    /// The user said yes to running this project's checks without a
    /// sandbox. Nothing with `claude-sandbox = "required"`.
    pub unsandboxed_commands: bool,
    /// Claude Code's sandbox, as the settings want it.
    pub claude_sandbox: claude_sandbox::Wanted,
    /// TermOS's sandbox around all of Claude Code, as the settings want it.
    pub claude_box: claude_box::Wanted,
    /// The project may run its own hooks and MCP servers (D-131). Claude
    /// Code runs them in `-p` without asking; Codex does not in a project
    /// it does not trust.
    pub trusted: bool,
    /// Whether agents may be told the project's rules (D-154): the user's
    /// answer, if there is one.
    pub rules: Option<bool>,
    /// Go on in an earlier session.
    pub resume: Option<Resume>,
    /// Not counting how long it waited for the user.
    pub timeout: Duration,
    /// To the user, while it works. `None`: it gets its prompt and that is all.
    pub line: Option<Line>,
    /// Where its questions come out of the sandbox ([`crate::asks`]).
    pub door: Option<PathBuf>,
    /// The kept plan it is for, by its folder and name ([`crate::left`]).
    pub kept: Option<(crate::kept::Store, String)>,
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
    /// When that resets, if the CLI said so (Unix seconds).
    pub resets: Option<i64>,
    pub stopped: bool,
    /// Used by this attempt alone.
    pub tokens: Tokens,
    /// US dollars charged for this attempt alone (API backends, where
    /// prices are known).
    pub cost: Option<f64>,
    /// Claude Code's own estimate (not charged under a plan). It runs on
    /// over a session: a later one replaces it, and is never added.
    pub estimate: Option<f64>,
    /// Its session, to continue it (`claude --resume`, `codex resume`, an
    /// agent window).
    pub session: Option<String>,
    /// What that session has used in all its attempts, as its backend
    /// counts: for [`Outcome::resume`].
    pub session_tokens: Tokens,
    pub session_cost: Option<f64>,
    /// The name of the account it ran as (CLIs), also when that is
    /// `default`. `None`: the user's own variable names the folder.
    pub account: Option<String>,
    /// What it was not allowed to do.
    pub denied: Vec<String>,
    /// It is not over: it goes on when a plan's limit has reset (D-179).
    pub paused: Option<crate::runner::Pause>,
    /// Its changes are not in the plan's branch: they conflicted, even on
    /// top of it (worktrees, D-113), or have credentials in them, or a
    /// repository (D-131). The plan stops for the user.
    pub conflict: bool,
}

impl Outcome {
    /// To go on in its session, with `instead` as the whole prompt should
    /// that not be possible. `None` when it has no session.
    pub fn resume(&self, instead: String) -> Option<Resume> {
        Some(Resume {
            session: self.session.clone()?,
            account: self.account.clone(),
            tokens: self.session_tokens,
            cost: self.session_cost,
            instead,
        })
    }

    /// Counts what `next` used as this one's too, whose work it went on
    /// with. What they said is for the caller.
    pub fn add(&mut self, next: &Self) {
        self.tokens.add(next.tokens);
        self.cost = sum(self.cost, next.cost);
        self.estimate = sum(self.estimate, next.estimate);
        self.denied.extend(next.denied.iter().cloned());
    }

    /// Its conversation is the one `next` went on in from now on, with all
    /// that one has used so far.
    pub fn take_session(&mut self, next: &Self) {
        if next.session.is_some() {
            self.session.clone_from(&next.session);
            self.session_tokens = next.session_tokens;
            self.session_cost = next.session_cost;
            self.account.clone_from(&next.account);
        }
    }
}

/// Two costs, either of them unknown.
pub fn sum(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

/// Something to show while a task runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// A CLI's session began (or goes on), in this account.
    Started {
        session: String,
        account: Option<String>,
    },
    /// A tool it used: its name and what on.
    Tool {
        name: String,
        detail: String,
    },
    /// Text from the model (its latest message).
    Text(String),
    /// Something TermOS says about the run: a sandbox, a new session.
    Note(String),
    /// Whether it can be told something now.
    Listens(bool),
    /// The agent has read this message of the user's.
    Read(MessageId),
    /// It asks for something, until this question is settled.
    Asks(Box<Question>),
    Settled(QuestionId),
}

/// The most of a wait at the end of a CLI that is talked with, for each step.
const LEAVE: Duration = Duration::from_secs(3);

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

/// TermOS's own MCP server, which the user's settings can have allowed: with
/// it a task could run commands in a window, outside of every sandbox.
const TERMOS_SERVER: &str = "mcp__termos";

/// Whether some backend is told by TermOS what the project has for agents
/// (`found`), so that the user's answer about it matters: its own agent, and
/// Claude Code of the rules where the project's settings are left out, and its
/// `CLAUDE.md` with them. Codex reads an `AGENTS.md` by itself.
pub fn passes(config: &Config, trusted: bool, found: &ForAgents) -> bool {
    let all = crate::route::backends(config);
    all.iter().any(|b| match b.kind {
        // Without a model it is no backend.
        BackendKind::Api => !found.is_empty() && b.model(Tier::Balanced).is_ok(),
        BackendKind::Claude => !found.rules.files.is_empty() && !trusted,
        BackendKind::Codex => false,
    })
}

/// What the agent of `a` may be told of what the project has for agents, or
/// why it is not. Claude Code is told where nobody has answered, too: without
/// the project's settings it gets the rules as text (D-130).
fn rules_for(a: &Attempt) -> (ForAgents, Option<String>) {
    let mut found = ForAgents::find(&a.project);
    let claude = a.choice.backend.kind == BackendKind::Claude;
    if claude {
        found.skills.clear();
    }
    if found.is_empty() || a.rules == Some(true) || claude && a.rules.is_none() {
        return (found, None);
    }
    let why = termos_devkit::trust::why_not(a.rules);
    let note = format!("without the project's {}: {why}", found.what());
    (ForAgents::default(), Some(note))
}

/// The project's rules, for a prompt.
fn as_text(rules: &Rules) -> String {
    if rules.files.is_empty() {
        return String::new();
    }
    let text = rules.within(MOST).text;
    // A line such as `@.env` can bring in more than advice.
    let text = termos_core::redact::Redactor::new().text(&text);
    format!("\n\nThe project's rules for work on it:\n\n{text}\n")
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
/// are in the user's). `settings` are for this run alone; `resume` is the
/// session to go on in, which keeps none of the other flags.
pub fn claude_args(
    model: Option<&str>,
    writes: bool,
    commands: &[String],
    trusted: bool,
    settings: Option<&str>,
    resume: Option<&str>,
    listens: Option<&Listens>,
) -> Vec<String> {
    let mut a: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose"]
        .map(String::from)
        .to_vec();
    if let Some(l) = listens {
        a.extend(live::claude::LISTENS.iter().map(|o| (*o).to_owned()));
        if let Some(servers) = &l.servers {
            a.extend(["--mcp-config".into(), servers.clone()]);
            a.extend(["--permission-prompt-tool".into(), asks::TOOL.into()]);
        }
    }
    let asks = listens.is_some_and(|l| l.servers.is_some());
    if let Some(m) = model {
        a.extend(["--model".into(), m.to_owned()]);
    }
    if !trusted {
        a.extend(["--setting-sources".into(), "user".into()]);
    }
    // Before the lists of tools, which take every word after them.
    if let Some(s) = settings {
        a.extend(["--settings".into(), s.to_owned()]);
    }
    if let Some(id) = resume {
        a.extend(["--resume".into(), id.to_owned()]);
    }
    if writes {
        a.extend(["--permission-mode".into(), "acceptEdits".into()]);
        let rules: Vec<String> = commands.iter().filter_map(|c| claude_rule(c)).collect();
        if !rules.is_empty() {
            a.push("--allowedTools".into());
            a.extend(rules);
        }
        a.extend(["--disallowedTools".into(), TERMOS_SERVER.into()]);
    } else {
        a.extend(["--permission-mode".into(), "default".into()]);
        a.push("--disallowedTools".into());
        a.extend(CLAUDE_EDIT_TOOLS.iter().map(|t| (*t).to_owned()));
    }
    if asks {
        // It gets this one only because there is somebody to ask. Nobody can
        // choose an answer in the list of agents.
        a.push("AskUserQuestion".into());
    }
    a
}

/// How Claude Code is talked with.
#[derive(Debug, Clone, Default)]
pub struct Listens {
    /// The server that its questions go to ([`asks::config`]); `None`: it asks
    /// nothing.
    pub servers: Option<String>,
}

/// `settings` for `--settings` with these variables in them, which then win
/// over those of its settings files; `None` when there are none.
fn with_env(settings: Option<&str>, env: &[(String, String)]) -> Option<String> {
    use serde_json::Value;
    let env: serde_json::Map<String, Value> = env
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().into()))
        .collect();
    if env.is_empty() {
        return None;
    }
    let all = settings.and_then(|s| serde_json::from_str(s).ok());
    let mut all: serde_json::Map<String, Value> = all.unwrap_or_default();
    all.insert("env".into(), env.into());
    Some(Value::Object(all).to_string())
}

/// `codex`'s arguments for an attempt (the prompt goes on stdin). `resume`
/// is the session to go on in: `--cd` and `--sandbox` have to stand before
/// it, and what is left out would come from the session.
pub fn codex_args(
    model: Option<&str>,
    writes: bool,
    project: &Path,
    resume: Option<&str>,
) -> Vec<String> {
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
    if let Some(id) = resume {
        a.extend(["resume".into(), id.to_owned()]);
    }
    // The prompt, from standard input.
    a.push("-".into());
    a
}

/// Whether the commands of an attempt run in a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sandboxed {
    /// They do, or it may run none.
    Yes,
    /// The project's own commands, or some of them, would run without one:
    /// why. They are left out without [`Attempt::unsandboxed_commands`].
    No(String),
    /// The same, but the CLI itself runs in TermOS's sandbox, and they in it
    /// (D-159).
    Around(String),
    /// The backend cannot take the attempt at all: why.
    Unusable(String),
}

/// Whether `a`'s commands will run in a sandbox, and why not: for asking the
/// user before it starts. What [`run`] does. Starts programs to find out, so
/// not on a thread that must not wait.
pub fn sandboxed(a: &Attempt, programs: &dyn Programs, api: Option<&ApiContext>) -> Sandboxed {
    if !a.writes {
        return Sandboxed::Yes;
    }
    match (a.choice.backend.kind, api) {
        (kind @ BackendKind::Claude, _) => match programs.cli(kind, account(a)).and_then(|p| {
            let mode = a.claude_box.mode;
            let not = match mode {
                SandboxMode::Off => Some(String::new()),
                _ => claude_box::why_not(&p, &a.claude_box, Some(&a.project), a.trusted),
            };
            match not {
                Some(why) if mode == SandboxMode::Required => Err(claude_box::required(&why)),
                not => Ok((claude_sandbox::how(a, &p)?, not.is_none())),
            }
        }) {
            Ok((How { open: None, .. }, _)) => Sandboxed::Yes,
            Ok((
                How {
                    open: Some(why), ..
                },
                around,
            )) => match around {
                true => Sandboxed::Around(why),
                false => Sandboxed::No(why),
            },
            Err(why) => Sandboxed::Unusable(why),
        },
        // Its own, which `--sandbox` asks for.
        (BackendKind::Codex, _) => Sandboxed::Yes,
        (BackendKind::Api, Some(api)) => {
            api_sandbox(api).map_or_else(Sandboxed::No, |()| Sandboxed::Yes)
        }
        (BackendKind::Api, None) => Sandboxed::Unusable(NO_API.into()),
    }
}

const NO_API: &str = "API backends are not available here";

/// Whether TermOS's agent runs commands in a whole sandbox here.
fn api_sandbox(api: &ApiContext) -> Result<(), String> {
    use termos_ai::policy::Confinement;
    let mode = api
        .agents
        .profiles
        .get(API_PROFILE)
        .map(|p| p.sandbox)
        .unwrap_or_default();
    let caps = termos_ai::sandbox::probe(api.helper.as_deref());
    match caps.confinement(mode) {
        Confinement::Full => Ok(()),
        _ if mode == SandboxMode::Off => {
            Err(format!("[agents.profiles.{API_PROFILE}] sandbox is off"))
        }
        Confinement::Partial => {
            Err("bubblewrap does not work here, and Landlock alone hides nothing".into())
        }
        Confinement::None => Err(caps.missing().unwrap_or_default()),
    }
}

/// The account an attempt runs as: a session's own, which is the only one
/// that has it.
fn account(a: &Attempt) -> Option<&str> {
    a.resume
        .as_ref()
        .and_then(|r| r.account.as_deref())
        .or(a.choice.backend.account.as_deref())
}

/// Whether `id` can go on a command line as a session's id.
fn is_session(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

type Show = Arc<dyn Fn(Progress) + Send + Sync>;

/// Runs an attempt. `stop` turning true stops it.
pub async fn run(
    a: &Attempt,
    programs: &dyn Programs,
    api: Option<&ApiContext>,
    progress: Show,
    stop: watch::Receiver<bool>,
) -> Outcome {
    match a.choice.backend.kind {
        kind @ (BackendKind::Claude | BackendKind::Codex) => match programs.cli(kind, account(a)) {
            Ok(p) => {
                let ask = api.and_then(|x| Some((x.helper.as_deref()?, &x.paths)));
                let out = with_cli(a, &p, ask, &progress, stop).await;
                Outcome {
                    account: p.account,
                    ..out
                }
            }
            Err(e) => failed(e),
        },
        BackendKind::Api => match api {
            Some(api) => run_api(a, api, progress, stop).await,
            None => failed(NO_API.into()),
        },
    }
}

fn failed(text: String) -> Outcome {
    Outcome {
        text,
        ..Outcome::default()
    }
}

/// Runs `f`, which starts programs or reads many files, off this thread.
async fn aside<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("a check stopped: {e}"))
}

/// What the prompt says about the sandbox: an agent that does not know tries
/// to commit, and looks for what is wrong with git.
fn sandbox_note(a: &Attempt) -> String {
    let hosts = &a.claude_sandbox.hosts;
    let network = if hosts.is_empty() {
        "have no network".to_owned()
    } else {
        format!("reach only these hosts: {}", hosts.join(", "))
    };
    format!(
        "\n\nYour shell commands run in a sandbox: they cannot change files outside the project folder, and {network}. \
         `.git` is read-only for them: do not commit, leave the changes as they are.\n"
    )
}

/// The same where only TermOS's sandbox is around it all: the commands have
/// the network.
const BOX_NOTE: &str = "\n\nYou run in a sandbox: nothing outside the project folder can be changed, and `.git` is read-only. \
     Do not commit, leave the changes as they are.\n";

/// The prompt of a session that begins. `rules`: what Claude Code is told
/// where it may not read the project's settings. `sandbox`: its commands run
/// in its own; `boxed`: it runs in TermOS's.
fn whole_prompt(a: &Attempt, rules: &str, sandbox: bool, boxed: Option<&Boxed>) -> String {
    let mut p = match &a.resume {
        Some(r) => r.instead.clone(),
        None => a.prompt.clone(),
    };
    if a.choice.backend.kind == BackendKind::Claude {
        p.push_str(rules);
        if sandbox {
            p.push_str(&sandbox_note(a));
        } else if boxed.is_some() && a.writes {
            p.push_str(BOX_NOTE);
        }
        p.extend(boxed.and_then(|b| b.reaches.as_deref()));
    }
    p
}

/// Whether TermOS's sandbox goes around the next run of Claude Code.
enum InBox {
    /// `failed`: how often it did not start.
    Yes {
        failed: usize,
    },
    No,
    /// Claude Code did not begin in it (why): the run without it tells
    /// whether that was for the box.
    Tell(String),
}

/// The box for the next run, `Ok(None)` for one without it, or why the run
/// cannot be. `refused`: addresses that an earlier run was refused. `said`: the
/// last thing the log was told about it.
async fn boxed(
    a: &Attempt,
    p: &Program,
    nested: bool,
    refused: &Found,
    said: &mut Vec<String>,
    note: &dyn Fn(String),
) -> Result<Option<Boxed>, String> {
    let (a2, p2) = (a.clone(), p.clone());
    let made = aside(move || claude_box::make(&a2, &p2, nested)).await;
    let no_start = |why: &str| format!("the sandbox does not start again: {why}");
    let made = made.unwrap_or_else(|why| Err(why.into()));
    match made {
        Ok(b) if refused.any_refused() && !b.has_wall() => {
            let why = no_start(&b.notes.join("; "));
            Err(not_without(&why, &were_refused(refused)))
        }
        Ok(b) => {
            if *said != b.notes {
                b.notes.iter().cloned().for_each(note);
                said.clone_from(&b.notes);
            }
            Ok(Some(b))
        }
        Err(no) if a.claude_box.mode == SandboxMode::Required => Err(claude_box::required(&no.why)),
        Err(claude_box::NoBox {
            why,
            stays: Some(stays),
        }) => Err(not_without(&no_start(&why), stays)),
        Err(claude_box::NoBox { why, .. }) => {
            if let Some(stays) = stays(refused, p).await {
                return Err(not_without(&no_start(&why), &stays));
            }
            if claude_box::offered(p) {
                note(claude_box::without(&why));
            } else if p.around.is_some() && a.claude_box.network == ClaudeNetwork::Listed {
                note(claude_box::network::open(claude_box::network::LINUX_ONLY));
            }
            Ok(None)
        }
    }
}

/// Runs an attempt on Claude Code or Codex. Once more in a new session when
/// the one to go on in is not there, and once more without Claude Code's
/// sandbox when that did not start and does not have to.
async fn with_cli(
    a: &Attempt,
    program: &Program,
    ask: Option<(&Path, &Paths)>,
    progress: &Show,
    stop: watch::Receiver<bool>,
) -> Outcome {
    let claude = a.choice.backend.kind == BackendKind::Claude;
    let model = a.choice.model.as_deref();
    let note = |text: String| progress(Progress::Note(text));
    let mut how = None;
    // What the sandbox may leave when it is killed is told by what was
    // there before.
    let mut before = None;
    if claude && a.writes {
        let (a2, p2) = (a.clone(), program.clone());
        match aside(move || claude_sandbox::how(&a2, &p2)).await {
            Ok(Ok(h)) => {
                note(h.note.clone());
                how = Some(h);
            }
            Ok(Err(why)) | Err(why) => return failed(why),
        }
        let project = a.project.clone();
        before = aside(move || {
            claude_sandbox::in_worktree(&project)
                .then(|| claude_sandbox::untracked(&project))
                .flatten()
        })
        .await
        .ok()
        .flatten();
    }
    let mut rules = String::new();
    if claude && !(a.trusted && how.as_ref().is_none_or(|h| h.project_settings)) {
        let a2 = a.clone();
        let (found, why_not) = aside(move || rules_for(&a2)).await.unwrap_or_default();
        rules = as_text(&found.rules);
        why_not.into_iter().for_each(note);
    }
    let mut resume = a.resume.clone();
    if let Some(r) = resume.as_ref().filter(|r| !is_session(&r.session)) {
        note(new_session(&format!("{:?} is no session's id", r.session)));
        resume = None;
    }
    let mut in_box = if claude && a.claude_box.mode != SandboxMode::Off {
        InBox::Yes { failed: 0 }
    } else {
        InBox::No
    };
    let must_box = a.claude_box.mode == SandboxMode::Required;
    // The box was left out so that Claude Code's own sandbox can start.
    let mut without_box = false;
    let mut said = Vec::new();
    // From then on no run goes without that limit: whoever wants past it must
    // not get there by ending early.
    let mut refused = Found::default();
    let mut talks = Talks::No;
    if a.line.is_some() && !unheard(program) {
        let p2 = program.clone();
        match aside(move || too_old(claude, &p2)).await {
            Ok(None) => talks = Talks::Yes,
            Ok(Some(why)) | Err(why) => note(not_heard(&why)),
        }
    }
    let mut tried_without = false;
    // It goes on with the work of a run here: with these words, and what that
    // used.
    let mut goes_on: Option<&str> = None;
    let mut here = Outcome::default();
    let mut asks_it = a.line.as_ref().is_some_and(Line::asks);
    let mut ran = loop {
        let live = matches!(talks, Talks::Yes);
        let line = a.line.as_ref().filter(|_| live);
        let door = match (line, ask) {
            (Some(_), Some((_, paths))) if claude && asks_it => match asks::Door::open(paths) {
                Ok(d) => Some(d),
                Err(why) => {
                    note(format!("it cannot ask you: {why}"));
                    asks_it = false;
                    None
                }
            },
            _ => None,
        };
        let a = &Attempt {
            door: door.as_ref().map(|d| d.endpoint().to_owned()),
            ..a.clone()
        };
        let id = resume.as_ref().map(|r| r.session.as_str());
        let settings = how.as_ref().and_then(|h| h.settings.as_deref());
        // For each run anew: what it hides can have changed.
        let mut around = match in_box {
            InBox::Yes { .. } => {
                let nested = settings.is_some();
                match boxed(a, program, nested, &refused, &mut said, &note).await {
                    Ok(b) => b,
                    Err(why) => return failed(why),
                }
            }
            _ => None,
        };
        let is_boxed = around.is_some();
        if !is_boxed && matches!(in_box, InBox::Yes { .. }) {
            // It was said why; once is enough.
            in_box = InBox::No;
        }
        let trusted = a.trusted && how.as_ref().is_none_or(|h| h.project_settings);
        let prompt = if resume.is_some() {
            goes_on.map_or_else(|| a.prompt.clone(), str::to_owned)
        } else {
            let left_out = if trusted { "" } else { rules.as_str() };
            whole_prompt(a, left_out, settings.is_some(), around.as_ref())
        };
        let args = if claude {
            let commands = how.as_ref().map_or(&[][..], |h| &h.commands);
            let with_env = around.as_ref().and_then(|b| with_env(settings, &b.env));
            let these = with_env.as_deref().or(settings);
            let servers = a.door.as_deref().zip(ask);
            let listens = line.map(|_| Listens {
                servers: servers.map(|(door, (helper, _))| asks::config(helper, door)),
            });
            claude_args(
                model,
                a.writes,
                commands,
                trusted,
                these,
                id,
                listens.as_ref(),
            )
        } else if live {
            live::codex::ARGS.iter().map(|a| (*a).to_owned()).collect()
        } else {
            codex_args(model, a.writes, &a.project, id)
        };
        let talk = match (live, claude) {
            (false, _) => live::once(claude, prompt),
            (true, true) => Talk::Claude(live::claude::Talk::new(prompt)),
            (true, false) => Talk::codex(live::codex::Wanted {
                prompt,
                model: a.choice.model.clone(),
                writes: a.writes,
                // What it asks for runs outside of its sandbox: never for a task
                // that only reads.
                asks: a.writes && asks_it,
                resume: id.map(str::to_owned),
            }),
        };
        let served = door.zip(a.line.clone()).map(|(d, l)| {
            let mut about = Vec::new();
            if settings.is_none() && around.is_none() {
                about.push(("no sandbox is around it".to_owned(), String::new()));
            }
            // Else a yes to a download that then fails is hard to understand.
            if settings.is_some() || around.as_ref().is_some_and(Boxed::has_wall) {
                let hosts = &a.claude_sandbox.hosts;
                let all = match hosts.is_empty() {
                    true => "none are listed".to_owned(),
                    false => hosts.join(", "),
                };
                about.push(("it reaches only addresses in claude-hosts".to_owned(), all));
            }
            d.serve(l, Arc::clone(progress), about)
        });
        let wall = around.as_mut().and_then(Boxed::serve);
        let box_ref = around.as_ref();
        let mut ran = run_cli(program, &args, a, talk, id, box_ref, progress, stop.clone()).await;
        drop(served);
        let walled = wall.is_some();
        let found = wall.map(|w| w.found()).unwrap_or_default();
        claude_box::network::afterwards(&found)
            .into_iter()
            .for_each(note);
        if let Some(b) = around {
            let left = aside(move || b.after()).await.unwrap_or_default();
            left.into_iter().for_each(note);
        }
        if found.any_refused() {
            refused = found;
        }
        let stays = if is_boxed && !must_box {
            stays(&refused, program).await
        } else {
            None
        };
        // Why it does not go on without the box, if it does not.
        let cannot = |why: &str| match &stays {
            _ if must_box => Some(claude_box::required(why)),
            stays => stays.as_ref().map(|s| not_without(why, s)),
        };
        // Whether the run was in a box that did not come to Claude Code, or
        // one that Claude Code did not begin in: nothing was done, and
        // nothing went to a model.
        if is_boxed && !ran.started && !ran.cut {
            let why = claude_box::reason(&ran.errors).unwrap_or_else(|| ran.out.text.clone());
            let why = format!("it did not start ({why})");
            // Anything else gets one more try.
            let gone = sandbox::did_not_start(&ran.errors.join("\n"));
            let most = if gone { sandbox::STARTS } else { 2 };
            if let InBox::Yes { failed } = &mut in_box
                && *failed + 1 < most
            {
                *failed += 1;
                continue;
            }
            let text = cannot(&why);
            let text = text.or(gone.then(|| not_without(&why, claude_box::GONE_EACH_TIME)));
            if let Some(text) = text {
                ran.out.text = text;
                break ran;
            }
            note(claude_box::without(&why));
            in_box = InBox::No;
            continue;
        }
        // It could not ask. First of all, as it can say so before it begins, and
        // in the middle of its work.
        if a.door.is_some() && !ran.out.ok && !ran.cut && ran.out.text.contains(NO_ASKER) {
            note(format!(
                "it cannot ask you, and refuses what you have not allowed ({})",
                events::masked_line(&ran.out.text, 200)
            ));
            asks_it = false;
            if let Some(session) = ran.out.session.clone().filter(|_| ran.worked) {
                // What it has done is there.
                let (tokens, cost) = resume
                    .as_ref()
                    .map(|r| (r.tokens, r.cost))
                    .unwrap_or_default();
                let mut all = tokens;
                all.add(ran.out.tokens);
                let instead = resume.as_ref().map(|r| r.instead.clone());
                resume = Some(Resume {
                    session,
                    account: program.account.clone(),
                    tokens: all,
                    cost: ran.out.estimate.or(cost),
                    instead: instead.unwrap_or_else(|| a.prompt.clone()),
                });
                goes_on = Some(GO_ON);
                here.add(&ran.out);
            }
            continue;
        }
        // Before the box is given up: to be talked with is less than to be held.
        if let Some(why) = ran.not_heard(live).filter(|_| !tried_without) {
            // Whether it was for that, the run without tells; once.
            tried_without = true;
            talks = Talks::Tell(why);
            continue;
        }
        if let Talks::Tell(why) = &talks {
            if ran.began && !ran.other_session {
                note(not_heard(&format!("this version does not do that ({why})")));
                never_heard(program);
                talks = Talks::No;
            } else {
                talks = Talks::Yes;
            }
        }
        if is_boxed && ran.began_nothing() {
            let why = format!(
                "Claude Code did not start in it ({})",
                events::masked_line(&ran.out.text, 200)
            );
            if let Some(text) = cannot(&why) {
                ran.out.text = text;
                break ran;
            }
            note(claude_box::without(&why));
            in_box = InBox::Tell(why);
            continue;
        }
        if is_boxed && ran.began {
            claude_box::worked(program, walled);
        }
        if ran.began
            && let InBox::Tell(why) = &in_box
        {
            let (p2, why) = (program.clone(), why.clone());
            let _ = aside(move || claude_box::give_up(&p2, &why)).await;
            in_box = InBox::No;
        }
        if settings.is_some()
            && let Some(why) = ran.no_sandbox.take()
        {
            if is_boxed && ran.nothing_done() && !must_box {
                if let Some(text) = cannot(&claude_box::inner_kept(&why)) {
                    ran.out.text = text;
                    break ran;
                }
                note(claude_box::without(&claude_box::inner_kept(&why)));
                in_box = InBox::No;
                without_box = true;
                continue;
            }
            if a.claude_sandbox.mode == SandboxMode::Required {
                ran.out.ok = false;
                ran.out.limit = false;
                ran.out.answers.clear();
                ran.out.text = claude_sandbox::required(&why);
                break ran;
            }
            if ran.nothing_done() {
                let h = claude_sandbox::without(a, &why);
                note(h.note.clone());
                how = Some(h);
                if std::mem::take(&mut without_box) {
                    // It was left out for the one that does not start at all.
                    in_box = InBox::Yes { failed: 0 };
                }
                continue;
            }
            // It worked on, and its commands were refused: none ran outside.
            note(format!("Claude Code ran no commands: {why}"));
        }
        // It is not there: another one began, or it ended before it did
        // anything, and not for a reason that a new session has too.
        let lost = ran.other_session
            || (ran.nothing_done()
                && (!ran.found || ran.out.text.starts_with(NO_CONVERSATION))
                && !ran.out.limit
                && !ran.named
                && ran.no_sandbox.is_none());
        if resume.is_some() && lost {
            note(new_session(if ran.other_session {
                "it began another one"
            } else {
                &ran.out.text
            }));
            resume = None;
            goes_on = None;
            // Of a new one it is not known yet.
            tried_without = false;
            if matches!(in_box, InBox::Tell(_)) {
                // It failed for the session, without the box as well.
                in_box = InBox::Yes { failed: 0 };
            }
            continue;
        }
        break ran;
    };
    let earlier = resume
        .as_ref()
        .map(|r| (r.tokens, r.cost))
        .unwrap_or_default();
    if claude {
        // Tokens are of this run, the estimate is of the whole session.
        ran.out.session_tokens = earlier.0;
        ran.out.session_tokens.add(ran.out.tokens);
        ran.out.session_cost = ran.out.estimate.or(earlier.1);
    } else {
        let total = ran.total.unwrap_or(earlier.0);
        ran.out.tokens = total.since(earlier.0);
        ran.out.session_tokens = total;
    }
    if ran.out.session.is_none() {
        ran.out.session = resume.as_ref().map(|r| r.session.clone());
    }
    // What runs before this one used, whose work it went on with.
    ran.out.tokens.add(here.tokens);
    ran.out.denied.splice(0..0, here.denied);
    if let Some(before) = before {
        let project = a.project.clone();
        let gone = aside(move || claude_sandbox::remove_placeholders(&project, &before)).await;
        if let Some(n) = gone.ok().map(|g| g.len()).filter(|n| *n > 0) {
            note(format!(
                "removed {n} empty files that Claude Code's sandbox left"
            ));
        }
    }
    ran.out
}

/// To a session that ended in the middle, as it could not ask.
const GO_ON: &str = "Go on with your task from where you were. What you just asked for is not allowed here: go on without it, and say at the end what is missing.";

/// Whether the next run of a CLI is talked with while it works.
enum Talks {
    Yes,
    No,
    /// It did not begin so (why): the run without tells whether it was for that.
    Tell(String),
}

/// The first versions that were tried (`.github/scripts/trial-live`). An older one
/// may read its input to the end before it begins, and wait for ever.
const CLAUDE_LISTENS: (u32, u32, u32) = (2, 1, 214);
const CODEX_LISTENS: (u32, u32, u32) = (0, 148, 0);

/// Why the CLI at `p` is not talked with, if not: by its version. Can start it.
fn too_old(claude: bool, p: &Program) -> Option<String> {
    let least = if claude {
        CLAUDE_LISTENS
    } else {
        CODEX_LISTENS
    };
    let need = format!("that needs version {}.{}.{}", least.0, least.1, least.2);
    match claude_sandbox::version(p) {
        Some(v) if termos_devkit::cli_agents::at_least(&v, least) => None,
        Some(v) => Some(format!("{need}, this is {v}")),
        None => Some(format!("{need}, and it does not say which it is")),
    }
}

fn not_heard(why: &str) -> String {
    format!(
        "you cannot talk with it while it works, and it refuses what you have not allowed: {why}"
    )
}

/// What Claude Code says when the tool that it is to ask is not there
/// ("MCP tool … (passed via --permission-prompt-tool) not found").
const NO_ASKER: &str = "permission-prompt-tool";

/// The programs that cannot be talked with, as they are now: by path, and when
/// they changed last.
static UNHEARD: Mutex<Vec<(PathBuf, Option<std::time::SystemTime>)>> = Mutex::new(Vec::new());

fn this_one(p: &Program) -> (PathBuf, Option<std::time::SystemTime>) {
    let changed = std::fs::metadata(&p.path).and_then(|m| m.modified());
    (p.path.clone(), changed.ok())
}

fn unheard(p: &Program) -> bool {
    UNHEARD.lock().is_ok_and(|u| u.contains(&this_one(p)))
}

fn never_heard(p: &Program) {
    if let Ok(mut u) = UNHEARD.lock() {
        u.push(this_one(p));
    }
}

/// Why a Claude Code that did not begin in the box is not run without it, or
/// `None` when it can be: there it would get what was kept from it.
async fn stays(refused: &Found, p: &Program) -> Option<String> {
    if refused.any_refused() {
        return Some(were_refused(refused));
    }
    let p = p.clone();
    let why = aside(move || claude_box::only_inside(&p)).await;
    why.unwrap_or_else(Some)
}

fn were_refused(f: &Found) -> String {
    format!(
        "these addresses were refused in it: {}. If a task needs one, name it in [harness] claude-hosts",
        claude_box::network::in_short(f)
    )
}

/// For a task that ends here for it.
fn not_without(why: &str, stays: &str) -> String {
    format!("{why}. It is not run without the sandbox: {stays}")
}

fn new_session(why: &str) -> String {
    format!(
        "its earlier session cannot be continued ({}): a new one",
        events::masked_line(why, 200)
    )
}

/// What a run of a CLI came to.
#[derive(Default)]
struct Ran {
    out: Outcome,
    /// Codex: the tokens of its session, earlier runs included.
    total: Option<Tokens>,
    /// Why Claude Code's sandbox did not start.
    no_sandbox: Option<String>,
    /// It said something or used a tool.
    worked: bool,
    /// It was stopped, or its time ran out.
    cut: bool,
    /// It named its problem: a limit, signed out, billing, too many requests.
    named: bool,
    /// It went on in the session it was given.
    found: bool,
    /// Codex: it began another session than that, and was stopped.
    other_session: bool,
    /// Its session began (`system/init`, `thread.started`).
    began: bool,
    /// The program was started: always but in a sandbox that was not.
    started: bool,
    /// What it wrote to stderr.
    errors: Vec<String>,
    /// It does not speak what [`Talk`] does: why.
    cannot: Option<String>,
    /// The session it was to go on in is not there.
    lost: bool,
}

impl Ran {
    /// Why a run that was to be talked with did not begin, if it did not.
    fn not_heard(&self, live: bool) -> Option<String> {
        // A session that is not there is another matter.
        let nothing = live && !self.lost && (self.cannot.is_some() || self.began_nothing());
        nothing.then(|| {
            let why = self.cannot.as_ref().unwrap_or(&self.out.text);
            events::masked_line(why, 200)
        })
    }

    /// It ended by itself before it did anything.
    fn nothing_done(&self) -> bool {
        !self.out.ok && !self.worked && !self.cut
    }

    /// It ended before its session began, and named no reason that another
    /// run has as well.
    fn began_nothing(&self) -> bool {
        self.nothing_done()
            && !self.began
            && !self.named
            && !self.out.limit
            && self.no_sandbox.is_none()
            && !self.out.text.contains(NO_CONVERSATION)
    }

    fn failed(text: String) -> Self {
        Self {
            out: failed(text),
            started: true,
            ..Self::default()
        }
    }
}

/// What Claude Code says when it does not find the session it is to go on in.
const NO_CONVERSATION: &str = "No conversation found";

/// The last lines a program wrote to stderr, for its error.
fn tail(lines: &[String]) -> String {
    let start = lines.len().saturating_sub(3);
    lines[start..].join(" / ")
}

/// For Claude Code: a day. The question itself is over long before.
const ASKING_MS: &str = "86400000";

/// Runs a CLI once. `resume`: the session it is to go on in; `boxed`: the
/// sandbox around it.
#[allow(clippy::too_many_arguments)]
async fn run_cli(
    program: &Program,
    args: &[String],
    a: &Attempt,
    mut talk: Talk,
    resume: Option<&str>,
    boxed: Option<&Boxed>,
    progress: &Show,
    stop: watch::Receiver<bool>,
) -> Ran {
    let claude = a.choice.backend.kind == BackendKind::Claude;
    let line_to = a.line.as_ref().filter(|_| talk.is_live());
    let mut cmd = match boxed.map(|b| b.around(args)).as_deref() {
        Some([first, rest @ ..]) => {
            let mut cmd = tokio::process::Command::new(first);
            cmd.args(rest);
            cmd
        }
        _ => {
            let mut cmd = tokio::process::Command::new(&program.path);
            cmd.args(args);
            cmd
        }
    };
    cmd.current_dir(&a.project)
        .envs(program.env.iter().map(|(k, v)| (k, v)))
        .envs(program.secrets.exposed())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        // Their hooks would report to the pane the harness was started
        // in, as if its own agent waited (D-116).
        .env_remove("TERMOS_PANE")
        // It opens Claude Code's sandbox.
        .env_remove(claude_sandbox::SCRUB);
    if a.door.is_some() {
        // A question can be open for longer than a tool may take.
        cmd.env("MCP_TOOL_TIMEOUT", ASKING_MS);
    }
    if claude {
        cmd.env(claude_sandbox::NO_UPDATES, "1")
            // Its way to the windows of TermOS, which are in no sandbox.
            .env_remove("TERMOS");
    }
    for v in termos_core::outer_terminal::inherited()
        .iter()
        .chain(&program.unset)
        .chain(boxed.iter().flat_map(|b| &b.unset))
    {
        cmd.env_remove(v);
    }
    cmd.envs(boxed.iter().flat_map(|b| b.env.iter().map(|(k, v)| (k, v))));
    // Without it the plan goes on all the same; only a hard end of TermOS
    // leaves an agent that nobody knows of.
    let mark = a.kept.as_ref().and_then(|(store, id)| {
        let mark = crate::left::Mark::new(store, id);
        mark.and_then(|m| m.with(&mut cmd).map(|()| m))
            .inspect_err(|e| tracing::warn!("harness: no mark for an agent: {e}"))
            .ok()
    });
    // Its own process group (Unix) or job (Windows, started suspended
    // until it is in the job), so stopping it stops what it started.
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(termos_core::job::CREATE_SUSPENDED);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Ran {
                started: boxed.is_none(),
                ..Ran::failed(format!("cannot start {}: {e}", program.path.display()))
            };
        }
    };
    if let Some(m) = &mark {
        m.is(child.id());
    }
    #[cfg(windows)]
    let job = match child
        .raw_handle()
        .zip(child.id())
        .ok_or_else(|| std::io::Error::other("the program exited before it started"))
        .and_then(|(process, pid)| termos_core::job::Job::start(process, pid))
    {
        Ok(job) => job,
        Err(e) => {
            let _ = child.start_kill();
            return Ran::failed(format!("cannot start {}: {e}", program.path.display()));
        }
    };
    #[cfg(not(windows))]
    let job = ();
    // Written beside, as it reads when it likes. Its input ends with `input`.
    let (input, mut to_write) = tokio::sync::mpsc::unbounded_channel::<String>();
    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move {
            while let Some(text) = to_write.recv().await {
                if stdin.write_all(text.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
            let _ = stdin.shutdown().await;
        });
    }
    let _ = input.send(talk.begin());
    let mut input = talk.is_live().then_some(input);
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let started = Arc::new(AtomicBool::new(boxed.is_none()));
    let mut reads_errors = None;
    if let Some(stderr) = child.stderr.take() {
        let (errors, started) = (Arc::clone(&errors), Arc::clone(&started));
        reads_errors = Some(tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if l == STARTED {
                    started.store(true, Ordering::Relaxed);
                    continue;
                }
                // The helper is still there: the program is not.
                if l.starts_with(CANNOT_RUN) {
                    started.store(false, Ordering::Relaxed);
                }
                if let Ok(mut e) = errors.lock() {
                    if e.len() >= 200 {
                        e.remove(0);
                    }
                    e.push(l);
                }
            }
        }));
    }
    let mut ran = Ran {
        started: true,
        ..Ran::default()
    };
    let mut out = Outcome::default();
    let mut last_text = String::new();
    // Claude Code's results, one for each turn, and whether it failed.
    let mut results: Vec<(String, bool)> = Vec::new();
    let mut completed = false;
    // Whether it does something after its last answer.
    let mut goes_on = false;
    let mut problem: Option<Failure> = None;
    let mut failures: Vec<String> = Vec::new();
    // Commands that Claude Code's sandbox did not start for.
    let mut refused: Vec<String> = Vec::new();
    let cut = async {
        tokio::select! {
            () = stopped(stop) => "stopped",
            () = time_is_over(a) => "timed out",
        }
    };
    tokio::pin!(cut);
    // Its questions that wait for the user (Codex; Claude Code's come through
    // its door), and what it was told and has not read.
    let mut wishes = Wishes::default();
    let mut unread: Vec<(MessageId, String)> = Vec::new();
    if line_to.is_some() {
        progress(Progress::Listens(true));
    }
    let mut lines = child.stdout.take().map(|s| BufReader::new(s).lines());
    let mut ended_early: Option<&str> = None;
    if let Some(lines) = lines.as_mut() {
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    // By anything of a turn, too: what began is not run again.
                    if claude && !ran.began {
                        ran.began = events::claude_began(&line);
                    }
                    let step = talk.line(&line);
                    if let Some(input) = &input {
                        for text in step.send {
                            let _ = input.send(text);
                        }
                    }
                    for id in step.read {
                        goes_on = true;
                        unread.retain(|(i, _)| *i != id);
                        progress(Progress::Read(id));
                    }
                    for key in step.gone {
                        wishes.gone(&key);
                    }
                    if let Some(l) = line_to {
                        for w in step.wishes {
                            wishes.put(w, l, progress);
                        }
                    }
                    if step.over && input.take().is_some() {
                        progress(Progress::Listens(false));
                    }
                    ran.cannot = step.cannot.or(ran.cannot);
                    ran.lost |= step.lost;
                    for e in step.events {
                        match e {
                            Event::Started { session, .. } => {
                                ran.began = true;
                                // Codex begins a new session when it does
                                // not find the one it is given. Claude Code
                                // says that it did not.
                                if let (Some(want), Some(is)) = (resume, &session) {
                                    ran.found = want.eq_ignore_ascii_case(is);
                                    ran.other_session = !claude && !ran.found;
                                }
                                if let Some(session) = &session {
                                    progress(Progress::Started {
                                        session: session.clone(),
                                        account: program.account.clone(),
                                    });
                                }
                                out.session = session.or(out.session.take());
                            }
                            Event::Text(t) => {
                                ran.worked = true;
                                goes_on = true;
                                progress(Progress::Text(events::masked_line(&t, 200)));
                                last_text = t;
                            }
                            Event::Tool { name, detail } => {
                                ran.worked |= name != "warning";
                                goes_on |= name != "warning";
                                progress(Progress::Tool { name, detail });
                            }
                            // The last one has the others in it.
                            Event::Usage(t) => ran.total = Some(t),
                            Event::Result { text, error, cost, tokens, denied } => {
                                out.tokens.add(tokens);
                                // Its estimate runs on; the rest is per turn.
                                out.estimate = cost.or(out.estimate);
                                out.denied.extend(denied);
                                results.push((text, error));
                                goes_on = false;
                            }
                            Event::NoCommand(why) => refused.push(why),
                            // Without the box it is not TermOS's to say.
                            Event::NoServers(names) => {
                                if let Some(text) = no_servers(&names).filter(|_| boxed.is_some()) {
                                    progress(Progress::Note(text));
                                }
                            }
                            Event::Failed(m) => failures.push(m),
                            Event::Completed => completed = true,
                            Event::Resets(at) => out.resets = Some(at),
                            Event::Problem(Failure::Sandbox) => {
                                let why = failures.last().cloned().unwrap_or_default();
                                ran.no_sandbox.get_or_insert(why);
                            }
                            Event::Problem(p) => {
                                // A plan's limit explains the errors after it.
                                if problem != Some(Failure::Limit) {
                                    problem = Some(p);
                                }
                            }
                        }
                    }
                    if ran.other_session || ran.cannot.is_some() {
                        break;
                    }
                }
                (id, text) = told(line_to), if input.is_some() => {
                    for text in talk.say(id, &text) {
                        if let Some(input) = &input {
                            let _ = input.send(text);
                        }
                    }
                    unread.push((id, text));
                }
                Some((key, yes)) = wishes.settled() => {
                    for text in talk.answer(&key, yes) {
                        if let Some(input) = &input {
                            let _ = input.send(text);
                        }
                    }
                }
                why = &mut cut => {
                    ended_early = Some(why);
                    break;
                }
            }
        }
        // It is asked first: then its session is whole, and says what it used.
        if ended_early.is_some()
            && let Some(input) = input.take()
        {
            for text in talk.interrupt() {
                let _ = input.send(text);
            }
            let ends = async {
                while let Ok(Some(line)) = lines.next_line().await {
                    let step = talk.line(&line);
                    // The turn can have begun only now: the interrupt goes to it.
                    for text in step.send {
                        let _ = input.send(text);
                    }
                    for e in step.events {
                        match e {
                            Event::Usage(t) => ran.total = Some(t),
                            Event::Result { cost, tokens, .. } => {
                                out.tokens.add(tokens);
                                out.estimate = cost.or(out.estimate);
                            }
                            _ => {}
                        }
                    }
                    if step.over {
                        return true;
                    }
                }
                true
            };
            // Before it has begun there is nothing to end.
            if ran.began && tokio::time::timeout(LEAVE, ends).await.unwrap_or(false) {
                drop(input);
                let _ = tokio::time::timeout(LEAVE, child.wait()).await;
            }
        }
    }
    if line_to.is_some() {
        progress(Progress::Listens(false));
    }
    drop(wishes);
    if let Some(l) = line_to {
        // The next one gets them.
        for (id, text) in unread {
            l.give_back(id, text);
        }
    }
    if ran.cannot.is_some() {
        stop_child(&mut child, &job, boxed.is_some()).await;
        return ran;
    }
    if ran.other_session {
        // Its prompt is not the whole task: it would work on nothing.
        stop_child(&mut child, &job, boxed.is_some()).await;
        return ran;
    }
    // It can close its output and go on.
    let mut status = None;
    if ended_early.is_none() {
        tokio::select! {
            s = child.wait() => status = Some(s),
            why = &mut cut => ended_early = Some(why),
        }
    }
    if let Some(why) = refused.last() {
        progress(Progress::Note(match refused.len() {
            1 => {
                format!("1 command was not run: Claude Code's sandbox did not start for it ({why})")
            }
            n => format!(
                "{n} commands were not run: Claude Code's sandbox did not start for them ({why})"
            ),
        }));
    }
    // How its last turn ended decides; what it said before counts too.
    let result = results.last().cloned();
    if result.as_ref().is_some_and(|(_, error)| !error) {
        results.retain(|(t, error)| !error && !t.is_empty());
        out.answers = results.into_iter().map(|(t, _)| t).collect();
        out.answers.dedup();
    }
    if let Some(why) = ended_early {
        stop_child(&mut child, &job, boxed.is_some()).await;
        ran.cut = true;
        // It answered, and only something it left running (a dev server)
        // kept it open.
        if why == "timed out" && !out.answers.is_empty() && !goes_on {
            progress(Progress::Text(
                "it was done; what it left running was stopped".into(),
            ));
            out.ok = true;
            out.text = out.answers.join("\n\n");
            ran.out = out;
            return ran;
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
        ran.out = out;
        return ran;
    }
    if boxed.is_some()
        && let Some(reads) = reads_errors
    {
        // Whether the program began is in there. All that could keep it open
        // ended with the box.
        let _ = tokio::time::timeout(Duration::from_secs(5), reads).await;
        // The program can write these lines as well: not to be run again.
        ran.started = ran.began || started.load(Ordering::Relaxed);
    }
    let errors = errors.lock().map(|e| e.clone()).unwrap_or_default();
    let exit_ok = matches!(&status, Some(Ok(s)) if s.success());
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
                    Some(Ok(s)) if !s.success() => format!("it exited with {s}"),
                    Some(Err(e)) => e.to_string(),
                    _ => "it gave no answer".into(),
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
        out.resets = out.resets.filter(|_| out.limit);
        if problem == Some(Failure::SignedOut) {
            out.text
                .push_str(" (signed out: `termos account status` shows how to sign in)");
        }
    }
    ran.named = problem.is_some_and(|p| p != Failure::Task);
    ran.out = out;
    ran.errors = errors;
    ran
}

/// The user's next message; never one without a line.
async fn told(line: Option<&Line>) -> (MessageId, String) {
    match line {
        Some(l) => l.message().await,
        None => std::future::pending().await,
    }
}

/// Ends when the time of `a` is over. What it waited for the user is not its
/// time.
async fn time_is_over(a: &Attempt) {
    let waited = || a.line.as_ref().map_or(Duration::ZERO, Line::waited);
    let (began, before) = (tokio::time::Instant::now(), waited());
    let mut end = began + a.timeout;
    loop {
        tokio::time::sleep_until(end).await;
        if let Some(l) = &a.line {
            l.is_answered().await;
        }
        let new = began + a.timeout + waited().saturating_sub(before);
        if new <= end {
            return;
        }
        end = new;
    }
}

/// What a CLI asked for and what is not settled yet. They are taken back with
/// this.
#[derive(Default)]
struct Wishes {
    open: tokio::task::JoinSet<(String, bool)>,
    by_key: Vec<(String, tokio::task::AbortHandle)>,
}

impl Wishes {
    fn put(&mut self, w: Wish, line: &Line, progress: &Show) {
        let (line, progress, key) = (line.clone(), Arc::clone(progress), w.key.clone());
        let task = self.open.spawn(async move {
            let settled = line.ask(w.shown.as_ref(), progress.as_ref()).await;
            progress(Progress::Note(asks::in_the_log(
                "more than its sandbox lets it",
                settled,
            )));
            (w.key, settled.is_yes())
        });
        self.by_key.push((key, task));
    }

    fn gone(&mut self, key: &str) {
        self.by_key.retain(|(k, t)| {
            if k == key {
                t.abort();
            }
            k != key
        });
    }

    /// The next one that is settled; `None`: there is none.
    async fn settled(&mut self) -> Option<(String, bool)> {
        loop {
            // One that was taken back says nothing.
            if let Ok(done) = self.open.join_next().await? {
                self.by_key.retain(|(k, _)| *k != done.0);
                return Some(done);
            }
        }
    }
}

/// What is said of the MCP servers `names`, which did not start; TermOS's own
/// is not meant to.
fn no_servers(names: &[String]) -> Option<String> {
    let names: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| *n != "termos")
        .collect();
    (!names.is_empty()).then(|| format!("these MCP servers did not start: {}", names.join(", ")))
}

/// Ends when the task is stopped.
async fn stopped(mut stop: watch::Receiver<bool>) {
    while stop.changed().await.is_ok() {
        if *stop.borrow() {
            return;
        }
    }
    std::future::pending().await
}

/// Stops a CLI and everything it started: its process group on Unix, its
/// job on Windows.
#[cfg(windows)]
async fn stop_child(
    child: &mut tokio::process::Child,
    job: &Option<termos_core::job::Job>,
    _boxed: bool,
) {
    if let Some(job) = job {
        job.terminate();
    }
    let _ = child.kill().await;
}

/// Stops a CLI and everything it started: its process group on Unix, its
/// job on Windows; all of a sandbox, when it is `boxed`.
#[cfg(not(windows))]
async fn stop_child(child: &mut tokio::process::Child, _job: &(), boxed: bool) {
    #[cfg(target_os = "linux")]
    if boxed && stop_box(child).await {
        return;
    }
    let _ = boxed;
    #[cfg(unix)]
    if let Some(pid) = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::TERM);
        // The CLI, and what it started, which can take longer.
        let gone = async {
            let _ = child.wait().await;
            while rustix::process::test_kill_process_group(pid).is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        if tokio::time::timeout(GRACE, gone).await.is_ok() {
            return;
        }
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill().await;
}

fn tokens_of(u: termos_ai::provider::Usage) -> Tokens {
    Tokens {
        input: u.input,
        output: u.output,
        cache_read: u.cache_read,
        cache_write: u.cache_write,
    }
}

/// How long a stopped CLI may take to end.
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(3);

/// Stops what runs in a sandbox: asks the program in it, which then saves
/// what it has (a sign-in it is renewing), and ends all of it after a while.
/// `false` when there is nothing in it yet. To ask bubblewrap itself would
/// kill the program at once.
#[cfg(target_os = "linux")]
async fn stop_box(child: &mut tokio::process::Child) -> bool {
    use rustix::process::{Signal, kill_process};
    let first = |of: i32| children(of).first().copied();
    let Some(init) = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(first)
    else {
        return false;
    };
    let pid = |id: i32| rustix::process::Pid::from_raw(id);
    // The first process of the sandbox: the others end with it, and the
    // kernel waits for them.
    let Some(all) = pid(init) else { return false };
    let Some(program) = first(init).and_then(pid) else {
        return false;
    };
    let _ = kill_process(program, Signal::TERM);
    if tokio::time::timeout(GRACE, child.wait()).await.is_err() {
        let _ = kill_process(all, Signal::KILL);
        let _ = child.wait().await;
    }
    // bubblewrap ends with the program; what else is in there is killed then,
    // and must not write any more when this returns.
    let gone = async {
        while state_and_parent(init).is_some_and(|(state, _)| !matches!(state, 'Z' | 'X')) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let _ = tokio::time::timeout(GRACE, gone).await;
    true
}

/// The processes that `of` started and that are still there.
#[cfg(target_os = "linux")]
fn children(of: i32) -> Vec<i32> {
    match std::fs::read_to_string(format!("/proc/{of}/task/{of}/children")) {
        Ok(all) => all.split_whitespace().flat_map(str::parse).collect(),
        // Not every kernel has this list.
        Err(_) => children_of_all(of),
    }
}

/// [`children`], by a look at every process.
#[cfg(target_os = "linux")]
fn children_of_all(of: i32) -> Vec<i32> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|id| state_and_parent(*id).is_some_and(|(_, p)| p == of))
        .collect()
}

/// What a process is doing (`Z`: it has ended), and who started it.
#[cfg(target_os = "linux")]
fn state_and_parent(id: i32) -> Option<(char, i32)> {
    let stat = std::fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
    // After the name, which can have anything in it.
    let mut rest = stat.rsplit_once(')')?.1.split_whitespace();
    Some((rest.next()?.chars().next()?, rest.next()?.parse().ok()?))
}

/// The profile that API tasks use.
const API_PROFILE: &str = "default";

async fn run_api(
    a: &Attempt,
    api: &ApiContext,
    progress: Show,
    stop: watch::Receiver<bool>,
) -> Outcome {
    let b = &a.choice.backend;
    // Only a conversation that can be read is gone on with.
    let resume = a.resume.as_ref().filter(|r| {
        let why = if api.agents.history {
            let dir = termos_ai::history::dir(&api.paths.state_dir);
            termos_ai::history::Saved::load(&dir, &r.session)
                .err()
                .map(|e| e.to_string())
        } else {
            Some("[agents] history is off".into())
        };
        if let Some(why) = &why {
            progress(Progress::Note(new_session(why)));
        }
        why.is_none()
    });
    let prompt = match (resume, &a.resume) {
        (None, Some(r)) => r.instead.clone(),
        _ => a.prompt.clone(),
    };
    let mut commands = a.commands.clone();
    if a.writes && !a.project_commands.is_empty() {
        match api_sandbox(api) {
            Err(why) if !a.unsandboxed_commands => progress(Progress::Note(format!(
                "the project's own test, lint and build commands are left out, as you have not said yes to running them without a sandbox: {why}"
            ))),
            _ => {
                commands.extend(a.project_commands.iter().cloned());
                commands.sort();
                commands.dedup();
            }
        }
    }
    let a2 = a.clone();
    let (found, why_not) = aside(move || rules_for(&a2)).await.unwrap_or_default();
    if let Some(why) = why_not {
        progress(Progress::Note(why));
    }
    let mut launch = termos_ai::agent::Launch {
        // Its work is in a worktree, and goes with that.
        turns: None,
        rules: Some(Arc::new(found)),
        skills: termos_ai::agent::own_skills(api.home.as_deref()),
        agents: api.agents.clone(),
        secrets: Arc::clone(&api.secrets),
        paths: api.paths.clone(),
        profile: API_PROFILE.into(),
        workspace: a.project.clone(),
        resume: resume.map(|r| r.session.clone()),
        helper: api.helper.clone(),
        config_file: api.config_file.clone(),
        home: api.home.clone(),
        record_dir: api.record_dir.clone(),
        journal: api.journal.clone(),
        list: None,
        provider: b.provider.clone(),
        model: a.choice.model.clone(),
        headless: if a.writes {
            Headless::Edits { commands }
        } else {
            Headless::ReadOnly
        },
    };
    // Each tool once, when it finishes.
    let shown = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    let was_shown = Arc::clone(&shown);
    let note = Arc::clone(&progress);
    // Whether its conversation is too long for the model, and what it has used.
    let ends = Arc::new(Mutex::new((false, Tokens::default(), None)));
    let seen = Arc::clone(&ends);
    let watcher = Arc::new(move |v: &View| {
        use termos_ai::agent::{Item, ToolState};
        if let Ok(mut seen) = seen.lock() {
            *seen = (v.full, tokens_of(v.usage), v.cost);
        }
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
    });
    let mut earlier = resume.map(|r| (r.tokens, r.cost)).unwrap_or_default();
    // What stays true when it is stopped: it can be gone on with.
    let mut unfinished = Outcome {
        session: resume.map(|r| r.session.clone()),
        session_tokens: earlier.0,
        session_cost: earlier.1,
        ..Outcome::default()
    };
    let stop = stopped(stop);
    let time = tokio::time::sleep(a.timeout);
    tokio::pin!(stop, time);
    let ask = |launch, prompt| {
        let watcher = Arc::clone(&watcher);
        termos_ai::agent::ask(launch, prompt, move |v| watcher(v))
    };
    let mut asked = Box::pin(ask(launch.clone(), prompt));
    let answer = loop {
        let answer = tokio::select! {
            r = &mut asked => r,
            () = &mut stop => {
                return Outcome { stopped: true, text: "stopped".into(), ..unfinished };
            }
            () = &mut time => {
                return Outcome {
                    text: format!("stopped after {} minutes ([harness] task-minutes)", a.timeout.as_secs() / 60),
                    ..unfinished
                };
            }
        };
        let (full, tokens, cost) = ends.lock().map(|e| *e).unwrap_or_default();
        let Some(r) = resume.filter(|_| full && answer.is_err() && launch.resume.is_some()) else {
            break answer;
        };
        // Nothing more can be done in it, but the work is not done.
        note(Progress::Note(new_session("it is too long for the model")));
        unfinished = Outcome {
            tokens: tokens.since(earlier.0),
            cost: cost.map(|c| (c - earlier.1.unwrap_or(0.0)).max(0.0)),
            ..Outcome::default()
        };
        earlier = Default::default();
        // The ids of calls can come again.
        if let Ok(mut shown) = was_shown.lock() {
            shown.clear();
        }
        launch.resume = None;
        asked = Box::pin(ask(launch.clone(), r.instead.clone()));
    };
    match answer {
        Ok(ans) => {
            // Its counts are of the whole conversation.
            let total = tokens_of(ans.usage);
            // With those of one that was too long.
            let mut tokens = total.since(earlier.0);
            tokens.add(unfinished.tokens);
            let before = unfinished.cost.unwrap_or(0.0);
            for n in ans.notes.iter().filter(|n| !ans.refused.contains(n)) {
                note(Progress::Note(n.clone()));
            }
            Outcome {
                // A part of an answer is no finished task.
                ok: ans.cut_off.is_none(),
                text: match ans.cut_off {
                    Some(why) => format!("{why}\n\n{}", ans.text),
                    None => ans.text,
                },
                tokens,
                cost: ans
                    .cost
                    .map(|c| (c - earlier.1.unwrap_or(0.0)).max(0.0) + before),
                session: Some(ans.session),
                session_tokens: total,
                session_cost: ans.cost,
                denied: ans.refused,
                ..Outcome::default()
            }
        }
        Err(e) => Outcome {
            limit: events::is_limit(&e),
            text: e,
            ..unfinished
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
            None,
            None,
            None,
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
                "Bash(cargo test:*)",
                "--disallowedTools",
                "mcp__termos"
            ]
        );
        let r = claude_args(
            None,
            false,
            &["cargo test*".into()],
            false,
            None,
            None,
            None,
        );
        assert!(r.windows(2).any(|w| w == ["--setting-sources", "user"]));
        assert!(r.contains(&"mcp__*".to_owned()));
        assert!(r.windows(2).any(|w| w == ["--permission-mode", "default"]));
        assert!(r.contains(&"--disallowedTools".to_owned()) && r.contains(&"Bash".to_owned()));
        assert!(!r.contains(&"--model".to_owned()));
        let c = codex_args(None, true, Path::new("/p"), None);
        assert!(c.windows(2).any(|w| w == ["--sandbox", "workspace-write"]));
        assert_eq!(c.last().map(String::as_str), Some("-"));
        let c = codex_args(Some("m"), false, Path::new("/p"), None);
        assert!(c.windows(2).any(|w| w == ["--sandbox", "read-only"]));
        assert!(c.windows(2).any(|w| w == ["--model", "m"]));
    }

    /// A session keeps none of the flags, and the lists of tools take every
    /// word after them.
    #[test]
    fn a_session_gone_on_with_gets_every_flag_again() {
        let new = claude_args(
            Some("m"),
            true,
            &["make".into()],
            false,
            Some("{}"),
            None,
            None,
        );
        let again = claude_args(
            Some("m"),
            true,
            &["make".into()],
            false,
            Some("{}"),
            Some("s-1"),
            None,
        );
        let without: Vec<&String> = again
            .iter()
            .filter(|a| *a != "--resume" && *a != "s-1")
            .collect();
        assert_eq!(without, new.iter().collect::<Vec<_>>());
        assert!(again.windows(2).any(|w| w == ["--resume", "s-1"]));
        assert!(again.windows(2).any(|w| w == ["--settings", "{}"]));
        for (writes, list) in [(true, "--allowedTools"), (false, "--disallowedTools")] {
            let args = claude_args(
                None,
                writes,
                &["make".into()],
                false,
                Some("{}"),
                Some("s-1"),
                None,
            );
            let at = |f: &str| args.iter().position(|a| a == f).expect("a flag");
            assert!(at("--resume") < at(list) && at("--settings") < at(list));
        }

        assert_eq!(
            codex_args(Some("m"), true, Path::new("/p"), Some("th-1")),
            [
                "exec",
                "--json",
                "--skip-git-repo-check",
                "--cd",
                "/p",
                "--sandbox",
                "workspace-write",
                "--model",
                "m",
                "resume",
                "th-1",
                "-"
            ]
        );
    }

    /// To stop what is in a sandbox, also on a kernel without the list.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_processes_of_a_program_are_found() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("sleep");
        let id = i32::try_from(child.id()).expect("an id");
        let me = i32::try_from(std::process::id()).expect("an id");
        let found = children_of_all(me).contains(&id);
        let parent = state_and_parent(id).map(|(_, p)| p);
        let _ = child.kill();
        let _ = child.wait();
        assert!(found);
        assert_eq!(parent, Some(me));
        assert_eq!(state_and_parent(id), None);
    }

    #[test]
    fn an_id_is_not_an_option() {
        for ok in ["th-1", "0199a213-81c0-7800-8aa1-bbab2a035a53", "s_1"] {
            assert!(is_session(ok), "{ok}");
        }
        for not in ["", "--last", "-c", "a b", "../x", &"a".repeat(200)] {
            assert!(!is_session(not), "{not}");
        }
    }
}
