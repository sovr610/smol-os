// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos undo` and what it lives on (D-141): the files of a project are
//! kept when an agent's turn begins and when it ends, and a turn, or one of
//! its files, is taken back from there.
//!
//! The agent CLIs' hooks come through [`note`] (`termos agent event`), and
//! TermOS's own agent through [`hook`]. Both wait for it: a turn that began
//! before its files were kept could not be taken back. So it has a time
//! limit, and a folder too large for it goes without: the window, the list
//! and the server's log say so.
//!
//! Nobody waits for the cleaning ([`clean_soon`]): it is a program of its own.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde_json::{Value, json};
use termos_core::config::Config;
use termos_core::paths::Paths;
use termos_core::transport::{ConnectError, control_call};
use termos_core::turns::{Moment, Turn as Told, TurnHook};
use termos_devkit::accounts::Accounts;
use termos_devkit::checkout::{Checkout as _, Own};
use termos_devkit::snapshots::{Limits, Shots};
use termos_devkit::talks;
use termos_devkit::turns::{
    self, Act, Agents, AskAgents, Closed, Failed, Keep, Plan, Turn, Turns, Who,
};
use termos_devkit::turns_app::Titles;
use termos_devkit::worktrees::WorktreeError;

use crate::coding_agents::{env, home};
use crate::worktree_cmd::confirm;

/// Codex ends a hook after three seconds, and what it began is then lost.
const HOOK_TIME: Duration = Duration::from_millis(2300);
/// A person waits for the turn of TermOS's own agent to begin.
const OWN_TIME: Duration = Duration::from_secs(5);
/// The longest a server is asked about its agents.
const ASK_TIME: Duration = Duration::from_secs(2);

#[derive(Debug, clap::Args)]
pub(crate) struct UndoArgs {
    /// The turn: its number in the list (1 is the last), or its id.
    #[arg(default_value = "1")]
    turn: String,
    /// Only this file of it (can be given more than once).
    #[arg(long = "file", value_name = "PATH")]
    files: Vec<String>,
    /// The project (default: the folder you are in).
    #[arg(long, value_name = "DIR")]
    folder: Option<PathBuf>,
    /// List the turns kept here.
    #[arg(long)]
    list: bool,
    /// The list as JSON.
    #[arg(long, requires = "list")]
    json: bool,
    /// Also files that changed since; they are as before the turn then.
    #[arg(long)]
    changed_since: bool,
    /// Do not ask.
    #[arg(long, short)]
    yes: bool,
    /// Forget every turn kept for this repository, and free their space.
    #[arg(long, conflicts_with_all = ["list", "files", "changed_since"])]
    forget_all: bool,
    /// Remove what is older than so many days, of every repository. TermOS
    /// does it by itself.
    #[arg(long, hide = true, value_name = "DAYS")]
    clean: Option<u16>,
}

/// Where an agent runs, and what its server says.
pub(crate) struct Here {
    /// Whether turns are kept at all (`[agents] undo`).
    pub undo: bool,
    /// The server's socket.
    pub server: String,
    pub ask: AskAgents,
}

/// Keeps the files of a turn's folder at `moment`. Not in a git repository:
/// nothing to do. With undo off, only a turn that has begun is ended.
pub(crate) fn note(
    state_dir: &Path,
    told: &Told,
    moment: Moment,
    here: &Here,
    until: Instant,
) -> anyhow::Result<()> {
    let begins = matches!(moment, Moment::Begins | Moment::GoesOn);
    if begins && !here.undo {
        return Ok(());
    }
    let own = match Own::find_until(&told.folder, Some(until)) {
        Ok(o) => o,
        Err(WorktreeError::NotARepo(_)) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let turns = Turns::open(state_dir, &own)?.asking(Arc::clone(&here.ask));
    let limits = Limits {
        time: Some(until.saturating_duration_since(Instant::now())),
        ..Limits::default()
    };
    let conversation = told.conversation.as_deref();
    if begins {
        let who = Who {
            who: told.who.clone(),
            account: told.account.clone(),
            conversation: told.conversation.clone(),
            turn: told.turn.clone(),
            pane: told.pane,
            server: Some(here.server.clone()),
            folder: told.folder.clone(),
        };
        if moment == Moment::GoesOn {
            turns.go_on(&who, &limits)?;
        } else {
            turns.begin(&who, &limits)?;
        }
    } else if moment == Moment::Ends && here.undo {
        turns.end(conversation, &limits)?;
    } else {
        turns.leave(conversation, &limits)?;
    }
    Ok(())
}

/// Gets a folder ready before the first prompt: the first look at a large
/// one takes longest.
pub(crate) fn warm_up(state_dir: &Path, folder: &Path, until: Instant) -> anyhow::Result<()> {
    if let Ok(own) = Own::find_until(folder, Some(until)) {
        Shots::open(state_dir, &own)?.warm_up(&Limits {
            time: Some(until.saturating_duration_since(Instant::now())),
            ..Limits::default()
        })?;
    }
    Ok(())
}

pub(crate) fn hook_time() -> Duration {
    HOOK_TIME
}

fn keep(days: u16) -> Keep {
    Keep {
        days: u32::from(days),
        ..Keep::default()
    }
}

/// Removes what is too old, of every repository, when the last time is an hour
/// ago: a program of its own does it, and nobody waits for that one.
pub(crate) fn clean_soon(state_dir: &Path, days: u16) {
    if !turns::is_cleaning_due(state_dir) {
        return;
    }
    let started = std::env::current_exe().and_then(|exe| {
        let mut c = std::process::Command::new(exe);
        c.args(["undo", "--clean", &days.to_string()])
            .current_dir(state_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A CLI that ends its hook's group does not end it, nor does a
        // window that is closed.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        crate::spawn_daemon(&mut c)
    });
    match started {
        // Whoever goes on running sees to it that nothing is left of it.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => tracing::warn!("old turns are not removed: {e}"),
    }
}

/// What a server says of the agents in it.
pub(crate) fn agents_in(answer: &Value) -> Agents {
    let Some(started) = answer.get("started").and_then(Value::as_i64) else {
        return Agents::Unknown;
    };
    let panes: BTreeMap<u64, i64> = answer["panes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["pane"].as_u64()?, p["since"].as_i64()?)))
        .collect();
    Agents::Run { started, panes }
}

/// Asks the server at a socket which agents run in it.
pub(crate) fn ask_servers() -> AskAgents {
    Arc::new(|socket| {
        let Ok(rt) = crate::runtime() else {
            return Agents::Unknown;
        };
        let asked = async {
            let call = control_call(Path::new(socket), "agent.running", None);
            tokio::time::timeout(ASK_TIME, call).await
        };
        match rt.block_on(asked) {
            Ok(Ok(answer)) => agents_in(&answer),
            Ok(Err(ConnectError::NoServer(_))) => Agents::Gone,
            _ => Agents::Unknown,
        }
    })
}

/// `[agents] undo` and `undo-days` of the moment: a window of TermOS's own
/// agent can be open for days.
struct Settings {
    file: PathBuf,
    /// Those that count while the file cannot be read.
    last: Mutex<(bool, u16)>,
}

impl Settings {
    fn new(file: PathBuf, config: &Config) -> Self {
        let last = Mutex::new(Self::of(config));
        Self { file, last }
    }

    fn of(c: &Config) -> (bool, u16) {
        (c.agents.undo && c.agents.undo_days > 0, c.agents.undo_days)
    }

    fn now(&self) -> (bool, u16) {
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(c) = Config::load(&self.file) {
            *last = Self::of(&c);
        }
        *last
    }
}

/// For TermOS's own agent, which has no hooks.
pub(crate) fn hook(
    state_dir: PathBuf,
    config_path: PathBuf,
    config: &Config,
    socket: &Path,
) -> TurnHook {
    let settings = Settings::new(config_path, config);
    let server = socket.display().to_string();
    Arc::new(move |told, moment| {
        let (undo, days) = settings.now();
        let here = Here {
            undo,
            server: server.clone(),
            ask: ask_servers(),
        };
        if let Err(e) = note(&state_dir, told, moment, &here, Instant::now() + OWN_TIME) {
            tracing::warn!("this turn's files were not kept: {e:#}");
        }
        if matches!(moment, Moment::Ends | Moment::Closes) {
            clean_soon(&state_dir, days);
        }
    })
}

/// What the conversations are about, from the CLIs' logs; `None` when the
/// user does not let TermOS read them.
pub(crate) fn titles(paths: &Paths, config: &Config) -> Option<Titles> {
    if !config.center.cli_usage {
        return None;
    }
    let data = paths.data_dir.clone();
    let days = i64::from(config.agents.undo_days);
    Some(Arc::new(move |wanted: &BTreeSet<String>| {
        let now = jiff::Timestamp::now().as_second();
        let accounts = Accounts::load(&data).ok();
        let homes = talks::homes(accounts.as_ref(), &env, home().as_deref());
        // A conversation of last month can go on today.
        let found = talks::list(&homes, now - (days + 1) * 86_400, now + 86_400);
        found
            .talks
            .into_iter()
            .filter(|t| wanted.contains(&t.id) && !t.title.is_empty())
            .map(|t| (t.id, t.title))
            .collect::<HashMap<String, String>>()
    }))
}

/// `Dec 26 14:32`.
fn at(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).map_or_else(
        |_| String::new(),
        |t| {
            t.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%b %d %H:%M")
                .to_string()
        },
    )
}

/// A name from the repository, for a terminal: nothing in it acts there.
fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\'' | '"' => out.push(c),
            _ => out.extend(c.escape_debug()),
        }
    }
    out
}

fn state(t: &Turn) -> &'static str {
    match t.closed {
        Closed::Open => "works",
        Closed::Ended => "ended",
        Closed::NextPrompt => "ended without a word",
    }
}

fn print_list(turns: &[Turn], failed: Option<&Failed>, own: &Own, days: u16) {
    if let Some(f) = failed {
        println!("{}", shown(&f.to_string()));
        println!();
    }
    if turns.is_empty() {
        println!(
            "No turn kept for {}. The files are kept when an agent in a TermOS window gets a prompt there and when it is done.",
            own.path().display()
        );
        return;
    }
    for (i, t) in turns.iter().enumerate() {
        let who = if t.undoes.is_some() { "undo" } else { &t.who };
        let n = t.files.len() + t.more;
        println!(
            "{:>3}  {}  {:<8} {n} file{}{}",
            i + 1,
            at(t.before.at),
            who,
            if n == 1 { "" } else { "s" },
            match t.closed {
                Closed::Open => "  (works)",
                _ => "",
            }
        );
        for f in t.files.iter().take(5) {
            println!("       {}", shown(&f.path));
        }
        if n > 5 {
            println!("       … and {} more", n - 5);
        }
    }
    println!();
    println!("Kept for {days} days. `termos undo N` takes one back, after asking.");
}

/// What taking it back does, for the question.
fn print_plan(plan: &Plan, anyway: bool) {
    for f in &plan.steps {
        let path = shown(&f.path);
        match &f.act {
            Act::Already => {}
            Act::Write if f.now.is_none() => println!("  {path}: is brought back"),
            Act::Write => println!("  {path}: as it was before"),
            Act::Delete => println!("  {path}: is deleted, the turn made it"),
            Act::Merge(_) => {
                println!("  {path}: without this turn's lines, those changed since stay");
            }
            Act::Keep(_) if anyway && plan.changed_since().any(|p| p == f.path) => {
                if f.before.is_some() {
                    println!("  {path}: as it was before, though it changed since");
                } else {
                    println!("  {path}: is deleted, though it changed since");
                }
            }
            // It can name another file.
            Act::Keep(why) => println!("  {path}: stays ({})", shown(&why.to_string())),
        }
    }
}

pub(crate) fn undo_command(
    args: &UndoArgs,
    paths: &Paths,
    config: &Config,
) -> anyhow::Result<ExitCode> {
    if let Some(days) = args.clean {
        // Nobody reads what this program prints.
        let _ = termos_core::log::init_file_logging(&paths.log_dir(), "undo");
        turns::clean_all(&paths.state_dir, &keep(days));
        return Ok(ExitCode::SUCCESS);
    }
    let dir = match &args.folder {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let own = Own::find(&dir)?;
    let turns = Turns::open(&paths.state_dir, &own)?.asking(ask_servers());
    if args.forget_all {
        if !args.yes
            && !confirm(&format!(
                "Forget every turn kept for {}? None can be taken back then.",
                own.path().display()
            ))?
        {
            return Ok(ExitCode::FAILURE);
        }
        turns.forget_all()?;
        println!("termos: forgotten");
        return Ok(ExitCode::SUCCESS);
    }
    if let Err(e) = turns.end_abandoned() {
        // Then it still looks as if they worked.
        tracing::debug!("turns whose agents are gone: {e}");
    }
    let days = config.agents.undo_days;
    let list = turns.list_of(days);
    if args.list {
        if args.json {
            let all: Vec<_> = list
                .iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "who": t.who,
                        "account": t.account,
                        "began": t.before.at,
                        "ended": t.after.as_ref().map(|a| a.at),
                        "state": state(t),
                        "undoes": t.undoes,
                        "files": t.files.iter().map(|f| &f.path).collect::<Vec<_>>(),
                        "more": t.more,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&all)?);
        } else {
            print_list(&list, turns.failed(days).as_ref(), &own, days);
        }
        return Ok(ExitCode::SUCCESS);
    }
    let turn = match args.turn.parse::<usize>() {
        Ok(n) if n > 0 && n <= 9999 => list.get(n - 1),
        _ => list.iter().find(|t| t.id == args.turn),
    };
    let Some(turn) = turn else {
        if list.is_empty() {
            print_list(&list, turns.failed(days).as_ref(), &own, days);
            return Ok(ExitCode::FAILURE);
        }
        bail!("no turn {} here: `termos undo --list`", args.turn);
    };
    let only = files_of(&args.files, &dir, &own, turn)?;
    let plan = turns.plan(turn, only.as_deref())?;
    // Of a very large turn, only the plan has every file.
    for (name, path) in args.files.iter().zip(only.iter().flatten()) {
        if !plan.steps.iter().any(|s| s.path == *path) {
            bail!("that turn did not change {}", shown(name));
        }
    }
    let since: BTreeSet<String> = plan.changed_since().map(str::to_owned).collect();
    let anyway = if args.changed_since {
        since.clone()
    } else {
        BTreeSet::new()
    };
    let who = if turn.undoes.is_some() {
        "the undo".to_owned()
    } else {
        format!("{}'s turn", turn.who)
    };
    println!(
        "{who} of {} in {}:",
        at(turn.before.at),
        own.path().display()
    );
    print_plan(&plan, args.changed_since);
    if plan.acts().count() + anyway.len() == 0 {
        println!("termos: nothing to take back");
        if !since.is_empty() {
            println!("        (`--changed-since` also takes back files that changed since)");
        }
        return Ok(ExitCode::FAILURE);
    }
    if let Some(t) = list.iter().find(|t| t.closed == Closed::Open) {
        println!(
            "{} is working here now, and may write these files again.",
            t.who
        );
    }
    if turn
        .after
        .as_ref()
        .is_some_and(|a| a.head != turn.before.head)
    {
        println!("The commits made in it stay; only the files change.");
    }
    if !args.yes && !confirm("Take it back? What is there now is kept too.")? {
        println!("termos: nothing changed");
        return Ok(ExitCode::FAILURE);
    }
    let done = turns.undo(&plan, &anyway)?;
    println!(
        "termos: took back {} file{}{}. `termos undo` again undoes that.",
        done.done.len(),
        if done.done.len() == 1 { "" } else { "s" },
        match done.kept.len() {
            0 => String::new(),
            n => format!(", {n} stayed"),
        }
    );
    for (path, why) in &done.kept {
        let why = shown(&why.to_string());
        println!("        {}: stayed ({why})", shown(path));
    }
    Ok(ExitCode::SUCCESS)
}

/// The files `named` on the command line, as a turn has them: by their paths
/// in the checkout. A name is relative to where the user is, a full path, or
/// as the list has it.
fn files_of(
    named: &[String],
    dir: &Path,
    own: &Own,
    turn: &Turn,
) -> anyhow::Result<Option<Vec<String>>> {
    if named.is_empty() {
        return Ok(None);
    }
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    let (here, top) = (real(dir), real(own.path()));
    let outside = |n: &str| format!("{} is not in {}", shown(n), own.path().display());
    let mut out = Vec::new();
    for n in named {
        // By its words: the file may be gone, and its folder too.
        let mut path = PathBuf::new();
        for part in here.join(n).components() {
            match part {
                Component::ParentDir => {
                    path.pop();
                }
                Component::CurDir => {}
                other => path.push(other),
            }
        }
        let inside = path
            .strip_prefix(&top)
            // Named through a link to the checkout, or as the user knows it.
            .or_else(|_| path.strip_prefix(own.path()))
            .map(Path::to_owned)
            .ok()
            .or_else(|| {
                let (folder, name) = (path.parent()?, path.file_name()?);
                let folder = std::fs::canonicalize(folder).ok()?;
                Some(folder.strip_prefix(&top).ok()?.join(name))
            })
            .with_context(|| outside(n))?;
        let words: Vec<_> = inside.iter().map(|p| p.to_string_lossy()).collect();
        if words.is_empty() {
            bail!("{} is the whole project: leave out --file", shown(n));
        }
        let path = words.join("/");
        let has = |p: &str| turn.files.iter().any(|f| f.path == p);
        out.push(if !has(&path) && has(n) {
            n.clone()
        } else {
            path
        });
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An open window of TermOS's own agent follows them.
    #[test]
    fn the_settings_are_those_of_the_moment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        let set = |text: &str| std::fs::write(&file, text).expect("write");
        let s = Settings::new(file.clone(), &Config::default());
        assert_eq!(s.now(), (true, 7));
        set("[agents]\nundo-days = 30\n");
        assert_eq!(s.now(), (true, 30));
        // While it is being edited, a turn of three weeks ago stays.
        set("[agents\nundo-days = 30\n");
        assert_eq!(s.now(), (true, 30));
        set("[agents]\nundo = false\nundo-days = 30\n");
        assert_eq!(s.now(), (false, 30));
        set("[agents]\nundo-days = 0\n");
        assert_eq!(s.now(), (false, 0));
    }

    #[test]
    fn a_server_says_which_agents_run() {
        let answer = json!({ "started": 5, "panes": [{ "pane": 3, "since": 7 }, { "pane": 4 }] });
        let panes = BTreeMap::from([(3, 7)]);
        assert_eq!(agents_in(&answer), Agents::Run { started: 5, panes });
        assert_eq!(agents_in(&json!({})), Agents::Unknown);
        // Nobody listens there.
        let dir = tempfile::tempdir().expect("tempdir");
        let ask = ask_servers();
        let socket = Paths {
            runtime_dir: dir.path().to_owned(),
            ..Paths::detect()
        }
        .socket_path("nobody");
        // Asked as TermOS's own agent does it, on a thread of its runtime.
        let asked = move || ask(&socket.display().to_string());
        let rt = crate::runtime().expect("a runtime");
        let said = rt.block_on(async { tokio::task::spawn_blocking(asked).await });
        assert_eq!(said.expect("answered"), Agents::Gone);
    }
}
