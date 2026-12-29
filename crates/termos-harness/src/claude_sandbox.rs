// SPDX-License-Identifier: GPL-3.0-or-later
//! Claude Code's own sandbox for the commands of a task that changes files
//! (M14d).
//!
//! The code an agent wrote runs in the project's tests and builds. Claude
//! Code can run its commands in a sandbox (bubblewrap on Linux, Seatbelt on
//! macOS), but on its own it goes on without one where it cannot, and a
//! project's settings can open it. So the harness looks before the start
//! ([`available`]) and asks for it with `--settings`, which wins over the
//! project's.
//!
//! What it does not close, by Claude Code's own word: hooks, local MCP
//! servers, language servers of plugins, and the file and web tools, which
//! are not commands. That is for the sandbox around it
//! ([`crate::claude_box`]). Some of the user's own settings open it, and
//! `--settings` cannot take that back: what they let out counts as commands
//! without a sandbox ([`How::open`]).

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_ai::sandbox::around::nested_probe;
use termos_core::config::agents::SandboxMode;
use termos_core::config::harness::HarnessConfig;
use termos_core::redact::Redactor;
use termos_core::secret_env::is_secret_env;
use termos_core::{programs, project};
use termos_devkit::accounts::{self, Accounts};
use termos_devkit::cli_agents::{self, Tool};
use termos_devkit::worktrees;

use crate::backends::{Attempt, Program};
use crate::events::one_line;

/// Claude Code's own variable that takes secrets out of its commands'
/// environment. While it is set, the sandbox lets commands write outside
/// the project (seen with 2.1.358), so the harness never passes it on.
pub const SCRUB: &str = "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB";

/// Claude Code's own variable that keeps it from updating itself: not while
/// several of it are at work and nobody looks.
pub const NO_UPDATES: &str = "DISABLE_AUTOUPDATER";

/// `[harness] claude-sandbox`, `claude-hosts` and `claude-writable`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Wanted {
    pub mode: SandboxMode,
    pub hosts: Vec<String>,
    pub writable: Vec<PathBuf>,
}

impl Wanted {
    pub fn of(h: &HarnessConfig) -> Self {
        Self {
            mode: h.claude_sandbox,
            hosts: h.claude_hosts.clone(),
            writable: h.claude_writable.clone(),
        }
    }
}

/// How Claude Code runs the commands of one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct How {
    /// `--settings`, when its sandbox is used.
    pub settings: Option<String>,
    /// Why commands of the project would run without a sandbox, if any
    /// would: they need the user's yes.
    pub open: Option<String>,
    /// The commands it may run (patterns).
    pub commands: Vec<String>,
    /// The project's own settings may count, should it be trusted. Not
    /// where a command is left out: a permission rule in them would let it
    /// run all the same.
    pub project_settings: bool,
    /// For the task's log.
    pub note: String,
}

/// How `a`'s commands are run by the Claude Code at `p`; an error when the
/// settings require its sandbox and it cannot be used. Starts programs to
/// find out, so not on a thread that must not wait.
pub fn how(a: &Attempt, p: &Program) -> Result<How, String> {
    let w = &a.claude_sandbox;
    let made = if w.mode == SandboxMode::Off {
        Err("[harness] claude-sandbox is off".to_owned())
    } else {
        // Before any of them is started, to see whether it works.
        let reach = match in_reach(&search_path(p), w, &a.project) {
            Some(d) if cfg!(target_os = "linux") => Err(format!(
                "{} is on the PATH before bubblewrap, and Claude Code's commands can put another one there",
                d.display()
            )),
            _ => Ok(()),
        };
        reach
            .and_then(|()| available(p))
            .and_then(|()| settings(w, p, &a.project, &a.claude_box.env))
    };
    match made {
        Ok((settings, missing)) => within(a, p, settings, &missing),
        Err(why) if w.mode == SandboxMode::Required => Err(required(&why)),
        Err(why) => Ok(without(a, &why)),
    }
}

/// How the Claude Code at `p` runs commands, in words: for `termos harness
/// status`, which asks about no task. As slow as [`how`].
pub fn describe(mode: SandboxMode, p: &Program) -> String {
    let own = Own::of_account(p.config_dir.as_deref());
    let must = mode == SandboxMode::Required;
    match (available(p), own.describe()) {
        _ if mode == SandboxMode::Off => {
            "without its own sandbox ([harness] claude-sandbox is off)".into()
        }
        (Ok(()), None) => "in its own sandbox".into(),
        (Ok(()), Some(why)) if !(must && own.all_out()) => {
            format!("in its own sandbox; not all of them: {why}")
        }
        (Ok(()), Some(why)) | (Err(why), _) if must => {
            format!("not at all: {}", required(&why))
        }
        (Ok(()), Some(why)) | (Err(why), _) => format!("without its own sandbox: {why}"),
    }
}

/// What a backend says that is passed over for want of its sandbox.
pub fn required(why: &str) -> String {
    format!("[harness] claude-sandbox is \"required\", and it cannot be used: {why}")
}

/// Every command of `a` that is allowed, the project's own as `keep` says.
fn commands(a: &Attempt, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = a.commands.clone();
    out.extend(a.project_commands.iter().filter(|c| keep(c)).cloned());
    out.sort();
    out.dedup();
    out
}

/// For the task's log, when commands of the project are left out.
fn left_out(a: &Attempt, why: &str) -> String {
    let rules = if a.trusted {
        ", and its Claude Code settings, which can allow them"
    } else {
        ""
    };
    format!(
        "; the project's own commands (test, lint, build) that would run so are left out{rules}: {why}"
    )
}

const NO_YES: &str = "you have not said yes to that";

/// Without its sandbox: the user's own commands, and the project's only
/// when the user said yes to that.
pub fn without(a: &Attempt, why: &str) -> How {
    let yes = a.unsandboxed_commands;
    let mut note = format!("Claude Code runs its commands without its own sandbox: {why}");
    if !yes {
        note.push_str(&left_out(a, NO_YES));
    }
    How {
        settings: None,
        open: Some(why.to_owned()),
        commands: commands(a, |_| yes),
        project_settings: yes,
        note,
    }
}

/// In its sandbox, but for what the user's own settings keep out of it.
fn within(a: &Attempt, p: &Program, settings: String, missing: &[PathBuf]) -> Result<How, String> {
    let must = a.claude_sandbox.mode == SandboxMode::Required;
    let own = Own::all(a, p);
    // What lets everything out is the one to name.
    let all_out = own.iter().find(|o| o.all_out());
    let open = all_out.map_or_else(|| own.iter().find_map(Own::describe), Own::describe);
    if must
        && all_out.is_some()
        && let Some(open) = &open
    {
        return Err(required(open));
    }
    let outside = |c: &str| own.iter().any(|o| o.reaches(c));
    let any = all_out.is_some() || a.project_commands.iter().any(|c| outside(c));
    // A yes is for where there is no sandbox, not against the setting.
    let yes = a.unsandboxed_commands && !must;
    let mut note = "Claude Code runs its commands in its own sandbox".to_owned();
    if let Some(open) = &open {
        note.push_str("; not all of them: ");
        note.push_str(open);
    }
    if any && !yes {
        let why = if must {
            "claude-sandbox is \"required\""
        } else {
            NO_YES
        };
        note.push_str(&left_out(a, why));
    }
    for m in missing {
        note.push_str(&format!(
            "; {} ([harness] claude-writable) is not there, so it is left out",
            m.display()
        ));
    }
    Ok(How {
        settings: Some(settings),
        open: open.filter(|_| any && !must),
        commands: commands(a, |c| yes || !outside(c)),
        project_settings: yes || !any,
        note,
    })
}

/// What a `settings.json` of the user's does to the sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Own {
    /// `sandbox.excludedCommands`: they run outside, and `--settings` can
    /// only add to the list.
    pub excluded: Vec<String>,
    /// It sets [`SCRUB`].
    pub scrub: bool,
    /// It is there and cannot be read, so what it says is not known.
    pub unread: bool,
    /// The project's, else the account's.
    pub project: bool,
}

/// The most of a `settings.json` that is read.
const MAX_SETTINGS: u64 = 1024 * 1024;

/// A settings file of the user's or the system's: `Ok(None)` when it is not
/// there, an error when it cannot be read.
pub(crate) fn settings_file(file: &Path) -> Result<Option<String>, ()> {
    use std::io::Read as _;
    let mut text = String::new();
    // An agent can have put a pipe there, which would hold whoever opens it.
    if file.metadata().is_ok_and(|m| !m.is_file()) {
        return Err(());
    }
    match std::fs::File::open(file) {
        Ok(f) => match f.take(MAX_SETTINGS).read_to_string(&mut text) {
            Ok(_) => Ok(Some(text)),
            Err(_) => Err(()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// The settings files of a project that are there (`None`: one that cannot be
/// read): of the folders up to the repository's top, and the user's own of
/// the main checkout, which Claude Code reads in a worktree too.
pub(crate) fn projects_settings(project: &Path) -> Vec<Option<String>> {
    let (folders, top) = match project::repository(project) {
        Some(top) => (project::folders(project), top),
        None => (vec![project.to_owned()], project.to_owned()),
    };
    let main = worktrees::main_checkout(&top);
    let mut files: Vec<(&Path, PathBuf)> = folders
        .iter()
        .flat_map(|d| ["settings.json", "settings.local.json"].map(|n| (d, n)))
        .map(|(d, n)| (top.as_path(), d.join(".claude").join(n)))
        .collect();
    files.push((&main, main.join(".claude/settings.local.json")));
    files
        .into_iter()
        .filter(|(_, f)| f.symlink_metadata().is_ok())
        .map(|(top, f)| project::read_inside(top, &f, MAX_SETTINGS))
        .collect()
}

/// Whether the settings of the account in `config_dir` switch Claude Code's
/// own sandbox on.
pub fn is_on(config_dir: &Path) -> bool {
    let text = settings_file(&config_dir.join("settings.json"))
        .ok()
        .flatten();
    text.and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|v| v.pointer("/sandbox/enabled") == Some(&Value::Bool(true)))
}

impl Own {
    fn unread() -> Self {
        Self {
            unread: true,
            ..Self::default()
        }
    }

    /// The account's, and those of a trusted project.
    fn all(a: &Attempt, p: &Program) -> Vec<Self> {
        let mut out = vec![Self::of_account(p.config_dir.as_deref())];
        if a.trusted {
            out.extend(Self::of_project(&a.project));
        }
        out
    }

    fn of_account(config_dir: Option<&Path>) -> Self {
        match config_dir.map(|d| settings_file(&d.join("settings.json"))) {
            Some(Ok(text)) => text.map_or_else(Self::default, |t| Self::parse(&t)),
            None | Some(Err(())) => Self::unread(),
        }
    }

    /// What they exclude does not count: without `allowUnsandboxedCommands`
    /// Claude Code does not listen to a project there.
    fn of_project(project: &Path) -> Vec<Self> {
        projects_settings(project)
            .into_iter()
            .map(|text| Self {
                excluded: Vec::new(),
                project: true,
                ..text.map_or_else(Self::unread, |t| Self::parse(&t))
            })
            .collect()
    }

    /// Reads a `settings.json`.
    pub fn parse(text: &str) -> Self {
        if text.trim().is_empty() {
            return Self::default();
        }
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return Self::unread();
        };
        let excluded = v
            .pointer("/sandbox/excludedCommands")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let scrub = match v.pointer(&format!("/env/{SCRUB}")) {
            None | Some(Value::Null | Value::Bool(false)) => false,
            Some(Value::String(s)) => !matches!(s.trim(), "" | "0" | "false"),
            Some(_) => true,
        };
        Self {
            excluded,
            scrub,
            ..Self::default()
        }
    }

    /// Whether any command may run outside the sandbox.
    fn all_out(&self) -> bool {
        self.unread || self.scrub
    }

    /// In words, when it opens the sandbox.
    fn describe(&self) -> Option<String> {
        let whose = if self.project {
            "the project's"
        } else {
            "its account's"
        };
        if self.unread {
            return Some(format!("{whose} settings for Claude Code cannot be read"));
        }
        if self.scrub {
            return Some(format!(
                "{whose} settings set {SCRUB}, with which the sandbox does not hold"
            ));
        }
        (!self.excluded.is_empty()).then(|| {
            let hide = Redactor::new();
            let list: Vec<String> = self
                .excluded
                .iter()
                .map(|c| one_line(&hide.command(c), 40))
                .collect();
            format!(
                "{whose} settings keep `{}` out of it (sandbox.excludedCommands)",
                list.join("`, `")
            )
        })
    }

    /// Whether `command` may run outside the sandbox. By the name of the
    /// program, rather too often than not: how the patterns are compared is
    /// Claude Code's own business.
    fn reaches(&self, command: &str) -> bool {
        self.all_out() || self.excluded.iter().any(|e| names(e, command))
    }
}

/// Whether the program that the pattern `excluded` begins with is a word of
/// `command`. A pattern that begins with `*` can be any.
fn names(excluded: &str, command: &str) -> bool {
    let name = |w: &str| w.rsplit('/').next().unwrap_or(w).to_owned();
    let first = excluded
        .split_whitespace()
        // `CI=1 npm test`
        .find(|w| !w.contains('='))
        .and_then(|w| w.split([':', '*']).next())
        .map(|w| name(w.trim_matches(['"', '\''])))
        .unwrap_or_default();
    // `cd web;npm test`, `sh -c 'npm test'`, `$(npm bin)/x`
    let apart = |c: char| c.is_whitespace() || "\"'();&|`$<>{}=".contains(c);
    first.is_empty() || command.split(apart).any(|w| name(w).starts_with(&first))
}

/// How long an answer of [`available`] counts: a plan's tasks ask many
/// times, and who has just installed what was missing should not have to
/// start again.
const FRESH: Duration = Duration::from_secs(60);

/// The longest a program that is only asked something may take.
pub(crate) const LIMIT: Duration = Duration::from_secs(10);

/// Answers that count for [`FRESH`].
pub(crate) struct Seen<K, V>(Mutex<Vec<(K, Instant, V)>>);

impl<K: PartialEq, V: Clone> Seen<K, V> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// The answer for `of`, found out when there is no fresh one.
    pub(crate) fn get(&self, of: K, find_out: impl FnOnce(&K) -> V) -> V {
        if let Ok(mut seen) = self.0.lock() {
            seen.retain(|(_, at, _)| at.elapsed() < FRESH);
            if let Some((_, _, said)) = seen.iter().find(|(k, _, _)| *k == of) {
                return said.clone();
            }
        }
        let said = find_out(&of);
        if let Ok(mut seen) = self.0.lock() {
            seen.push((of, Instant::now(), said.clone()));
        }
        said
    }
}

/// A program, the `PATH` it gets, and its version where that is known.
type Which = (PathBuf, OsString, Option<String>);

/// Whether the Claude Code at `p` can run commands in its sandbox here,
/// else why not. It is not left to Claude Code: with a bubblewrap that does
/// not work it starts, and refuses every command.
pub fn available(p: &Program) -> Result<(), String> {
    static SEEN: Seen<Which, Result<(), String>> = Seen::new();
    let of = (p.path.clone(), search_path(p), p.version.clone());
    SEEN.get(of, |of| find_out(p, &of.1))
}

fn find_out(p: &Program, path: &OsStr) -> Result<(), String> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err("Claude Code has none on this system".into());
    }
    let old = |v: &str| {
        let (a, b, c) = cli_agents::CLAUDE_SANDBOX;
        (!cli_agents::has_command_sandbox(v))
            .then(|| format!("Claude Code {v} is too old (TermOS uses it from {a}.{b}.{c})"))
    };
    if let Some(why) = p.version.as_deref().and_then(old) {
        return Err(why);
    }
    if cfg!(target_os = "linux") {
        let bwrap = first("bwrap", path)?.ok_or("bubblewrap (`bwrap`) is not installed")?;
        first("socat", path)?.ok_or("`socat` is not installed")?;
        works(&bwrap)?;
    }
    if p.version.is_none() {
        let v = version(p).ok_or("Claude Code does not say its version")?;
        if let Some(why) = old(&v) {
            return Err(why);
        }
    }
    Ok(())
}

/// The program `name` that Claude Code will find on `path`: it takes the
/// first there is. An error when an agent could have put it there, or can
/// ([`programs::is_safe`]).
pub(crate) fn first(name: &str, path: &OsStr) -> Result<Option<PathBuf>, String> {
    let home = std::env::home_dir();
    for dir in std::env::split_paths(path) {
        let file = dir.join(name);
        // From Claude Code's folder, which is not this one.
        if !dir.is_absolute() {
            return Err(format!(
                "`{}` is on the PATH before `{name}`: a folder of the project, where an agent can put another one",
                dir.display()
            ));
        }
        if file.is_file() {
            let real = worktrees::canonical(&file);
            let safe = |d: &Path| programs::is_safe(d, home.as_deref());
            return match safe(&dir) && real.parent().is_some_and(safe) {
                true => Ok(Some(file)),
                false => Err(format!(
                    "the `{name}` first on the PATH is {}, in a git checkout, where an agent can have put it",
                    file.display()
                )),
            };
        }
    }
    Ok(None)
}

/// A folder on `path` that Claude Code's commands may write in, and where it
/// looks for the sandbox's programs before it has both. (`None` also when
/// one is missing: [`find_out`] says which.)
fn in_reach(path: &OsStr, w: &Wanted, project: &Path) -> Option<PathBuf> {
    let home = std::env::home_dir();
    let real = worktrees::canonical;
    let theirs: Vec<PathBuf> = std::iter::once(real(project))
        .chain(
            w.writable
                .iter()
                .map(|f| real(&termos_ai::policy::expand_home(f, home.as_deref()))),
        )
        .collect();
    let mut missing = vec!["bwrap", "socat"];
    let mut found = None;
    for dir in std::env::split_paths(path) {
        if found.is_none() && theirs.iter().any(|t| real(&dir).starts_with(t)) {
            found = Some(dir.clone());
        }
        missing.retain(|name| !dir.join(name).is_file());
        if missing.is_empty() {
            return found;
        }
    }
    None
}

/// Whether bubblewrap can make the namespaces that Claude Code needs, both
/// levels of them: with the second one missing it starts, and refuses every
/// command. Ubuntu, containers and some kernels forbid them.
fn works(bwrap: &Path) -> Result<(), String> {
    let probe = nested_probe(bwrap);
    let mut c = Command::new(&probe[0]);
    c.args(&probe[1..]);
    let why = match cli_agents::output_within(c, LIMIT) {
        Ok(o) if o.status.success() => return Ok(()),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let line = err.lines().map(str::trim).find(|l| !l.is_empty());
            line.map_or_else(|| o.status.to_string(), |l| one_line(l, 200))
        }
        Err(e) => e.to_string(),
    };
    Err(does_not_work(&why, &|f| std::fs::read_to_string(f).ok()))
}

/// What the user is told. Where the first level starts and the second does
/// not, TermOS's own sandbox works, and nothing else says what to do.
fn does_not_work(why: &str, read: &dyn Fn(&str) -> Option<String>) -> String {
    let hint = termos_ai::sandbox::hint(read);
    let hint = hint.map(|h| format!(". {h}")).unwrap_or_default();
    format!("bubblewrap does not work here ({why}){hint}")
}

/// The version of the Claude Code at `p`; one that TermOS did not install is
/// asked.
pub(crate) fn version(p: &Program) -> Option<String> {
    static SEEN: Seen<Which, Option<String>> = Seen::new();
    p.version.clone().or_else(|| {
        let of = (p.path.clone(), search_path(p), None);
        SEEN.get(of, |_| ask_version(p))
    })
}

fn ask_version(p: &Program) -> Option<String> {
    let mut c = Command::new(&p.path);
    c.arg("--version")
        .envs(p.env.iter().map(|(k, v)| (k, v)))
        .env(NO_UPDATES, "1")
        .env_remove("TERMOS_PANE");
    for v in &p.unset {
        c.env_remove(v);
    }
    let out = cli_agents::output_within(c, LIMIT).ok()?;
    cli_agents::version_said(&String::from_utf8_lossy(&out.stdout)).map(str::to_owned)
}

/// The `PATH` Claude Code gets.
pub(crate) fn search_path(p: &Program) -> OsString {
    p.env
        .iter()
        .rev()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.into())
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default()
}

/// `--settings` for a run in `project`, and the folders of
/// `claude-writable` that are not there. An error when something it has to
/// protect cannot be named in it. `let_in`: the variables with secrets that
/// its commands get.
fn settings(
    w: &Wanted,
    p: &Program,
    project: &Path,
    let_in: &[String],
) -> Result<(String, Vec<PathBuf>), String> {
    let name = |f: &Path| {
        f.to_str()
            // It can take these for a pattern, and the folder is open then.
            .filter(|t| !t.contains(['*', '?', '[', ']']))
            .map(str::to_owned)
            .ok_or_else(|| format!("the name of {} cannot be given to it", f.display()))
    };
    let git = git_folders(project)?
        .iter()
        .map(|f| name(f))
        .collect::<Result<Vec<_>, _>>()?;
    // It reads its own sign-ins itself, also in TermOS's sandbox. Its commands
    // have no use for them, nor for the keys that `.claude.json` can have.
    let own = p.around.iter();
    let own = own.flat_map(|a| a.profile.iter().chain(&a.state_file));
    let hide = p
        .hide
        .iter()
        .chain(own.filter(|f| f.exists()))
        .map(|f| name(&worktrees::canonical(f)))
        .collect::<Result<Vec<_>, _>>()?;
    let home = std::env::home_dir();
    let (there, missing): (Vec<PathBuf>, Vec<PathBuf>) = w
        .writable
        .iter()
        .map(|f| termos_ai::policy::expand_home(f, home.as_deref()))
        .partition(|f| f.is_dir());
    let there = there
        .iter()
        .map(|f| name(f))
        .collect::<Result<Vec<_>, _>>()?;
    let deny = |key: &str, all: Vec<String>| -> Vec<Value> {
        all.into_iter()
            .map(|x| json!({key: x, "mode": "deny"}))
            .collect()
    };
    let v = json!({"sandbox": {
        "enabled": true,
        // Without these two it goes on without a sandbox: when it cannot
        // start, and when a command asks to.
        "failIfUnavailable": true,
        "allowUnsandboxedCommands": false,
        // Only what is allowed runs, in the sandbox too.
        "autoAllowBashIfSandboxed": false,
        "filesystem": {
            // The user's own settings may have switched this part off.
            "disabled": false,
            // Git runs programs that the files in there name, and TermOS
            // and the user run git without a sandbox. TermOS makes the
            // commit.
            "denyWrite": git,
            "allowWrite": there,
        },
        "network": {"strictAllowlist": true, "allowedDomains": w.hosts},
        "credentials": {
            "envVars": deny("name", key_variables(p, inherited(p), let_in)),
            "files": deny("path", hide),
        },
    }});
    Ok((v.to_string(), missing))
}

/// The variables with secrets that Claude Code would pass on to its commands:
/// the sign-ins of the CLIs, and whatever else looks like one, but for what
/// the user lets in by name. `mine`: what it gets from TermOS's environment.
fn key_variables(
    p: &Program,
    mine: impl Iterator<Item = String>,
    let_in: &[String],
) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    // Always: how a key for Claude Code comes, also from its own settings.
    out.insert("ANTHROPIC_API_KEY".into());
    out.extend(
        mine.chain(p.env.iter().map(|(k, _)| k.clone()))
            // Of others Claude Code could not read the name in its settings,
            // and would not start.
            .filter(|v| is_secret_env(v) && is_name(v)),
    );
    out.retain(|v| !let_in.contains(v));
    // The account's own key is TermOS's to give.
    out.extend(p.secrets.names().map(str::to_owned));
    out.into_iter().collect()
}

/// The variables that a program started for `p` gets from TermOS's own
/// environment.
pub(crate) fn inherited(p: &Program) -> impl Iterator<Item = String> {
    std::env::vars_os()
        .filter_map(|(k, v)| (!v.is_empty()).then(|| k.into_string().ok()).flatten())
        .filter(|k| !p.unset.contains(k) && !termos_core::outer_terminal::is_about_it(k))
}

fn is_name(v: &str) -> bool {
    !v.starts_with(|c: char| c.is_ascii_digit())
        && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The git folders around `project`: its `.git` (a worktree's is a file),
/// and the folder it shares with the main checkout, which Claude Code lets
/// commands write to otherwise. None outside a repository.
fn git_folders(project: &Path) -> Result<Vec<PathBuf>, String> {
    let Some(top) = project::repository(project) else {
        return Ok(Vec::new());
    };
    let top = worktrees::canonical(&top);
    let (own, shared) =
        git_dirs(&top).ok_or("git does not say where this repository keeps its data")?;
    let mut out = vec![top.join(".git")];
    for p in [shared, own] {
        // Inside one that is there already it needs no entry of its own.
        if !out.iter().any(|o| p.starts_with(o)) {
            out.push(p);
        }
    }
    Ok(out)
}

/// The git folder of the checkout with this top, and the one it shares with
/// the repository's others: the same but in a linked worktree.
fn git_dirs(top: &Path) -> Option<(PathBuf, PathBuf)> {
    let out = look(
        top,
        &["rev-parse", "--absolute-git-dir", "--git-common-dir"],
    )?;
    let lines: Vec<&[u8]> = out.split(|b| *b == b'\n').collect();
    // One more with a line's end in a name.
    let [own, shared, b""] = lines[..] else {
        return None;
    };
    // The second can be from the folder git ran in.
    let whole = |p| worktrees::canonical(&top.join(path_of(p)));
    Some((whole(own), whole(shared)))
}

/// What git says, which only looks.
fn look(top: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut git = termos_core::git::look(top)?.git;
    git.args(args);
    let said = termos_core::git::run(git, None).ok()?;
    said.status.success().then_some(said.out)
}

/// The folders with sign-ins that Claude Code does not hide itself from its
/// commands: other accounts' and other CLIs'. It hides `in_use`, the folder
/// of the account it runs as, and `~/.claude`. Only those that are there.
pub fn other_sign_ins(
    all: &Accounts,
    in_use: Option<&Path>,
    get: &dyn Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let own = home.map(|h| h.join(".claude"));
    let mut out: Vec<PathBuf> = Vec::new();
    for tool in Tool::WITH_ACCOUNTS {
        let folders = all
            .list(tool)
            .iter()
            .filter_map(|a| a.home(get, home))
            // Also where it would be without a variable that points
            // elsewhere.
            .chain(accounts::default_home(tool, &|_| None, home))
            .collect::<Vec<_>>();
        for f in folders {
            let hidden = in_use == Some(f.as_path()) || own.as_ref() == Some(&f);
            if !hidden && f.is_dir() && !out.contains(&f) {
                out.push(f);
            }
        }
    }
    out
}

/// What is in the repository around `folder` and not in git, from its top:
/// files, and files and whole folders that it ignores. `None` when git
/// cannot say.
pub fn untracked(folder: &Path) -> Option<BTreeSet<PathBuf>> {
    let all = not_in_git(&project::repository(folder)?)?;
    Some(all.into_iter().map(|(_, f)| f).collect())
}

/// [`untracked`], each with whether it is ignored.
fn not_in_git(top: &Path) -> Option<Vec<(bool, PathBuf)>> {
    let out = look(
        top,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
            termos_core::git::NO_SUBMODULES,
        ],
    )?;
    let one = |line: &[u8]| match line {
        [b'?', b'?', b' ', f @ ..] => Some((false, path_of(f))),
        [b'!', b'!', b' ', f @ ..] => Some((true, path_of(f))),
        _ => None,
    };
    Some(out.split(|b| *b == 0).filter_map(one).collect())
}

#[cfg(unix)]
fn path_of(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    std::ffi::OsStr::from_bytes(bytes).into()
}

#[cfg(not(unix))]
fn path_of(bytes: &[u8]) -> PathBuf {
    String::from_utf8_lossy(bytes).into_owned().into()
}

/// Removes what Claude Code's sandbox leaves in the folder when it is
/// killed: empty files that it puts where a command must not make one
/// (`.bashrc`, `.mcp.json`), which would go into the next commit. By what
/// they are, as their names change: files that were not there `before`
/// ([`untracked`]), that git does not have, of 0 bytes and with mode 0444.
/// Those removed, from the top of the repository.
#[cfg(unix)]
pub fn remove_placeholders(folder: &Path, before: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    let Some((top, now)) =
        project::repository(folder).and_then(|top| not_in_git(&top).map(|now| (top, now)))
    else {
        return Vec::new();
    };
    now.into_iter()
        .filter_map(|(ignored, f)| (!ignored).then_some(f))
        // Also not in a folder that was there and ignored until now.
        .filter(|f| !f.ancestors().any(|a| before.contains(a)))
        .filter(|f| {
            let at = top.join(f);
            std::fs::symlink_metadata(&at)
                .is_ok_and(|m| m.is_file() && m.len() == 0 && m.mode() & 0o7777 == 0o444)
                && std::fs::remove_file(&at).is_ok()
        })
        .collect()
}

/// Claude Code has no sandbox here that could leave anything.
#[cfg(not(unix))]
pub fn remove_placeholders(_folder: &Path, _before: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    Vec::new()
}

/// Whether `folder` is in a linked worktree. In the main checkout another
/// Claude Code of the user's can be at work, whose sandbox needs such
/// files while its commands run.
pub fn in_worktree(folder: &Path) -> bool {
    project::repository(folder)
        .and_then(|top| git_dirs(&top))
        .is_some_and(|(own, shared)| own != shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Claude Code takes the first `bwrap` and `socat` on its `PATH`.
    #[cfg(unix)]
    #[test]
    fn its_sandbox_is_not_taken_from_a_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = worktrees::canonical(dir.path());
        let folder = |d: &str, programs: &[&str]| {
            let d = top.join(d);
            std::fs::create_dir_all(&d).expect("mkdir");
            for p in programs {
                std::fs::write(d.join(p), "").expect("write");
            }
            d
        };
        let both = ["bwrap", "socat"];
        let system = folder("usr/bin", &both);
        let venv = folder("proj/.venv/bin", &[]);
        std::fs::create_dir(top.join("proj/.git")).expect("mkdir");
        let path = |all: &[&Path]| std::env::join_paths(all).expect("PATH");
        // One of a virtual environment that has none is no matter...
        let two = path(&[&venv, &system]);
        assert_eq!(first("bwrap", &two), Ok(Some(system.join("bwrap"))));
        assert_eq!(first("bwrap", &path(&[&venv])), Ok(None));
        // ... but where its commands may write there soon can be one.
        let (project, w) = (top.join("proj"), Wanted::default());
        assert_eq!(in_reach(&two, &w, &project), Some(venv.clone()));
        assert_eq!(in_reach(&two, &w, &top.join("trees/a")), None);
        assert_eq!(in_reach(&path(&[&system, &venv]), &w, &project), None);
        assert_eq!(in_reach(&path(&[&venv]), &w, &project), None, "no socat");
        let open = Wanted {
            writable: vec![project.clone()],
            ..Wanted::default()
        };
        assert_eq!(
            in_reach(&two, &open, &top.join("trees/a")),
            Some(venv.clone())
        );
        folder("proj/.venv/bin", &both);
        let links = folder("links", &[]);
        for name in both {
            // A link leads there.
            std::os::unix::fs::symlink(venv.join(name), links.join(name)).expect("link");
            let why = first(name, &path(&[&links, &system]));
            assert!(why.is_err_and(|w| w.contains("in a git checkout")));
            let why = first(name, &two).expect_err("it is in the project");
            assert!(why.contains("in a git checkout"), "{why}");
            // From the folder it works in.
            for relative in ["", "node_modules/.bin"] {
                let why = first(name, &path(&[Path::new(relative), &system]));
                assert!(why.is_err_and(|w| w.contains("a folder of the project")));
                let after = path(&[&system, Path::new(relative)]);
                assert_eq!(first(name, &after), Ok(Some(system.join(name))));
            }
        }
    }

    /// Ubuntu's later releases let TermOS's sandbox start, and none in it.
    #[test]
    fn apparmor_is_named_where_the_second_level_fails() {
        let with = |v: &'static str| does_not_work("no", &move |_| Some(v.to_owned()));
        assert!(with("1\n").starts_with("bubblewrap does not work here (no). Ubuntu's"));
        assert!(with("1\n").contains("sudo sysctl -w kernel.apparmor"));
        assert_eq!(with("0\n"), "bubblewrap does not work here (no)");
    }

    /// Claude Code hides `~/.claude` from its commands itself, and nothing else
    /// of its own: not where the Console's sign-ins are, nor the keys that can
    /// be in `.claude.json`. (On Windows it has no sandbox for them.)
    #[cfg(unix)]
    #[test]
    fn its_commands_do_not_see_its_own_sign_ins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = worktrees::canonical(dir.path());
        let (profile, state) = (home.join(".config/anthropic"), home.join(".claude.json"));
        let other = home.join("other");
        for d in [&profile, &other, &home.join("p")] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let program = Program {
            hide: vec![other.clone()],
            around: Some(crate::claude_box::Around {
                helper: "/usr/bin/termos".into(),
                paths: termos_core::paths::Paths {
                    config_dir: home.join("c"),
                    state_dir: home.join("s"),
                    runtime_dir: home.join("r"),
                    data_dir: home.join("d"),
                },
                home: Some(home.clone()),
                record_dir: None,
                state_file: Some(state.clone()),
                shared: Vec::new(),
                profile: Some(profile.clone()),
            }),
            ..Program::default()
        };
        let hidden = || {
            let made = settings(&Wanted::default(), &program, &home.join("p"), &[]);
            let v: Value = serde_json::from_str(&made.expect("settings").0).expect("json");
            v["sandbox"]["credentials"]["files"].clone()
        };
        let deny = |all: &[&Path]| -> Value {
            let one = |f: &&Path| json!({"path": f, "mode": "deny"});
            all.iter().map(one).collect()
        };
        // One that is not there yet has no key in it.
        assert_eq!(hidden(), deny(&[&other, &profile]));
        std::fs::write(&state, "{}").expect("write");
        assert_eq!(hidden(), deny(&[&other, &profile, &state]));
    }

    #[test]
    fn what_an_accounts_settings_open() {
        let own = Own::parse(
            r#"{"sandbox": {"enabled": true, "excludedCommands": ["docker *", "npm run e2e:*", 7]}}"#,
        );
        assert_eq!(own.excluded, ["docker *", "npm run e2e:*"]);
        assert!(own.describe().is_some_and(|d| d.contains("`docker *`")));
        for (command, outside) in [
            ("docker compose up", true),
            ("npm test", true),
            ("sh -c '/usr/bin/docker ps'", true),
            ("cargo test", false),
            ("make check", false),
            ("cd web;npm test", true),
            ("make web&&docker ps", true),
        ] {
            assert_eq!(own.reaches(command), outside, "{command}");
        }
        for all in ["*", " * test", "CI=1 *", ""] {
            assert!(names(all, "cargo test"), "{all:?}");
        }
        assert!(names("CI=1 cargo *", "cargo test") && names("/usr/bin/cargo", "cargo test"));

        // It goes into the task's log, and that to the disk.
        let own = Own::parse(
            r#"{"sandbox": {"excludedCommands": ["curl -u a-longer-name:ghp_0123456789abcdefghijklmnop *"]}}"#,
        );
        assert!(own.describe().is_some_and(|d| !d.contains("ghp_")));

        // Nothing to say.
        for text in ["", "{}", r#"{"sandbox": {"excludedCommands": []}}"#] {
            let own = Own::parse(text);
            assert_eq!(own, Own::default(), "{text}");
            assert!(own.describe().is_none() && !own.reaches("cargo test"));
        }
        let scrub = |v: &str| Own::parse(&format!(r#"{{"env": {{"{SCRUB}": {v}}}}}"#)).scrub;
        assert!(scrub("\"1\"") && scrub("1") && !scrub("\"0\"") && !scrub("null"));
        let unread = Own::parse("{ // mine");
        assert!(unread.unread && unread.reaches("cargo test") && unread.describe().is_some());
    }

    /// The sign-ins of the account in use and of `~/.claude` Claude Code
    /// hides itself; its commands need the first folder for other things.
    #[test]
    fn other_sign_ins_are_hidden_and_its_own_is_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (data, home) = (dir.path().join("data"), dir.path().join("home"));
        for d in [".claude", ".codex"] {
            std::fs::create_dir_all(home.join(d)).expect("mkdir");
        }
        let mut all = Accounts::load(&data).expect("accounts");
        let get = |k: &str| (k == "CODEX_HOME").then(|| data.join("mine").display().to_string());
        std::fs::create_dir_all(data.join("mine")).expect("mkdir");
        let mut add = |tool, name| {
            let a = all.add(tool, name, None, None).expect("add");
            a.home(&|_| None, None).expect("a folder")
        };
        let (work, play) = (add(Tool::Claude, "work"), add(Tool::Claude, "play"));
        let team = add(Tool::Codex, "team");
        let hide = |in_use: &Path| {
            let mut h = other_sign_ins(&all, Some(in_use), &get, Some(&home));
            h.sort();
            h
        };
        let mut want = vec![
            play.clone(),
            team.clone(),
            data.join("mine"),
            home.join(".codex"),
        ];
        want.sort();
        // No `~/.gemini`: it is not there.
        assert_eq!(hide(&work), want);
        assert!(hide(&play).contains(&work) && !hide(&play).contains(&play));
    }

    /// Antigravity CLI's sign-in, where it is a file, is in Gemini CLI's
    /// folder: hidden whole, and not once more for a folder in it.
    #[test]
    fn other_sign_ins_name_gemini_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gemini = dir.path().join(".gemini");
        for d in ["config", "antigravity-cli"] {
            std::fs::create_dir_all(gemini.join(d)).expect("mkdir");
        }
        let all = Accounts::load(&dir.path().join("data")).expect("accounts");
        let hidden = other_sign_ins(&all, None, &|_| None, Some(dir.path()));
        assert_eq!(hidden, [gemini]);
    }

    /// GitHub's, a cloud's, the CLIs' own: an agent's tests need none of them,
    /// but where the user says so.
    #[test]
    fn secrets_are_kept_from_commands_unless_named() {
        let mut p = Program {
            env: vec![("CODEX_API_KEY".into(), "fixture".into())],
            ..Program::default()
        };
        p.secrets.set("FIXTURE_TOKEN", "fixture".into());
        let mine = [
            "PATH",
            "GITHUB_TOKEN",
            "AWS_PROFILE",
            "DB_PASSWORD",
            // No name that Claude Code's settings can have.
            "BASH_FUNC_key%%",
            "1TOKEN",
        ];
        let named = |let_in: &[&str]| {
            let let_in: Vec<String> = let_in.iter().map(|v| (*v).to_owned()).collect();
            key_variables(&p, mine.iter().map(|v| (*v).to_owned()), &let_in)
        };
        assert_eq!(
            named(&[]),
            [
                "ANTHROPIC_API_KEY",
                "AWS_PROFILE",
                "CODEX_API_KEY",
                "DB_PASSWORD",
                "FIXTURE_TOKEN",
                "GITHUB_TOKEN"
            ]
        );
        // But not the account's own key.
        assert_eq!(
            named(&["GITHUB_TOKEN", "DB_PASSWORD", "FIXTURE_TOKEN"]),
            [
                "ANTHROPIC_API_KEY",
                "AWS_PROFILE",
                "CODEX_API_KEY",
                "FIXTURE_TOKEN"
            ]
        );
    }

    #[test]
    fn an_accounts_settings_switch_its_sandbox_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!is_on(dir.path()));
        for (text, on) in [
            (r#"{"sandbox": {"enabled": true}}"#, true),
            (r#"{"sandbox": {"enabled": false}}"#, false),
            (r#"{"sandbox": {}}"#, false),
            ("{", false),
        ] {
            std::fs::write(dir.path().join("settings.json"), text).expect("write");
            assert_eq!(is_on(dir.path()), on, "{text}");
        }
    }
}
