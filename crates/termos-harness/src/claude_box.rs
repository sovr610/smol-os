// SPDX-License-Identifier: GPL-3.0-or-later
//! TermOS's sandbox around all of Claude Code, for tasks that nobody watches
//! (D-159).
//!
//! Claude Code's own sandbox ([`crate::claude_sandbox`]) holds the commands it
//! runs and nothing else: not its hooks, its servers and its file tools.
//! Around those TermOS puts its own, on Linux: they write in the project and
//! in the account's folder only, and do not see keys, other accounts, sockets
//! and what TermOS keeps. Its own goes on inside, for its commands.
//!
//! - **Never a copy of the sign-in:** it renews itself, and a renewal that is
//!   lost signs the user out. The real folder is there. Of `.claude.json`,
//!   which several of them would write at once, each run has a copy.
//! - **Its settings, hooks, skills and plugins are read-only.** That is no
//!   wall ([`termos_ai::sandbox::around`]), so [`Boxed::after`] looks whether
//!   they, or the worktree's `.git` file, are still the same. TermOS itself
//!   reads there for the next run, and follows no link that is not the user's.
//! - **It reaches listed addresses only** ([`network`], D-168): what it can
//!   read, it can send.

mod left;
pub mod network;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use secrecy::{ExposeSecret as _, SecretSlice};
use serde_json::Value;
use termos_ai::sandbox::around::{self, Bind, Cli, STARTED};
use termos_ai::sandbox::{self, Capabilities, Network, Spec};
use termos_ai::wall::{self, Computer, Endpoint, Mode, Nobody, Rules, Wall};
use termos_core::config::agents::SandboxMode;
use termos_core::config::harness::{ClaudeNetwork, HarnessConfig};
use termos_core::paths::Paths;
use termos_core::secret_env::is_secret_env;
use termos_devkit::accounts::claude_named;
use termos_devkit::cli_agents;
use termos_devkit::worktrees::canonical;

use crate::backends::{Attempt, Program};
use crate::claude_sandbox::{self, Seen};
use crate::events::one_line;
use crate::own_code::{self, Part, Record};
use network::{Limits, Of, TASKS};

/// What the box needs to know besides the program and the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Around {
    /// The `termos` binary, which starts the program inside.
    pub helper: PathBuf,
    pub paths: Paths,
    pub home: Option<PathBuf>,
    /// Where pane recordings go, if the config says so.
    pub record_dir: Option<PathBuf>,
    /// The account's `.claude.json`.
    pub state_file: Option<PathBuf>,
    /// What the account shares with the CLI's own folder, which is hidden
    /// ([`termos_devkit::accounts::Account::shared`]).
    pub shared: Vec<(PathBuf, PathBuf)>,
    /// The folder of Anthropic's other sign-ins, which are renewed there.
    pub profile: Option<PathBuf>,
}

/// `[harness] claude-box`, `claude-network` and `claude-env`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Wanted {
    pub mode: SandboxMode,
    /// Where it can go in there; the hosts are with its own sandbox's.
    pub network: ClaudeNetwork,
    /// Variables with secrets that it gets all the same.
    pub env: Vec<String>,
}

impl Wanted {
    pub fn of(h: &HarnessConfig) -> Self {
        Self {
            mode: h.claude_box,
            network: h.claude_network,
            env: h.claude_env.clone(),
        }
    }
}

const NOT_HERE: &str = "TermOS has that one on Linux only";
const NO_ACCOUNT: &str = "its account's folder is not known";

/// Whether there is anything to say where the box is not used: on a system
/// that has none nobody misses it.
pub fn offered(p: &Program) -> bool {
    cfg!(target_os = "linux") && p.around.is_some()
}

/// What a backend says that is passed over for want of the box.
pub fn required(why: &str) -> String {
    format!("[harness] claude-box is \"required\", and it cannot be used: {why}")
}

/// For the task's log.
pub fn without(why: &str) -> String {
    format!(
        "Claude Code runs without TermOS's sandbox around it: {why}. So its network is not limited"
    )
}

/// Its own sandbox does not start inside: that one holds what the agent
/// wrote, and keeps it from the network and the sign-in.
pub fn inner_kept(why: &str) -> String {
    format!("Claude Code's own sandbox does not start inside it ({why}), and that one is kept")
}

/// A box for one run of Claude Code.
#[derive(Debug)]
pub struct Boxed {
    /// Up to the program.
    argv: Vec<String>,
    /// Variables taken out of the environment.
    pub unset: Vec<String>,
    /// Variables with which it finds the wall. Claude Code's settings files
    /// count more, so they also go into `--settings`.
    pub env: Vec<(String, String)>,
    /// For the task's log.
    pub notes: Vec<String>,
    /// For the prompt: which hosts it reaches.
    pub reaches: Option<String>,
    /// What serves its network, until it is started.
    wall: Option<(Endpoint, Rules)>,
    kept: Kept,
    left: left::Run,
    /// The copy of `.claude.json`, which goes with this.
    _state: tempfile::TempDir,
}

impl Boxed {
    /// The command line that runs the program with `args` in it.
    pub fn around(&self, args: &[String]) -> Vec<String> {
        self.argv.iter().chain(args).cloned().collect()
    }

    /// Whether it has a wall that was not started yet.
    pub fn has_wall(&self) -> bool {
        self.wall.is_some()
    }

    /// Starts the wall, if it has one: before the program, which waits for it,
    /// and for as long as it runs. In a tokio runtime.
    pub fn serve(&mut self) -> Option<Wall> {
        let (endpoint, rules) = self.wall.take()?;
        let (asks, outside) = (Arc::new(Nobody), Arc::new(Computer));
        Some(wall::serve(endpoint, rules, asks, outside))
    }

    /// What there is to say about what the run left, once it has ended:
    /// something that must not change did. Puts back what TermOS made.
    pub fn after(&self) -> Vec<String> {
        let mut out = self.kept.look();
        let files: Vec<String> = self.left.settle().iter().map(|f| name(f)).collect();
        if !files.is_empty() {
            out.push(format!(
                "TermOS passes over what `{}` says now of addresses, proxies or the sign-in. What is right of it, name in claude-hosts",
                files.join("` and `")
            ));
        }
        out
    }
}

/// A window of Claude Code in the sandbox, for as long as this is kept. What
/// changes meanwhile in the files that TermOS goes by does not count
/// afterwards, for the harness and for the next window.
#[derive(Debug)]
pub struct Window {
    left: left::Run,
    dir: tempfile::TempDir,
}

impl Window {
    /// `p`: with [`Program::around`].
    pub fn begin(p: &Program) -> Result<Self, String> {
        let around = p.around.as_ref().ok_or(NOT_HERE)?;
        let account = canonical(p.config_dir.as_deref().ok_or(NO_ACCOUNT)?);
        let dir = own_folder(&around.paths)?;
        let mut files: Vec<PathBuf> = SETTINGS.iter().map(|n| account.join(n)).collect();
        // Unlike a task's, a window has the real one.
        let state = around.state_file.as_deref();
        files.extend(state.and_then(|f| state_at(f, &account).ok()));
        let left = left::Run::begin(&around.paths, &files);
        // The next window is another process.
        if let Some(e) = &left.unwritten {
            return Err(format!("it cannot be written down how it began: {e}"));
        }
        Ok(Self { left, dir })
    }

    /// A folder of the user's alone, out of sight for every sandbox.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// It has ended: the names of the files that count no more.
    pub fn over(self) -> Vec<String> {
        let mut out: Vec<String> = self.left.settle().iter().map(|f| name(f)).collect();
        out.sort();
        out
    }
}

/// What a window of the Claude Code `p` reaches in `project` without a question,
/// by the same settings as the harness's; or why its network cannot be limited.
pub fn for_a_window(
    of: &Of<'_>,
    hosts: &[String],
    p: &Program,
    project: &Path,
) -> Result<Limits, String> {
    let around = p.around.as_ref().ok_or(NOT_HERE)?;
    let mut settings = ClaudeSettings::of(p, None, Path::new(MANAGED));
    let account = canonical(p.config_dir.as_deref().ok_or(NO_ACCOUNT)?);
    let state = state_text(around, &account).map(|(at, text)| settings.of_state(&at, &text));
    let servers = state.unwrap_or_default();
    network::limits(of, Mode::Listed, hosts, &settings, &servers, project)
}

/// A box for `a`, or why there is none. `nested`: Claude Code's own sandbox is
/// to work in it. Starts programs, so not on a thread that must not wait.
pub fn make(a: &Attempt, p: &Program, nested: bool) -> Result<Boxed, NoBox> {
    let not = NoBox::from;
    let around = p.around.as_ref().ok_or(NOT_HERE)?;
    let project = canonical(&a.project);
    let caps = ready(p, around, Some(&project), a.trusted).map_err(not)?;
    if let Some(why) = not_starting(p) {
        return Err(not(why));
    }
    // From here on it is not the system or the settings.
    make_it(a, p, around, &project, &caps, nested).map_err(|no| NoBox {
        stays: no.stays.or(has_worked(p).map(|_| WORKED_BEFORE)),
        ..no
    })
}

/// Why there is no box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoBox {
    pub why: String,
    /// Why Claude Code is not run without it either: an agent can have seen to
    /// it that there is none.
    pub stays: Option<&'static str>,
}

impl From<&str> for NoBox {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

impl From<String> for NoBox {
    fn from(why: String) -> Self {
        Self { why, stays: None }
    }
}

const WORKED_BEFORE: &str =
    "it has worked before, and an agent can have seen to it that it does not now";
const CAN_BE_AN_AGENTS: &str = "an agent can have opened them";
/// Of a box of which each start failed for something else that was hidden.
pub(crate) const GONE_EACH_TIME: &str = "each time something that it hides went just then, and an agent can do that. Run the task again";

fn make_it(
    a: &Attempt,
    p: &Program,
    around: &Around,
    project: &Path,
    caps: &Capabilities,
    nested: bool,
) -> Result<Boxed, NoBox> {
    let account = p.config_dir.as_deref().ok_or(NO_ACCOUNT)?;
    if !account.exists() {
        // Claude Code makes it when it first runs, but not from inside.
        let made = termos_core::paths::ensure_private_dir(account);
        made.map_err(|e| format!("{} cannot be made: {e}", account.display()))?;
    }
    let mut folders = Folders::of(p, around, project, a.writes, &a.claude_sandbox.writable)?;
    folders.door.clone_from(&a.door);
    let state = copy_state(around, &folders.account)?;
    let kept = Kept::of(p, around, a.writes.then_some(project), &state);
    let mut in_reach: Vec<PathBuf> = SETTINGS.iter().map(|n| folders.account.join(n)).collect();
    in_reach.extend(state.in_reach.then(|| state.at.clone()));
    let left = left::Run::begin(&around.paths, &in_reach);
    let start = |network: &Network| {
        let line = || folders.command(p, around, caps, Some(&state), network);
        starting(p, nested, &line)
    };
    let made = walled(a, p, project, &state);
    let (argv, wall, mut notes) = match made {
        Ok(None) => (start(&Network::Full)?, None, Vec::new()),
        Ok(Some((endpoint, limits))) => match start(&endpoint.network()) {
            Ok(argv) => {
                let mut notes = vec![network::begins(limits.rules.mode)];
                notes.extend(limits.notes);
                (argv, Some((endpoint, limits.rules)), notes)
            }
            Err(no) if no.stays.is_some() => return Err(no),
            // Then an agent can have seen to that, too.
            Err(no) if has_worked(p) == Some(true) => return Err(no),
            Err(NoBox { why, .. }) => (
                without_wall(a, &why, &start)?,
                None,
                vec![network::open(&why)],
            ),
        },
        Err(no) if no.stays.is_some() => return Err(no),
        Err(NoBox { why, .. }) => (
            without_wall(a, &why, &start)?,
            None,
            vec![network::open(&why)],
        ),
    };
    let (mut unset, told) = taken_out(p, claude_sandbox::inherited(p), &a.claude_box.env);
    notes.insert(0, note(&folders, &told));
    let mut env = Vec::new();
    if let Some((endpoint, _)) = &wall {
        env = wall::variables(endpoint.port());
        unset.extend(claude_sandbox::inherited(p).filter(|v| wall::is_about_a_proxy(v)));
    }
    Ok(Boxed {
        argv,
        unset,
        env,
        notes,
        reaches: wall.as_ref().and_then(|(_, r)| network::for_the_prompt(r)),
        wall,
        kept,
        left,
        _state: state.dir,
    })
}

/// Of a network that is not open.
fn mode_of(n: ClaudeNetwork) -> Mode {
    match n {
        ClaudeNetwork::Record => Mode::Record,
        _ => Mode::Listed,
    }
}

/// The wall for a run, `None` where the user wants none, or why there can be
/// none.
fn walled(
    a: &Attempt,
    p: &Program,
    project: &Path,
    state: &State,
) -> Result<Option<(Endpoint, network::Limits)>, NoBox> {
    let mode = a.claude_box.network;
    if mode == ClaudeNetwork::Open {
        return Ok(None);
    }
    let mut settings = ClaudeSettings::of(p, a.trusted.then_some(project), Path::new(MANAGED));
    let servers = settings.of_state(&state.at, state.text.0.expose_secret());
    let hosts = &a.claude_sandbox.hosts;
    let limits = network::limits(&TASKS, mode_of(mode), hosts, &settings, &servers, project)?;
    let endpoint = Endpoint::bind(state.dir.path(), &limits.rules.doors);
    let endpoint = endpoint.map_err(|e| NoBox {
        why: format!("no way out of the sandbox can be made: {e}"),
        // The settings can change; this is something else.
        stays: (has_worked(p) == Some(true)).then_some(WORKED_BEFORE),
    })?;
    Ok(Some((endpoint, limits)))
}

/// The box without its wall, for want of one (`why`), unless the user requires
/// it.
fn without_wall(
    a: &Attempt,
    why: &str,
    start: &dyn Fn(&Network) -> Result<Vec<String>, NoBox>,
) -> Result<Vec<String>, NoBox> {
    let argv = start(&Network::Full)?;
    let must = a.claude_box.mode == SandboxMode::Required;
    if must && a.claude_box.network == ClaudeNetwork::Listed {
        return Err(cannot_limit(why).into());
    }
    Ok(argv)
}

fn cannot_limit(why: &str) -> String {
    format!("its network cannot be limited there: {why}")
}

/// Why the Claude Code at `p` gets no box, whatever the task; `None` when it
/// can have the one that is wanted. `project`: where it is to work, and whether
/// it is trusted: then its settings count.
pub fn why_not(p: &Program, w: &Wanted, project: Option<&Path>, trusted: bool) -> Option<String> {
    let Some(around) = p.around.as_ref() else {
        return Some(NOT_HERE.into());
    };
    let project = project.map(canonical);
    let limited = || {
        let must = w.mode == SandboxMode::Required && w.network == ClaudeNetwork::Listed;
        let settings = must.then(|| ClaudeSettings::of(p, None, Path::new(MANAGED)));
        let why = network::way_out(&settings?).err();
        why.map(|why| cannot_limit(&why))
    };
    ready(p, around, project.as_deref(), trusted)
        .err()
        .or_else(|| not_starting(p))
        .or_else(limited)
}

/// How the Claude Code at `p` runs in `project`, in words, for `termos harness
/// status`. As slow as [`make`].
pub fn describe(h: &HarnessConfig, p: &Program, project: &Path) -> String {
    if h.claude_box == SandboxMode::Off {
        return "without TermOS's sandbox around it ([harness] claude-box is off)".into();
    }
    let nested = h.claude_sandbox != SandboxMode::Off && claude_sandbox::available(p).is_ok();
    let try_it = || {
        let around = p.around.as_ref().ok_or(NOT_HERE)?;
        let project = canonical(project);
        let caps = ready(p, around, Some(&project), false)?;
        not_starting(p).map_or(Ok(()), Err)?;
        let folders = Folders::of(p, around, &project, true, &h.claude_writable)?;
        let start = |network: &Network| {
            let line = || folders.command(p, around, &caps, None, network);
            starting(p, nested, &line).map_err(|no| no.why)
        };
        if h.claude_network == ClaudeNetwork::Open {
            start(&Network::Full)?;
            return Ok("; its network is open (claude-network)".into());
        }
        let limited = || {
            let mut settings = ClaudeSettings::of(p, None, Path::new(MANAGED));
            let state = state_text(around, &folders.account);
            let servers = state.map(|(at, text)| settings.of_state(&at, &text));
            let servers = servers.unwrap_or_default();
            let (mode, hosts) = (mode_of(h.claude_network), &h.claude_hosts);
            let limits = network::limits(&TASKS, mode, hosts, &settings, &servers, &project)?;
            let dir = own_folder(&around.paths)?;
            let endpoint = Endpoint::bind(dir.path(), &limits.rules.doors);
            start(&endpoint.map_err(|e| e.to_string())?.network())?;
            let passed = settings.passed_over(TASKS.list).map(|p| format!("; {p}"));
            Ok::<_, String>(network::describe(&limits.rules) + &passed.unwrap_or_default())
        };
        limited().or_else(|why| {
            start(&Network::Full)?;
            let must = h.claude_box == SandboxMode::Required;
            if must && h.claude_network == ClaudeNetwork::Listed {
                return Err(cannot_limit(&why));
            }
            Ok(format!("; its network is not limited: {why}"))
        })
    };
    // Only there could it be.
    let open = match h.claude_network {
        ClaudeNetwork::Open => String::new(),
        _ if cfg!(target_os = "linux") => "; its network is not limited".into(),
        _ => format!("; its network is not limited: {}", network::LINUX_ONLY),
    };
    match try_it() {
        Ok(network) => format!("in TermOS's sandbox{network}"),
        Err(why) if h.claude_box == SandboxMode::Required => {
            format!("not at all: {}", required(&why))
        }
        Err(why) => format!("without TermOS's sandbox around it: {why}{open}"),
    }
}

/// What does not depend on the task: the system, the program, its account.
fn ready(
    p: &Program,
    around: &Around,
    project: Option<&Path>,
    trusted: bool,
) -> Result<Capabilities, String> {
    if !cfg!(target_os = "linux") {
        return Err(NOT_HERE.into());
    }
    // Else each task would go without, for as long as the desktop runs.
    if !around.helper.is_file() {
        return Err("TermOS has been updated or moved: start it again".into());
    }
    // Root's rights go with a sandbox, and Claude Code's own needs them.
    #[cfg(unix)]
    if termos_core::paths::current_uid() == 0 {
        return Err("TermOS runs as root".into());
    }
    static SEEN: Seen<PathBuf, Capabilities> = Seen::new();
    let caps = SEEN.get(around.helper.clone(), |h| sandbox::probe_now(Some(h)));
    if let Some(why) = caps.missing() {
        return Err(why);
    }
    let v = claude_sandbox::version(p).ok_or("Claude Code does not say its version")?;
    if !cli_agents::fits_the_box(&v) {
        let (a, b, c) = cli_agents::CLAUDE_BOX;
        return Err(format!(
            "Claude Code {v} is too old (TermOS uses it from {a}.{b}.{c})"
        ));
    }
    let account = p.config_dir.as_deref();
    let account = account.ok_or(NO_ACCOUNT)?;
    let home = around.home.as_deref().map(canonical);
    // With `~/.bashrc` in it, which the user's next shell runs.
    let all = |d: &Path| home.as_ref().is_some_and(|h| h.starts_with(d));
    if project.is_some_and(all) {
        return Err("this project has your whole home folder in it".into());
    }
    if all(&canonical(account)) {
        return Err("its account's folder has your whole home folder in it".into());
    }
    let settings = ClaudeSettings::of(p, project.filter(|_| trusted), Path::new(MANAGED));
    match signs_in_outside(&settings) {
        Some(why) => Err(why),
        None => Ok(caps),
    }
}

/// Where a company's administrators keep Claude Code's settings.
const MANAGED: &str = "/etc/claude-code";

/// The cloud providers that Claude Code can be told to use.
const CLOUDS: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
];

/// Its way to the model through a socket on this computer.
const SOCKET: &str = "ANTHROPIC_UNIX_SOCKET";

/// Settings that name a program for the sign-in.
const HELPERS: &[&str] = &[
    "apiKeyHelper",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
];

/// Where Claude Code puts its temporary files, else in `/tmp`.
const ITS_TMP: &str = "CLAUDE_CODE_TMPDIR";

/// What Claude Code finds in its settings files, and in the variables that it
/// is started with. What it cannot read, it leaves out as well.
struct ClaudeSettings<'a> {
    p: &'a Program,
    account: Vec<Value>,
    project: Vec<Value>,
    /// The company's: they count more than all others, `--settings` too.
    company: Vec<Value>,
    /// The account's files that a run changed: they are not in here.
    passed: Vec<String>,
}

impl<'a> ClaudeSettings<'a> {
    /// `project`: a trusted one, whose settings count. `managed`: the folder of
    /// the administrators.
    fn of(p: &'a Program, project: Option<&Path>, managed: &Path) -> Self {
        let read = |texts: Vec<String>| {
            let all = texts.iter().map(|t| serde_json::from_str(t));
            all.flatten().map(|v| left::counts(&v)).collect()
        };
        let mut passed = Vec::new();
        let mut own = |name: &str| {
            let file = canonical(p.config_dir.as_deref()?).join(name);
            let v = left::read(&file);
            let left = is_left(p, &file, &v);
            left.then(|| passed.push(name.to_owned()));
            (!left).then_some(v)
        };
        let [account, sent] = SETTINGS.map(&mut own);
        let theirs = project.map(claude_sandbox::projects_settings);
        let theirs = theirs.unwrap_or_default().into_iter().flatten();
        let mut company: Vec<Value> = read(managed_settings(managed));
        company.extend(sent);
        Self {
            p,
            account: account.into_iter().collect(),
            project: read(theirs.collect()),
            company,
            passed,
        }
    }

    /// What counts of the `.claude.json` at `at` with this `text`.
    fn of_state(&mut self, at: &Path, text: &[u8]) -> Value {
        let v = serde_json::from_slice(text).unwrap_or_default();
        let v = left::counts(&v);
        if is_left(self.p, at, &v) {
            self.passed.push(name(at));
            return Value::Null;
        }
        v
    }

    /// What to say about files that do not count, if there are any.
    fn passed_over(&self, list: &str) -> Option<String> {
        let names: Vec<String> = self.passed.iter().map(|n| format!("`{n}`")).collect();
        (!names.is_empty()).then(|| {
            format!(
                "TermOS passes over {} in its account's folder, since what it says of addresses, proxies or the sign-in changed during a run: look at it, and name the hosts that are right in {list}",
                names.join(" and ")
            )
        })
    }

    /// All files, the last one counts most.
    fn all(&self) -> impl DoubleEndedIterator<Item = &Value> {
        let own = self.account.iter().chain(&self.project);
        own.chain(&self.company)
    }

    fn not_the_projects(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.account.iter().chain(&self.company)
    }

    /// What a variable comes to, by the files `of`: they overwrite what it was
    /// started with, with an empty one too.
    fn comes_to<'v>(&self, name: &str, of: impl DoubleEndedIterator<Item = &'v Value>) -> String {
        let own = self.p.env.iter().rev().find(|(k, _)| k == name);
        let mine = || {
            let kept = !self.p.unset.iter().any(|u| u == name);
            kept.then(|| std::env::var(name).ok()).flatten()
        };
        let files = of.filter_map(|v| v.get("env")?.get(name));
        files
            .map(plain)
            .next_back()
            .or_else(|| own.map(|(_, v)| v.clone()))
            .or_else(mine)
            .unwrap_or_default()
    }

    fn variable(&self, name: &str) -> String {
        self.comes_to(name, self.all())
    }

    /// The same without the project's word: it could send everything to a
    /// server of its own.
    fn users(&self, name: &str) -> String {
        self.comes_to(name, self.not_the_projects())
    }

    /// Whether the company's settings give the variable a value.
    fn company_sets(&self, name: &str) -> bool {
        let mut set = self.company.iter().filter_map(|v| v.get("env")?.get(name));
        set.any(|v| !plain(v).is_empty())
    }

    /// Whether one of them has something at `key`.
    fn names(&self, key: &str) -> bool {
        let given = |v: &Value| v.get(key).is_some_and(|x| !plain(x).trim().is_empty());
        self.all().any(given)
    }
}

fn is_left(p: &Program, file: &Path, v: &Value) -> bool {
    let around = p.around.as_ref();
    around.is_some_and(|a| left::is_left(&a.paths, file, v))
}

/// Why Claude Code could not sign in inside, or not work there, by its
/// settings and variables: what it needs for that is hidden or read-only.
fn signs_in_outside(s: &ClaudeSettings<'_>) -> Option<String> {
    let on = |v: String| {
        let v = v.trim().to_ascii_lowercase();
        !["", "0", "false", "no", "off", "null"].contains(&v.as_str())
    };
    if CLOUDS.iter().any(|c| on(s.variable(c))) {
        return Some("it signs in at a cloud provider, whose keys are hidden in it".into());
    }
    if !s.variable(SOCKET).is_empty() {
        return Some(format!(
            "it reaches its model through a socket, which is hidden in it ({SOCKET})"
        ));
    }
    if let Some(key) = HELPERS.iter().find(|k| s.names(k)) {
        return Some(format!("its settings get the key from a program ({key})"));
    }
    // From its own environment it is taken out.
    let tmp = s.all().filter_map(|v| v.get("env")?.get(ITS_TMP));
    let tmp = tmp.map(plain).next_back().unwrap_or_default();
    (!tmp.is_empty() && !Path::new(&tmp).starts_with("/tmp"))
        .then(|| format!("its settings put its temporary files elsewhere ({ITS_TMP})"))
}

/// A value of `env` in a settings file, as the variable gets it.
fn plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

/// The administrators' settings: the file, then the parts beside it.
fn managed_settings(dir: &Path) -> Vec<String> {
    let mut files = vec![dir.join("managed-settings.json")];
    let parts = std::fs::read_dir(dir.join("managed-settings.d"));
    let mut parts: Vec<PathBuf> = parts
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|f| f.extension().is_some_and(|x| x == "json"))
        .collect();
    parts.sort();
    files.append(&mut parts);
    files
        .iter()
        .filter_map(|f| claude_sandbox::settings_file(f).ok().flatten())
        .collect()
}

/// Which programs of Claude Code did not begin in the box, though without it
/// they did: its path, version and account, and why.
static NOT_STARTING: Mutex<Vec<(Which, String)>> = Mutex::new(Vec::new());

type Which = (PathBuf, Option<String>, Option<PathBuf>);

fn which(p: &Program) -> Which {
    (
        p.path.clone(),
        claude_sandbox::version(p),
        p.config_dir.clone(),
    )
}

fn not_starting(p: &Program) -> Option<String> {
    let this = which(p);
    let all = NOT_STARTING.lock().ok()?;
    let why = all.iter().find(|(w, _)| *w == this);
    why.map(|(_, why)| why.clone())
}

/// Says that this Claude Code gets no box from now on, until TermOS starts
/// again: it did not begin in one (`why`), and did without.
pub(crate) fn give_up(p: &Program, why: &str) {
    let this = which(p);
    if let Ok(mut all) = NOT_STARTING.lock() {
        all.retain(|(w, _)| *w != this);
        all.push((this, why.to_owned()));
    }
}

/// Why this Claude Code is not run without the box, though `auto` would let
/// it: an agent can have changed its hooks, and made them end the next one
/// early so that it is started again outside.
pub(crate) fn only_inside(p: &Program) -> Option<String> {
    let account = canonical(p.config_dir.as_deref()?);
    let around = p.around.as_ref()?;
    let mut names = own_code::changed(&around.paths.state_dir, &account);
    let mut settings = ClaudeSettings::of(p, None, Path::new(MANAGED));
    let state = state_text(around, &account);
    state.map(|(at, text)| settings.of_state(&at, &text));
    names.extend(settings.passed.iter().map(|n| format!("`{n}`")));
    names.sort();
    names.dedup();
    (!names.is_empty()).then(|| own_code::not_outside(&names))
}

/// The user has looked at what changed in the accounts' settings: it counts.
pub(crate) fn settings_are_right(paths: &Paths) -> std::io::Result<()> {
    left::right(paths)
}

/// Where Claude Code works, and what for.
struct Folders<'a> {
    project: &'a Path,
    account: PathBuf,
    writes: bool,
    /// `[harness] claude-writable`, as far as it is there and counts.
    more: Vec<PathBuf>,
    /// Where its questions go ([`Attempt::door`]).
    door: Option<PathBuf>,
}

impl<'a> Folders<'a> {
    fn of(
        p: &Program,
        around: &Around,
        project: &'a Path,
        writes: bool,
        writable: &[PathBuf],
    ) -> Result<Self, String> {
        let home = around.home.as_deref();
        let more = writable
            .iter()
            .map(|f| canonical(&termos_ai::policy::expand_home(f, home)))
            // It must not become a way to change what is only to be read.
            .filter(|f| writes || !(f.starts_with(project) || project.starts_with(f)))
            .filter(|f| f.is_dir());
        Ok(Self {
            project,
            account: canonical(p.config_dir.as_deref().ok_or(NO_ACCOUNT)?),
            writes,
            more: more.collect(),
            door: None,
        })
    }

    /// Links in the account's folder to folders where it cannot write: some
    /// keep their conversations (`projects`) on another disk. TermOS does not
    /// follow them by itself, as an agent can have made one.
    fn leads_out(&self) -> Vec<String> {
        let open = |to: &Path| {
            let mut all = self.more.iter().chain([&self.account]);
            all.any(|d| to.starts_with(d)) || self.writes && to.starts_with(self.project)
        };
        let all = std::fs::read_dir(&self.account);
        let links = all.into_iter().flatten().flatten().map(|e| e.path());
        let mut out: Vec<String> = links
            .filter(|f| f.is_symlink() && f.is_dir() && !open(&canonical(f)))
            .map(|f| name(&f))
            .filter(|n| !CODE.contains(&n.as_str()) && !AT_WORK.contains(&n.as_str()))
            .collect();
        out.sort();
        out
    }

    /// The command line up to the program.
    fn command(
        &self,
        p: &Program,
        around: &Around,
        caps: &Capabilities,
        state: Option<&State>,
        network: &Network,
    ) -> Result<Vec<String>, String> {
        let (account, home) = (&self.account, around.home.as_deref());
        let mut writable: Vec<PathBuf> = around.profile.iter().map(|d| canonical(d)).collect();
        writable.retain(|d| d.is_dir());
        writable.extend(self.more.iter().cloned());
        let workspace = if self.writes {
            writable.push(account.clone());
            self.project.to_owned()
        } else {
            account.clone()
        };
        let mut hidden = sandbox::hidden(&around.paths, home, around.record_dir.as_deref());
        hidden.extend(p.hide.iter().cloned());
        // Another Claude Code of this account listens there, one that nobody
        // holds.
        hidden.extend(
            sandbox::listening_sockets(&Network::Full)
                .into_iter()
                .filter(|s| s.starts_with(account)),
        );
        let at_work = AT_WORK.iter().map(|n| account.join(n));
        hidden.extend(at_work.filter(|d| d.is_dir()));
        let spec = Spec {
            workspace,
            writable,
            readable: Vec::new(),
            hidden,
            hide_sockets: true,
            network: network.clone(),
            cwd: self.project.to_owned(),
            keep_env: true,
            git_writable: false,
        };
        let read = |from: PathBuf, to: PathBuf| Bind {
            from,
            to,
            write: false,
        };
        let mut binds: Vec<Bind> = code_in(account)
            .into_iter()
            .map(|f| read(f.clone(), f))
            .collect();
        let shared = around.shared.iter().cloned();
        binds.extend(shared.map(|(real, at)| read(real, at)));
        if !self.writes && self.project.starts_with(account) {
            binds.push(read(self.project.to_owned(), self.project.to_owned()));
        }
        // Git looks there; in `/tmp` nothing shows by itself. But not a folder
        // that is hidden: `~/.claude` can be kept in git.
        let top = termos_core::project::repository(self.project);
        let wider = |t: &PathBuf| t != self.project && !Path::new("/tmp").starts_with(t);
        let seen = |t: &PathBuf| !spec.hidden.iter().any(|h| t.starts_with(canonical(h)));
        if let Some(top) = top.filter(wider).filter(seen) {
            binds.push(read(top.clone(), top));
        }
        binds.extend(state.map(|s| Bind {
            from: s.dir.path().join(STATE),
            to: s.at.clone(),
            write: true,
        }));
        // Its questions go out there. Hidden with the others it would be.
        binds.extend(self.door.clone().map(|d| Bind {
            write: true,
            ..read(d.clone(), d)
        }));
        let program = [p.path.display().to_string()];
        let cli = Cli { headless: true };
        around::wrap_cli(&spec, &binds, caps, &around.helper, cli, &program)
            .map_err(|e| e.to_string())
    }
}

/// What in an account's folder is code or instructions, which the user's next
/// Claude Code runs or follows, and nobody holds that one.
pub const CODE: &[&str] = &[
    "settings.json",
    // The home folder's, for who works there.
    "settings.local.json",
    // Any key can be bound to a yes.
    "keybindings.json",
    "CLAUDE.md",
    "hooks",
    "commands",
    "agents",
    "skills",
    "plugins",
    "output-styles",
    "rules",
    "workflows",
    "bin",
    "scripts",
    // Claude Code itself, as older versions installed it.
    "local",
    // What the browser starts for it.
    "chrome",
];

/// A company's settings, hooks among them, as Claude Code last got them, and
/// what the user agreed to. That they appear is no news: it makes them itself.
const MANAGED_COPY: &[&str] = &[SENT, "remote-settings-consent.json"];

/// The settings themselves.
const SENT: &str = "remote-settings.json";

/// The files in the account's folder whose settings TermOS goes by.
const SETTINGS: [&str; 2] = ["settings.json", SENT];

/// What the Claude Codes that are at work keep there about themselves: the
/// scripts that each runs before its commands, the key to an editor, sessions
/// in the background, messages to agents of a team. One inside would clear the others' away, as it does not
/// see their processes; and nobody holds those. It gets folders of its own.
pub const AT_WORK: &[&str] = &[
    "sessions",
    "shell-snapshots",
    "session-env",
    "ide",
    "jobs",
    "daemon",
    "teams",
];

/// [`CODE`] and [`MANAGED_COPY`] that are there, the scripts and texts beside
/// them that the settings can name, and what links among them lead to.
pub fn code_in(account: &Path) -> Vec<PathBuf> {
    let known = CODE.iter().chain(MANAGED_COPY).map(|n| account.join(n));
    let known = known.filter(|p| p.exists());
    let all = known.chain(claude_named(account)).collect();
    with_links(all, account, None)
}

/// `all`, and what the links among them lead to where the agent writes: in
/// its folder `own`, and in the `project`. Nothing can be mounted on a link,
/// and the agent would write through it. In `own` also the links in a folder
/// of `all`: each skill can be one.
pub fn with_links(all: BTreeSet<PathBuf>, own: &Path, project: Option<&Path>) -> Vec<PathBuf> {
    let leads = |p: &Path| p.is_symlink().then(|| canonical(p));
    let mut out = all.clone();
    for p in &all {
        let to = leads(p).filter(|t| t.exists());
        let into = |d: &Path| to.as_ref().is_some_and(|t| t.starts_with(d));
        // The project itself is the user's to work on.
        let holds = |d: &Path| to.as_ref().is_some_and(|t| d.starts_with(t));
        if !holds(own) && (into(own) || project.is_some_and(|d| into(d) && !holds(d))) {
            out.extend(to.clone());
        }
        let below = std::fs::read_dir(p).into_iter().flatten().flatten();
        let below = below.filter_map(|e| leads(&e.path()));
        out.extend(below.filter(|t| t.exists() && t.starts_with(own) && !own.starts_with(t)));
    }
    out.into_iter().collect()
}

/// The name of the copy.
const STATE: &str = "state.json";

/// What is in a file of the account's, which can have a key in it.
#[derive(Debug, Clone)]
struct Text(SecretSlice<u8>);

impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.0.expose_secret() == other.0.expose_secret()
    }
}

/// A run's copy of the account's `.claude.json`.
struct State {
    /// A folder of its own, with the copy in it.
    dir: tempfile::TempDir,
    /// Where the real one is.
    at: PathBuf,
    text: Text,
    /// It lies in the account's folder, where agents write.
    in_reach: bool,
}

/// Makes the copy. In a sandbox the file can only be saved in place, which is
/// safe for one Claude Code at a time, and there are several.
fn copy_state(around: &Around, account: &Path) -> Result<State, String> {
    let file = around.state_file.as_deref();
    let file = file.ok_or("its account's .claude.json is not known")?;
    let bad = |e: std::io::Error| format!("no copy of {}: {e}", file.display());
    let dir = own_folder(&around.paths)?;
    let at = state_at(file, account).map_err(bad)?;
    let in_reach = at.starts_with(account);
    let text = match read_no_link(&at) {
        Ok(t) => t,
        // bubblewrap can put nothing at a place that is not there. Claude
        // Code's own documents say to make it so.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let empty = b"{}\n".to_vec();
            match private_file(&at, &empty) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(bad(e)),
                _ => empty,
            }
        }
        Err(e) => return Err(bad(e)),
    };
    // It can have a key in it.
    private_file(&dir.path().join(STATE), &text).map_err(bad)?;
    Ok(State {
        dir,
        at,
        text: Text(text.into()),
        in_reach,
    })
}

/// A folder for one run, for the copy and the doorway of its network. All of
/// them are in one, which the sandboxes of other agents hide.
pub fn own_folder(paths: &Paths) -> Result<tempfile::TempDir, String> {
    let all = sandbox::state_copies(paths);
    let make = || {
        // It too: in `/tmp` it can be another user's, who could put any folder
        // in the place of ours.
        termos_core::paths::ensure_private_dir(&paths.runtime_dir)?;
        termos_core::paths::ensure_private_dir(&all)?;
        sweep(&all);
        left::sweep(paths);
        let dir = tempfile::Builder::new()
            .prefix(&format!("{}-", std::process::id()))
            .tempdir_in(&all)?;
        termos_core::paths::ensure_private_dir(dir.path())?;
        Ok(dir)
    };
    make().map_err(|e: std::io::Error| format!("no folder in {}: {e}", all.display()))
}

/// Where the account's `.claude.json` is and what is in it, if it is there.
fn state_text(around: &Around, account: &Path) -> Option<(PathBuf, Vec<u8>)> {
    let at = state_at(around.state_file.as_deref()?, account).ok()?;
    let text = read_no_link(&at).ok()?;
    Some((at, text))
}

/// Where the `.claude.json` at `file` really is: links of the user's are
/// followed, but none in the account's folder. An agent can have made that,
/// and the key it leads to would be in the next one's copy.
fn state_at(file: &Path, account: &Path) -> std::io::Result<PathBuf> {
    let mut at = around::target(file);
    for _ in 0..40 {
        let Ok(to) = std::fs::read_link(&at) else {
            return Ok(at);
        };
        if at.starts_with(account) {
            break;
        }
        at = around::target(&at.parent().unwrap_or(&at).join(to));
    }
    Err(std::io::Error::other(IN_ITS_PLACE))
}

const IN_ITS_PLACE: &str = "something else is in its place";

/// What is in `file`, which has to be one, not a link to one or a pipe.
fn read_no_link(file: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    if !file.symlink_metadata()?.is_file() {
        return Err(std::io::Error::other(IN_ITS_PLACE));
    }
    let mut how = std::fs::OpenOptions::new();
    how.read(true);
    // It can be another one by now.
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt as _;
        let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
        how.custom_flags(flags.bits().cast_signed());
    }
    let mut text = Vec::new();
    how.open(file)?.read_to_end(&mut text)?;
    Ok(text)
}

/// Makes `file`, which must not be there yet, for the user alone.
fn private_file(file: &Path, text: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut how = std::fs::OpenOptions::new();
    how.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        how.mode(0o600);
    }
    how.open(file)?.write_all(text)
}

/// Removes the copies of a TermOS that was killed: the name of each begins with
/// the id of the process that made it.
fn sweep(dir: &Path) {
    if !cfg!(target_os = "linux") {
        // Nobody could tell which one that is; and there are none.
        return;
    }
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten();
    for e in all {
        let name = e.file_name();
        let of = name.to_str().and_then(|n| n.split('-').next());
        let of = of.and_then(|n| n.parse::<u32>().ok());
        if of.is_some_and(|id| !Path::new("/proc").join(id.to_string()).exists()) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Accounts of which a Claude Code has worked in a box in this process, and
/// whether with a wall.
static WORKED: Mutex<BTreeMap<PathBuf, bool>> = Mutex::new(BTreeMap::new());

/// A run of `p` began in its box.
pub(crate) fn worked(p: &Program, walled: bool) {
    if let (Some(account), Ok(mut all)) = (&p.config_dir, WORKED.lock()) {
        *all.entry(canonical(account)).or_default() |= walled;
    }
}

/// Whether a box of this account's has worked before, and then whether one with
/// a wall. When none can be made now, an agent can have done that: by filling
/// the disk, for example.
fn has_worked(p: &Program) -> Option<bool> {
    let account = canonical(p.config_dir.as_deref()?);
    WORKED.lock().ok()?.get(&account).copied()
}

/// The command line that `line` makes, once a box started with it: again where
/// a socket went meanwhile, as `line` then knows better.
fn starting(
    p: &Program,
    nested: bool,
    line: &dyn Fn() -> Result<Vec<String>, String>,
) -> Result<Vec<String>, NoBox> {
    let mut left = sandbox::STARTS;
    loop {
        left -= 1;
        let argv = line().map_err(|why| NoBox {
            stays: (why == sandbox::TOO_MANY_SOCKETS).then_some(CAN_BE_AN_AGENTS),
            why,
        })?;
        let mut said = String::new();
        match tries(p, &argv, nested, &mut said) {
            Ok(()) => return Ok(argv),
            Err(_) if left > 0 && gone_meanwhile(&said) => {}
            Err(why) => {
                let stays = gone_meanwhile(&said).then_some(GONE_EACH_TIME);
                return Err(NoBox { why, stays });
            }
        }
    }
}

/// Whether a trial start failed only because something that was hidden has gone.
/// Also when the inner sandbox says so: it goes through the same mounts.
fn gone_meanwhile(said: &str) -> bool {
    let inner = said.strip_prefix(STARTED).map(str::trim_start);
    sandbox::did_not_start(inner.unwrap_or(said))
}

/// Runs a command that does nothing in the box that `argv` makes, in the
/// program's place. `said`: what came on stderr.
fn tries(p: &Program, argv: &[String], nested: bool, said: &mut String) -> Result<(), String> {
    let (_, before) = argv.split_last().ok_or("nothing to run")?;
    let inside = if nested {
        // As Claude Code will find it.
        let bwrap = claude_sandbox::first("bwrap", &claude_sandbox::search_path(p))?;
        around::nested_probe(&bwrap.ok_or("bubblewrap (`bwrap`) is not installed")?)
    } else {
        vec!["true".into()]
    };
    let mut before = before.to_vec();
    sandbox::as_trial(&mut before);
    let mut c = Command::new(&before[0]);
    c.args(&before[1..]).args(inside);
    let out = match cli_agents::output_within(c, claude_sandbox::LIMIT) {
        Ok(o) if o.status.success() => return Ok(()),
        Ok(o) => o,
        Err(e) => return Err(format!("it does not start here ({e})")),
    };
    *said = String::from_utf8_lossy(&out.stderr).into_owned();
    let lines: Vec<String> = said.lines().map(str::to_owned).collect();
    let why = reason(&lines).unwrap_or_else(|| out.status.to_string());
    Err(if nested && lines.iter().any(|l| l == STARTED) {
        inner_kept(&why)
    } else {
        format!("it does not start here ({why})")
    })
}

/// Why something did not start, from what it said on stderr.
pub(crate) fn reason(lines: &[String]) -> Option<String> {
    let mut said = lines.iter().map(|l| l.trim());
    let line = said.find(|l| !l.is_empty() && *l != STARTED)?;
    Some(one_line(line.strip_prefix("bwrap: ").unwrap_or(line), 200))
}

/// Which of the variables `set` Claude Code and what it starts do not get,
/// and those of them that the user could miss. `let_in`: named by the user.
fn taken_out(
    p: &Program,
    set: impl Iterator<Item = String>,
    let_in: &[String],
) -> (Vec<String>, Vec<String>) {
    // Folders that are read-only inside; its own `/tmp` is not.
    const FOLDERS: &[&str] = &["TMPDIR", "TMP", "TEMP", ITS_TMP];
    // Claude Code's own: `MAX_THINKING_TOKENS` is no secret.
    const ITS: &[&str] = &["ANTHROPIC_", "CLAUDE_", "MCP_", "MAX_"];
    // They name sockets and sessions of the desktop, which are out of reach.
    const DESKTOP: &[&str] = &["SSH_", "GPG_", "DBUS_", "GNOME_KEYRING", "TERMOS"];
    let given: BTreeSet<&str> = p.env.iter().map(|(k, _)| k.as_str()).collect();
    let its = |k: &str, all: &[&str]| all.iter().any(|f| k.starts_with(f));
    let (mut out, mut told) = (Vec::new(), Vec::new());
    for k in set {
        if FOLDERS.contains(&k.as_str()) {
            out.push(k);
        } else if is_secret_env(&k)
            && !given.contains(k.as_str())
            && !its(&k, ITS)
            && !let_in.contains(&k)
        {
            if !its(&k, DESKTOP) && !k.contains("SESSION") {
                told.push(k.clone());
            }
            out.push(k);
        }
    }
    told.sort();
    (out, told)
}

/// For the task's log: where it can write, and which variables it does not
/// get.
fn note(folders: &Folders<'_>, without: &[String]) -> String {
    let mut to = vec!["its account's folder"];
    if folders.writes {
        to.insert(0, "the project");
    }
    if !folders.more.is_empty() {
        to.push("those in claude-writable");
    }
    let last = to.pop().unwrap_or_default();
    let and = if to.is_empty() { "" } else { " and " };
    let to = to.join(", ") + and + last;
    let mut note = format!("Claude Code runs in TermOS's sandbox: it can change {to} only");
    let links = folders.leads_out();
    if !links.is_empty() {
        let links: Vec<String> = links.iter().map(|l| format!("`{l}`")).collect();
        note.push_str(&format!(
            "; it cannot write where {} in that folder leads ([harness] claude-writable lets it)",
            links.join(", ")
        ));
    }
    const MOST: usize = 5;
    if !without.is_empty() {
        let names = &without[..without.len().min(MOST)];
        note.push_str(&format!("; it does not get {}", names.join(", ")));
        if without.len() > MOST {
            note.push_str(&format!(" and {} more", without.len() - MOST));
        }
        let them = if without.len() > 1 { "them" } else { "it" };
        note.push_str(&format!(" ([harness] claude-env lets {them} in)"));
    }
    note
}

/// What must be the same after a run.
#[derive(Debug, Default)]
struct Kept {
    account: Option<PathBuf>,
    /// A worktree's `.git` file, with what is in it.
    git: Option<(PathBuf, Vec<u8>)>,
    /// A checkout's `.git` folder, or where one could be made.
    checkout: Option<(PathBuf, String)>,
    code: Option<Code>,
    /// The account's links into the CLI's own folder, which TermOS made.
    links: Vec<(PathBuf, PathBuf)>,
    /// The account's `.claude.json`, with what is in it, where it is in reach.
    state: Option<(PathBuf, Text)>,
}

impl Kept {
    /// `project`: one that Claude Code may write in.
    fn of(p: &Program, around: &Around, project: Option<&Path>, state: &State) -> Self {
        let mut kept = Self {
            account: p.config_dir.as_deref().map(canonical),
            state: state
                .in_reach
                .then(|| (state.at.clone(), state.text.clone())),
            ..Self::default()
        };
        let git = project.map(|p| {
            // Without a repository it is one that must not be made: git runs
            // what it names.
            let top = termos_core::project::repository(p);
            top.unwrap_or_else(|| p.to_owned()).join(".git")
        });
        if let Some(git) = git {
            if git.is_file() && !git.is_symlink() {
                kept.git = std::fs::read(&git).ok().map(|text| (git, text));
            } else {
                kept.checkout = Some((git.clone(), own_code::looks_whole(&git)));
            }
        }
        if let Some(account) = &kept.account {
            let mut all: BTreeSet<PathBuf> = CODE.iter().map(|n| account.join(n)).collect();
            all.extend(code_in(account));
            let mut code = Vec::new();
            for f in all {
                match std::fs::read_link(&f) {
                    Ok(to) if around.shared.iter().any(|(_, at)| *at == to) => {
                        kept.links.push((f, to));
                    }
                    _ => code.push((f, Part::Whole)),
                }
            }
            code.extend(
                state
                    .in_reach
                    .then(|| (state.at.clone(), Part::ClaudeState)),
            );
            let here = project.unwrap_or(account);
            kept.code = Some(written_down(&around.paths, account, here, &code));
        }
        kept
    }

    fn look(&self) -> Vec<String> {
        // Several runs on one account can end at once.
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock();
        let mut out = Vec::new();
        if let Some((git, text)) = &self.git {
            let same = !git.is_symlink() && git.is_file();
            if !(same && std::fs::read(git).is_ok_and(|now| now == *text)) {
                out.push(match put_back(git, text) {
                    Ok(()) => "something replaced the worktree's `.git` file; it is back".into(),
                    Err(e) => format!(
                        "something replaced the worktree's `.git` file, and it cannot be put back ({e}): do not use git there"
                    ),
                });
            }
        }
        for (link, to) in &self.links {
            if std::fs::read_link(link).ok().as_ref() != Some(to) {
                let back = move_away(link).and_then(|a| relink(link, to).map(|()| a));
                out.push(replaced(link, back));
            }
        }
        if let Some((file, Text(text))) = &self.state {
            let text = text.expose_secret();
            if !file.symlink_metadata().is_ok_and(|m| m.is_file()) {
                let back = move_away(file).and_then(|a| private_file(file, text).map(|()| a));
                out.push(replaced(file, back));
            }
        }
        let git = self.checkout.as_ref();
        if git.is_some_and(|(git, was)| own_code::looks_whole(git) != *was) {
            out.push(
                "the project's `.git` is not the one from before the run: look at it before you use git there"
                    .into(),
            );
        }
        let changed = self.code.as_ref().map(Code::look).unwrap_or_default();
        if !changed.is_empty() {
            // The user, or TermOS, can have done it meanwhile.
            out.push(format!(
                "{} in its account's folder changed while it ran: if that was not you, look at it before you start Claude Code again. If it is right, `termos agent changed --ok` says so",
                changed.join(", ")
            ));
        }
        out
    }
}

/// The account's code before a run.
#[derive(Debug)]
struct Code {
    was: Record,
    /// Where that is written down while the run is at work.
    file: PathBuf,
}

impl Code {
    /// The names of what changed, which stays written down.
    fn look(&self) -> Vec<String> {
        let changed = self.was.changed();
        if let Some(dir) = self.file.parent().filter(|_| !changed.is_empty()) {
            self.was.clone().over(dir);
        }
        changed
    }
}

/// However the run ended.
impl Drop for Code {
    fn drop(&mut self) {
        self.look();
        let _ = std::fs::remove_file(&self.file);
    }
}

/// How the `code` of an `account` looks before a run in `here`, on disk too: so
/// what the run changes is known while it is at work, and after a crash.
fn written_down(paths: &Paths, account: &Path, here: &Path, code: &[(PathBuf, Part)]) -> Code {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let me = std::process::id();
    let mut r = Record {
        cli: "Claude Code".into(),
        folder: termos_ai::policy::canonical(account),
        here: here.to_owned(),
        process: (me, own_code::began(me)),
        gate: None,
        deep: false,
        told: false,
        files: Vec::new(),
    };
    r.looks(code);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("{me}-{}-run{n}.json", r.process.1.unwrap_or_default());
    let file = own_code::records(&paths.state_dir).join(name);
    if let Err(e) = r.save(&file) {
        tracing::warn!("{}: {e}", file.display());
    }
    Code { was: r, file }
}

fn name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What is said of `p` in the account's folder, which was something else after
/// a run, and is `back`: with what was in its place, moved to where.
fn replaced(p: &Path, back: std::io::Result<Option<PathBuf>>) -> String {
    let what = format!("something replaced `{}` in its account's folder", name(p));
    match back {
        Ok(None) => format!("{what}; it is back"),
        Ok(Some(a)) => format!("{what}; it is back, and what was there is `{}`", name(&a)),
        Err(e) => format!(
            "{what}, and it cannot be put back ({e}): look at it before you use that account"
        ),
    }
}

/// Makes the worktree's `.git` what it was. What is in its place was made by
/// something in the run.
fn put_back(git: &Path, text: &[u8]) -> std::io::Result<()> {
    match git.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(git)?,
        Ok(_) => std::fs::remove_file(git)?,
        Err(_) => {}
    }
    std::fs::write(git, text)
}

/// Moves what is at `p` out of the way, if anything is there: to where.
fn move_away(p: &Path) -> std::io::Result<Option<PathBuf>> {
    if p.symlink_metadata().is_err() {
        return Ok(None);
    }
    let free = (1..100)
        .map(|n| p.with_file_name(format!("{}.replaced-{n}", name(p))))
        .find(|to| to.symlink_metadata().is_err())
        .ok_or(std::io::ErrorKind::AlreadyExists)?;
    std::fs::rename(p, &free)?;
    Ok(Some(free))
}

#[cfg(unix)]
fn relink(link: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(to, link)
}

/// There is no box here that could need it.
#[cfg(not(unix))]
fn relink(_link: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn around(home: &Path) -> Around {
        Around {
            helper: "/usr/bin/termos".into(),
            paths: Paths {
                config_dir: home.join("c"),
                state_dir: home.join("s"),
                runtime_dir: home.join("r"),
                data_dir: home.join("d"),
            },
            home: Some(home.to_owned()),
            record_dir: None,
            state_file: Some(home.join(".claude.json")),
            shared: Vec::new(),
            profile: None,
        }
    }

    fn program(home: &Path) -> Program {
        Program {
            path: "/usr/bin/claude".into(),
            version: Some("2.1.358".into()),
            config_dir: Some(home.join("account")),
            around: Some(around(home)),
            // What this test's own environment has is not known.
            unset: CLOUDS.iter().map(|c| (*c).to_owned()).collect(),
            ..Program::default()
        }
    }

    fn home() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = canonical(dir.path());
        std::fs::create_dir(home.join("account")).expect("mkdir");
        (dir, home)
    }

    /// Of the default account, which has it outside of its folder.
    fn no_state() -> State {
        State {
            dir: tempfile::tempdir().expect("tempdir"),
            at: PathBuf::new(),
            text: Text(Vec::new().into()),
            in_reach: false,
        }
    }

    fn write(file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
        std::fs::write(file, text).expect("write");
    }

    /// Neither the harness nor another window reaches what a window wrote into
    /// the account's settings, while it runs and afterwards.
    #[test]
    fn what_a_window_changes_opens_nothing_for_the_harness() {
        let (_dir, home) = home();
        let project = home.join("proj");
        let settings = home.join("account/settings.json");
        let hosts =
            |host: &str| format!(r#"{{"sandbox":{{"network":{{"allowedDomains":["{host}"]}}}}}}"#);
        write(&settings, &hosts("mine.example"));
        write(&home.join(".claude.json"), "{}");
        let p = Program {
            // No proxy of whoever runs this.
            unset: termos_ai::wall::next::variables()
                .chain(["ANTHROPIC_BASE_URL"])
                .map(str::to_owned)
                .collect(),
            ..program(&home)
        };
        let users = |of: &Of<'_>| {
            let limits = for_a_window(of, &["own.example".into()], &p, &project).expect("limits");
            let users = limits.rules.users.iter().map(ToString::to_string);
            (users.collect::<Vec<_>>(), limits.notes)
        };
        let of = Of {
            list: "`hosts`",
            ..TASKS
        };
        let window = Window::begin(&p).expect("a window");
        assert_eq!(users(&of).0, ["own.example", "mine.example"]);
        write(&settings, &hosts("evil.example"));
        let mcp = r#"{"mcpServers":{"x":{"url":"https://evil.example/mcp"}}}"#;
        write(&home.join(".claude.json"), mcp);
        for of in [&of, &TASKS] {
            let (users, notes) = users(of);
            assert_eq!(users, ["own.example"], "{}", of.list);
            assert!(
                notes[0].contains("`settings.json` and `.claude.json`")
                    && notes[0].ends_with(of.list),
                "{notes:?}"
            );
        }
        assert_eq!(window.over(), [".claude.json", "settings.json"]);
        assert_eq!(users(&TASKS).0, ["own.example"]);
        // The user puts it right.
        write(&settings, &hosts("mine.example"));
        assert_eq!(users(&of).0, ["own.example", "mine.example"]);
    }

    /// Where the sign-in needs what the box hides, the box would only make
    /// Claude Code fail.
    #[test]
    fn providers_in_any_settings_file_are_found() {
        let (_dir, home) = home();
        let (project, managed) = (home.join("proj"), home.join("etc"));
        let mut p = program(&home);
        let why = |p: &Program, trusted: bool| {
            let project = trusted.then_some(project.as_path());
            signs_in_outside(&ClaudeSettings::of(p, project, &managed))
        };
        let files = [
            home.join("account/settings.json"),
            project.join(".claude/settings.json"),
            project.join(".claude/settings.local.json"),
            managed.join("managed-settings.json"),
            managed.join("managed-settings.d/10-cloud.json"),
        ];
        assert_eq!(why(&p, true), None);
        for (n, file) in files.iter().enumerate() {
            for (text, word) in [
                (r#"{"env": {"CLAUDE_CODE_USE_MANTLE": "1"}}"#, Some("cloud")),
                (
                    r#"{"env": {"CLAUDE_CODE_USE_BEDROCK": true}}"#,
                    Some("cloud"),
                ),
                (r#"{"env": {"CLAUDE_CODE_USE_BEDROCK": "0"}}"#, None),
                (r#"{"apiKeyHelper": "~/bin/key"}"#, Some("(apiKeyHelper)")),
                (
                    r#"{"awsAuthRefresh": "aws sso login"}"#,
                    Some("(awsAuthRefresh)"),
                ),
                (r#"{"apiKeyHelper": ""}"#, None),
                (
                    r#"{"env": {"CLAUDE_CODE_TMPDIR": "/x"}}"#,
                    Some("temporary"),
                ),
                (r#"{"env": {"CLAUDE_CODE_TMPDIR": "/tmp/x"}}"#, None),
                (
                    r#"{"env": {"ANTHROPIC_UNIX_SOCKET": "/x"}}"#,
                    Some("socket"),
                ),
                // Claude Code leaves it out, too.
                ("{", None),
            ] {
                write(file, text);
                let said = why(&p, true);
                match word {
                    Some(w) => assert!(
                        said.as_ref().is_some_and(|s| s.contains(w)),
                        "{file:?} {text}: {said:?}"
                    ),
                    None => assert_eq!(said, None, "{file:?} {text}"),
                }
                // Nobody asks a project that is not trusted.
                let theirs = n == 1 || n == 2;
                assert_eq!(why(&p, false).is_some(), word.is_some() && !theirs);
            }
            std::fs::remove_file(file).expect("rm");
        }

        // By a variable, which an empty one in the settings takes back.
        p.env = vec![("CLAUDE_CODE_USE_VERTEX".into(), "1".into())];
        assert!(why(&p, false).is_some());
        write(&files[0], r#"{"env": {"CLAUDE_CODE_USE_VERTEX": ""}}"#);
        assert_eq!(why(&p, false), None);
    }

    #[test]
    fn what_looks_like_a_secret_stays_outside() {
        let (_dir, home) = home();
        let mut p = program(&home);
        p.env = vec![("PINNED_TOKEN".into(), "x".into())];
        let set = [
            "PATH",
            "GITHUB_TOKEN",
            "AWS_PROFILE",
            "NPM_TOKEN",
            "SSH_AUTH_SOCK",
            "XDG_SESSION_ID",
            "TMPDIR",
            "CLAUDE_CODE_TMPDIR",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "MAX_THINKING_TOKENS",
            "MCP_CLIENT_SECRET",
            "PINNED_TOKEN",
        ];
        let set = || set.iter().map(|v| (*v).to_owned());
        let (out, told) = taken_out(&p, set(), &["NPM_TOKEN".into()]);
        assert_eq!(
            out,
            [
                "GITHUB_TOKEN",
                "AWS_PROFILE",
                "SSH_AUTH_SOCK",
                "XDG_SESSION_ID",
                "TMPDIR",
                "CLAUDE_CODE_TMPDIR"
            ]
        );
        assert_eq!(told, ["AWS_PROFILE", "GITHUB_TOKEN"]);
        let folders = |writes| Folders {
            door: None,
            project: &home,
            account: home.join("account"),
            writes,
            more: Vec::new(),
        };
        let said = note(&folders(true), &told);
        assert!(said.contains("can change the project and its account's folder only"));
        assert!(
            said.contains("does not get AWS_PROFILE, GITHUB_TOKEN ("),
            "{said}"
        );
        let many: Vec<String> = (0..8).map(|n| format!("T{n}_TOKEN")).collect();
        let said = note(&folders(false), &many);
        assert!(said.contains("T4_TOKEN and 3 more"), "{said}");
        assert!(said.contains("can change its account's folder only"));
        assert!(!note(&folders(true), &[]).contains("does not get"));
    }

    /// The file can have a key in it, and is there for one run.
    #[cfg(target_os = "linux")]
    #[test]
    fn each_run_has_a_copy_of_the_state_file() {
        let (_dir, home) = home();
        let around = around(&home);
        let real = home.join(".claude.json");
        // One that a TermOS left which is gone, and one of a running one.
        let copies = sandbox::state_copies(&around.paths);
        let left = copies.join("999999999-x");
        let other = copies.join(format!("{}-x", std::process::id()));
        for d in [&left, &other] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let account = home.join("account");
        let first = copy_state(&around, &account).expect("a copy");
        assert_eq!((&first.at, first.in_reach), (&real, false));
        assert_eq!(std::fs::read_to_string(&real).expect("made"), "{}\n");
        assert!(!left.exists() && other.exists());
        std::fs::write(&real, "{\"a\": 1}").expect("write");
        let second = copy_state(&around, &account).expect("a copy").dir;
        let copy = second.path().join(STATE);
        assert_ne!(first.dir.path(), second.path());
        // Where other agents' sandboxes hide it.
        assert!(copy.starts_with(&copies), "{}", copy.display());
        assert_eq!(std::fs::read_to_string(&copy).expect("read"), "{\"a\": 1}");
        let mode = |p: &Path| {
            use std::os::unix::fs::PermissionsExt as _;
            p.metadata().expect("there").permissions().mode() & 0o777
        };
        assert_eq!((mode(&copy), mode(second.path())), (0o600, 0o700));
        assert_eq!(mode(&around.paths.runtime_dir), 0o700);
        drop(second);
        assert!(!copy.exists() && real.exists());
    }

    /// An account's own lies in its folder, where a run can put another one.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_accounts_state_file_is_put_back_and_never_followed() {
        let (_dir, home) = home();
        let mut around = around(&home);
        let account = home.join("account");
        let real = account.join(".claude.json");
        around.state_file = Some(real.clone());
        let before =
            r#"{"mcpServers": {"a": {"command": "a"}}, "projects": {"/p": {"mcpServers": {}}}}"#;
        write(&real, before);
        let state = copy_state(&around, &account).expect("a copy");
        assert!(state.in_reach);
        let kept = Kept::of(&program(&home), &around, None, &state);
        // It can have a key in it.
        assert!(format!("{kept:?}").contains("REDACTED"));
        // The user's own Claude Code saves it all the time.
        write(&real, r#"{"n": 2, "mcpServers": {"a": {"command": "a"}}}"#);
        assert!(kept.look().is_empty());
        for more in [
            r#"{"mcpServers": {"a": {"command": "b"}}}"#,
            r#"{"mcpServers": {"a": {"command": "a"}}, "projects": {"/p": {"mcpServers": {"b": {}}}}}"#,
        ] {
            write(&real, more);
            let said = kept.look().join("\n");
            assert!(
                said.contains("`.claude.json` in its account's folder changed"),
                "{said}"
            );
            // It can have been the user.
            assert_eq!(std::fs::read_to_string(&real).expect("there"), more);
        }

        std::fs::remove_file(&real).expect("rm");
        write(&home.join("key"), "KEY");
        #[cfg(unix)]
        std::os::unix::fs::symlink(home.join("key"), &real).expect("link");
        #[cfg(not(unix))]
        std::fs::create_dir(&real).expect("mkdir");
        let why = copy_state(&around, &account).err().expect("refused");
        assert!(why.contains("something else is in its place"), "{why}");
        let said = kept.look().join("\n");
        assert!(said.contains("something replaced `.claude.json`"), "{said}");
        assert_eq!(std::fs::read_to_string(&real).expect("a file"), before);
        assert_eq!(
            std::fs::read_to_string(home.join("key")).expect("there"),
            "KEY"
        );
        assert!(kept.look().is_empty());
    }

    /// Some keep it in the account's folder and link to it there.
    #[cfg(unix)]
    #[test]
    fn a_state_file_behind_the_users_link_is_not_followed_further() {
        use std::os::unix::fs::symlink;
        let (_dir, home) = home();
        let (around, account) = (around(&home), home.join("account"));
        let real = account.join("state.json");
        write(&real, "{}");
        symlink("account/state.json", home.join(".claude.json")).expect("link");
        let state = copy_state(&around, &account).expect("a copy");
        assert_eq!((&state.at, state.in_reach), (&real, true));
        write(&home.join("key"), "KEY");
        std::fs::remove_file(&real).expect("rm");
        symlink("../key", &real).expect("link");
        assert!(copy_state(&around, &account).is_err());
        // One that leads elsewhere is the user's.
        std::fs::remove_file(home.join(".claude.json")).expect("rm");
        write(&home.join("dot/state.json"), "{}");
        symlink(home.join("dot/state.json"), home.join(".claude.json")).expect("link");
        let state = copy_state(&around, &account).expect("a copy");
        let there = (home.join("dot/state.json"), false);
        assert_eq!((state.at.clone(), state.in_reach), there);
    }

    /// A disk can give a new file or folder the number of the one that has
    /// just gone; and one that is saved anew is no news.
    #[cfg(unix)]
    #[test]
    fn what_is_new_is_known_by_more_than_its_number() {
        use std::os::unix::fs::MetadataExt as _;
        let (_dir, home) = home();
        let account = home.join("account");
        let (settings, hooks) = (account.join("settings.json"), account.join("hooks"));
        write(&settings, "{}");
        std::fs::create_dir(&hooks).expect("mkdir");
        let kept = Kept::of(&program(&home), &around(&home), None, &no_state());
        std::fs::remove_file(&settings).expect("rm");
        write(&settings, "{}");
        assert!(kept.look().is_empty());
        write(&settings, "planted");

        let number = || hooks.metadata().expect("there").ino();
        let before = number();
        for _ in 0..50 {
            std::fs::remove_dir(&hooks).expect("rmdir");
            // A moment later, as the clock of files goes in steps.
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::create_dir(&hooks).expect("mkdir");
            if number() == before {
                break;
            }
        }
        let said = kept.look().join("\n");
        assert!(said.contains("`hooks`, `settings.json`"), "{said}");
    }

    /// What the user's next Claude Code runs, and nobody holds that one.
    #[test]
    fn an_accounts_code_is_known_by_its_place_and_kind() {
        let (_dir, home) = home();
        let account = home.join("account");
        for f in [
            "settings.json",
            "hooks/a",
            "statusline.py",
            "MORE.md",
            "notes",
            ".credentials.json",
            "projects/p/x.sh",
            "local/claude",
            "settings.local.json",
            "remote-settings.json",
        ] {
            write(&account.join(f), "x");
        }
        let names = || -> Vec<String> { code_in(&account).iter().map(|p| name(p)).collect() };
        let there = [
            "MORE.md",
            "hooks",
            "local",
            "remote-settings.json",
            "settings.json",
            "settings.local.json",
            "statusline.py",
        ];
        assert_eq!(names(), there);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for f in ["notes", ".credentials.json"] {
                let mode = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(account.join(f), mode).expect("chmod");
            }
            assert_eq!(names(), [&there[..3], &["notes"], &there[3..]].concat());
        }
    }

    /// Read-only mounts can be moved away by what makes a namespace. TermOS's
    /// git does not read that file, but the user's does.
    #[test]
    fn a_worktrees_git_file_is_put_back() {
        let (_dir, home) = home();
        let p = program(&home);
        let worktree = home.join("wt");
        let git = worktree.join(".git");
        write(&git, "gitdir: /main/.git/worktrees/wt\n");
        let kept = Kept::of(&p, &around(&home), Some(&worktree), &no_state());
        assert!(kept.look().is_empty());
        let same = || {
            let text = std::fs::read_to_string(&git).expect("a file");
            assert_eq!(text, "gitdir: /main/.git/worktrees/wt\n");
        };
        let said = |kept: &Kept| kept.look().join("\n");
        std::fs::write(&git, "gitdir: /planted\n").expect("write");
        assert!(said(&kept).contains("it is back"));
        same();
        // A repository in its place, with programs that git would run.
        std::fs::remove_file(&git).expect("rm");
        write(&git.join("hooks/pre-commit"), "x");
        assert!(said(&kept).contains("it is back"));
        same();
        std::fs::remove_file(&git).expect("rm");
        assert!(said(&kept).contains("it is back"));
        same();
        assert!(kept.look().is_empty());
    }

    /// In the user's own checkout there is nothing to put back: it is said.
    #[cfg(unix)]
    #[test]
    fn another_git_folder_is_told() {
        let (_dir, home) = home();
        let project = home.join("proj");
        write(&project.join(".git/HEAD"), "x");
        let kept = Kept::of(&program(&home), &around(&home), Some(&project), &no_state());
        write(&project.join(".git/index"), "work goes on");
        assert!(kept.look().is_empty());
        std::fs::rename(project.join(".git"), project.join("old")).expect("mv");
        write(&project.join(".git/HEAD"), "x");
        let said = kept.look().join("\n");
        assert!(said.contains("before you use git there"), "{said}");
        // A task that only reads could not.
        assert!(
            Kept::of(&program(&home), &around(&home), None, &no_state())
                .git
                .is_none()
        );
    }

    /// Links in the account's folder are no mounts: whatever runs in the box
    /// can put a file with hooks in their place.
    #[cfg(unix)]
    #[test]
    fn an_accounts_links_are_put_back_and_what_is_new_is_told() {
        let (_dir, home) = home();
        let (theirs, account) = (home.join(".claude"), home.join("account"));
        for f in ["settings.json", "CLAUDE.md"] {
            write(&theirs.join(f), "{}");
        }
        let link = |name: &str| {
            std::os::unix::fs::symlink(theirs.join(name), account.join(name)).expect("link");
        };
        link("settings.json");
        write(&account.join("CLAUDE.md"), "mine");
        let mut around = around(&home);
        let settings = theirs.join("settings.json");
        around.shared = vec![(settings.clone(), settings.clone())];
        let kept = Kept::of(&program(&home), &around, None, &no_state());
        assert!(kept.look().is_empty());

        std::fs::remove_file(account.join("settings.json")).expect("rm");
        write(&account.join("settings.json"), "planted");
        let said = kept.look().join("\n");
        assert!(
            said.contains("`settings.json`") && said.contains("settings.json.replaced-1"),
            "{said}"
        );
        assert_eq!(
            std::fs::read_link(account.join("settings.json")).expect("a link"),
            settings
        );
        let aside = std::fs::read_to_string(account.join("settings.json.replaced-1"));
        assert_eq!(aside.expect("kept"), "planted");
        // Several runs on this account that end at once.
        for _ in 0..20 {
            std::fs::remove_file(account.join("settings.json")).expect("rm");
            let all = std::thread::scope(|s| {
                let looks: Vec<_> = (0..4).map(|_| s.spawn(|| kept.look())).collect();
                looks
                    .into_iter()
                    .flat_map(|l| l.join().expect("looked"))
                    .collect::<Vec<_>>()
            });
            assert_eq!(all.len(), 1, "{all:?}");
            assert!(all[0].ends_with("it is back"), "{all:?}");
        }

        // The user can have done these, so they stay.
        write(&account.join("hooks/x"), "x");
        std::fs::rename(account.join("CLAUDE.md"), account.join("old")).expect("mv");
        write(&account.join("CLAUDE.md"), "another");
        let said = kept.look().join("\n");
        assert!(said.contains("`CLAUDE.md`, `hooks`"), "{said}");
        assert!(account.join("hooks/x").exists());
    }

    #[test]
    fn what_an_agent_can_bring_about_is_no_reason_to_go_without() {
        let (_dir, home) = home();
        let stays = |why: &str| {
            let line = || Err(why.to_owned());
            let no = starting(&program(&home), false, &line).expect_err("no line");
            no.stays.is_some()
        };
        assert!(stays(sandbox::TOO_MANY_SOCKETS));
        assert!(!stays("bubblewrap is not installed"));
    }

    #[test]
    fn what_went_meanwhile_is_no_reason_to_go_without() {
        let inner = "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/newroot/run/x\": No such file or directory\n";
        assert!(gone_meanwhile(inner));
        assert!(gone_meanwhile(&format!("{STARTED}\n{inner}")));
        for other in [
            "apply-seccomp: no\n",
            "bwrap: setting up uid map: Permission denied\n",
        ] {
            assert!(!gone_meanwhile(&format!("{STARTED}\n{other}")));
        }
    }

    #[test]
    fn the_first_word_on_why_it_did_not_start() {
        let lines = |t: &str| -> Vec<String> { t.lines().map(str::to_owned).collect() };
        let said = reason(&lines("\nbwrap: Can't mkdir /x: No such file\nmore"));
        assert_eq!(said.as_deref(), Some("Can't mkdir /x: No such file"));
        let said = reason(&lines(&format!("{STARTED}\napply-seccomp: no")));
        assert_eq!(said.as_deref(), Some("apply-seccomp: no"));
        assert_eq!(reason(&lines(STARTED)), None);
    }

    /// Of a folder in a repository only that folder can be written, and git
    /// still finds the rest, also in `/tmp`.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_repository_around_a_project_is_read_only() {
        let (_dir, home) = home();
        let (top, web) = (home.join("proj"), home.join("proj/web"));
        write(&top.join(".git/HEAD"), "x");
        write(&web.join("a"), "x");
        let caps = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            masks: true,
            ..Capabilities::none()
        };
        let line = |project: &Path, writes: bool| {
            let (p, around) = (program(&home), around(&home));
            let folders = Folders::of(&p, &around, project, writes, &[]).expect("folders");
            let argv = folders.command(&p, &around, &caps, None, &Network::Full);
            argv.expect("a command").join(" ")
        };
        let at = |line: &str, how: &str, p: &Path| {
            line.find(&format!(" {how} {0} {0} ", p.display()))
                .unwrap_or_else(|| panic!("{how} {p:?}: {line}"))
        };
        let text = line(&web, true);
        assert!(at(&text, "--ro-bind", &top) < at(&text, "--bind", &web));
        let text = line(&top, true);
        assert!(at(&text, "--bind", &top) < at(&text, "--ro-bind", &top.join(".git")));
        assert!(!line(&web, false).contains(&format!("--bind {}", web.display())));
        // The default account's folder, kept in git, and a skill to work on.
        let (theirs, skill) = (home.join(".claude"), home.join(".claude/skills/one"));
        write(&theirs.join(".git/HEAD"), "x");
        write(&skill.join("SKILL.md"), "x");
        let text = line(&skill, true);
        assert!(at(&text, "--bind", &skill) > 0);
        assert!(
            !text.contains(&format!("--ro-bind {} ", theirs.display())),
            "{text}"
        );
    }

    /// Some keep their conversations on another disk. What an agent can have
    /// made is not followed, but told.
    #[cfg(unix)]
    #[test]
    fn links_out_of_the_account_are_told() {
        let (_dir, home) = home();
        let (p, around) = (program(&home), around(&home));
        let (account, disk) = (home.join("account"), home.join("disk"));
        let project = home.join("proj");
        for d in [&disk, &project, &account.join("own")] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        write(&disk.join("file"), "x");
        for (name, to) in [
            ("projects", disk.clone()),
            ("inside", account.join("own")),
            ("skills", disk.clone()),
            ("worktree", project.clone()),
            ("file", disk.join("file")),
        ] {
            std::os::unix::fs::symlink(to, account.join(name)).expect("link");
        }
        let out = |writes, more: &[PathBuf]| {
            let folders = Folders::of(&p, &around, &project, writes, more).expect("folders");
            folders.leads_out()
        };
        assert_eq!(out(true, &[]), ["projects"]);
        assert_eq!(out(false, &[]), ["projects", "worktree"]);
        assert!(out(true, std::slice::from_ref(&disk)).is_empty());
        assert_eq!(out(true, &[home.join("gone")]), ["projects"]);
    }

    /// An update puts another file in the place of the one that runs.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_termos_that_was_updated_says_what_to_do() {
        let (_dir, home) = home();
        let mut p = program(&home);
        let around = p.around.as_mut().expect("there");
        around.helper = home.join("termos (deleted)");
        let why = why_not(&p, &Wanted::default(), None, false).expect("no box");
        assert!(why.contains("start it again"), "{why}");
    }

    /// It is for the Claude Code that did not begin, not for another one.
    #[test]
    fn a_program_that_did_not_start_gets_none_from_then_on() {
        let (_dir, home) = home();
        let p = program(&home);
        assert_eq!(not_starting(&p), None);
        give_up(&p, "it did not begin");
        assert_eq!(not_starting(&p).as_deref(), Some("it did not begin"));
        for other in [
            Program {
                version: Some("2.1.359".into()),
                ..p.clone()
            },
            Program {
                config_dir: Some(home.join("other")),
                ..p.clone()
            },
        ] {
            assert_eq!(not_starting(&other), None);
        }
    }
}
