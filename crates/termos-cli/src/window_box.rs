// SPDX-License-Identifier: GPL-3.0-or-later
//! An agent CLI's window in the sandbox (`sandbox = true`): what is around it
//! besides [`termos_ai::external`] (D-166).
//!
//! - **Its gate:** the session's socket is hidden in there, as whoever reaches
//!   it can start programs outside. This process asks the server for an
//!   endpoint of the window's own and holds it for as long as the CLI runs;
//!   `$TERMOS` names that one inside.
//! - **What runs later** ([`own_code`]) is read-only, and compared when the
//!   window has ended. Closing a pane kills this process, so the server looks
//!   ([`ended`]), or the next one when that was killed, too.
//! - **What others at work keep** in the CLI's folder is out of sight: scripts
//!   and programs that one outside runs, and the sockets it listens on.
//!
//! Linux and macOS have a sandbox for a whole CLI that these belong to. On
//! macOS it is not for Claude Code and Codex ([`holds_itself`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde_json::{Value, json};
use termos_ai::external::Preset;
use termos_ai::policy::{Confinement, canonical, expand_home};
use termos_ai::sandbox::{self, Capabilities, Network, around};
use termos_core::config::agents::{AgentNetwork, SandboxMode};
use termos_core::paths::{Paths, ensure_private_dir};
use termos_core::transport::{ConnectError, Control};
use termos_core::wire::codes;
use termos_devkit::cli_agents::Tool;
use termos_harness::own_code::{self, Record, began};

/// How long the server may take to open a gate.
const ANSWER: Duration = Duration::from_secs(5);

/// A server from before gates.
const OLD_SERVER: &str = "The running TermOS is older than this one: it hears nothing from this window until you restart it (termos kill-server).";

/// Said where the window only shows what runs elsewhere already.
pub(crate) const RUNS_OUTSIDE: &str =
    "This background session runs outside TermOS's sandbox, and so does its window.";

/// Whether these arguments of `program` show a session that runs outside: the
/// background server, which began before, has it. In the sandbox its socket is
/// out of reach, and holding the window would hold nothing. (The word alone is
/// a first message.)
pub(crate) fn shows_what_runs_outside(program: &str, args: &[String]) -> bool {
    program == Tool::Claude.name() && matches!(args, [a, _id, ..] if a == "attach")
}

/// Whether there is a sandbox around `preset`'s window here that these belong
/// to.
fn is_boxed(preset: &Preset, caps: &Capabilities) -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
        && preset.sandbox
        && caps.confinement(SandboxMode::Auto) != Confinement::None
}

/// The window that is about to start.
pub(crate) struct Window<'a> {
    pub(crate) preset: &'a Preset,
    pub(crate) caps: &'a Capabilities,
    pub(crate) paths: &'a Paths,
    pub(crate) home: Option<&'a Path>,
    /// Where it starts.
    pub(crate) here: &'a Path,
    /// The CLI, if TermOS knows it.
    pub(crate) tool: Option<Tool>,
    /// The folder of its settings.
    pub(crate) folder: Option<PathBuf>,
    /// Claude Code's `.claude.json`.
    pub(crate) state: Option<PathBuf>,
    /// The account, as its hooks name it.
    pub(crate) account: Option<String>,
}

/// What is around the window, for as long as this is kept.
#[derive(Default)]
pub(crate) struct Around {
    /// Read-only in it: the CLI's, and TermOS's own.
    kept: Vec<PathBuf>,
    kept_of_termos: Vec<PathBuf>,
    /// Out of its sight, whatever the config lets it write.
    pub(crate) hidden: Vec<PathBuf>,
    way: Way,
    /// `$TERMOS` in it.
    inside: Option<String>,
    record: Option<(PathBuf, Record)>,
    held: Option<Held>,
}

/// How TermOS hears of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Way {
    /// Through its gate.
    Gate,
    /// Not at all: the server knows no gates.
    OldServer,
    /// This is no pane of a TermOS that runs.
    #[default]
    NoServer,
}

/// The connection to the server that keeps the gate open.
struct Held {
    socket: PathBuf,
    _control: Control,
    /// The connection's, so it goes after that.
    _runtime: tokio::runtime::Runtime,
}

impl Around {
    /// Prepares the sandbox of `w`; nothing where there is none.
    pub(crate) fn of(w: &Window<'_>) -> Self {
        let mut out = Self::default();
        if !is_boxed(w.preset, w.caps) {
            return out;
        }
        let server = crate::inside_termos();
        let boxes = own_code::records(&w.paths.state_dir);
        for dir in [&boxes, &w.paths.runtime_dir] {
            // What is not there cannot be hidden, and can come later.
            if let Err(e) = ensure_private_dir(dir) {
                tracing::warn!("{} cannot be hidden: {e}", dir.display());
            }
        }
        out.hidden = vec![boxes.clone(), w.paths.runtime_dir.clone()];
        out.hidden.extend(server.iter().map(|(s, _)| s.clone()));
        let here = canonical(w.here);
        let named = w.preset.write_paths.iter();
        let named: Vec<PathBuf> = named.map(|f| expand_home(f, w.home)).collect();
        // The config can let it write elsewhere only.
        let writable = |p: &Path| named.iter().any(|f| p.starts_with(canonical(f)));
        let folder = w.folder.as_ref().map(|f| canonical(f));
        let folder = folder.filter(|f| writable(f));
        let mut record = None;
        if let (Some(tool), Some(folder)) = (w.tool, &folder) {
            out.hidden.extend(at_work(tool, folder));
            let at = own_code::Where {
                own: folder,
                state: w.state.as_deref(),
                home: w.home,
                here: &here,
            };
            let code = own_code::of(tool, at);
            out.kept = code.kept;
            record = Some((tool, folder, code.compared));
        }
        // TermOS's settings count from the moment they are written, and start
        // programs: plugins, a shell, this CLI without its sandbox.
        let own = [
            w.paths.config_dir.clone(),
            w.paths.config_file(),
            w.paths.data_dir.clone(),
            w.paths.state_dir.clone(),
        ];
        let own = own.map(|d| canonical(&d)).into_iter();
        let own = own.filter(|d| d.exists() && (d.starts_with(&here) || writable(d)));
        out.kept_of_termos = own.collect();
        // What the user names by itself they want written.
        let is_named = |p: &PathBuf| {
            named
                .iter()
                .any(|f| around::target(f) == *p || canonical(f) == *p)
        };
        out.kept.retain(|p| !is_named(p));
        out.kept_of_termos.retain(|p| !is_named(p));
        let me = std::process::id();
        let began = began(me);
        let id = format!("{me}-{}", began.unwrap_or_default());
        let cli = w.tool.map_or(w.preset.name.as_str(), |t| t.name());
        if let Some((socket, session)) = server {
            let ask = json!({
                "pane": crate::tos::pane_id(),
                "preset": w.preset.name,
                "cli": cli,
                "account": w.account,
                "folder": w.here,
                "record": record.is_some().then_some(&id),
            });
            match open_gate(&socket, ask) {
                Ok(held) => {
                    // The same server and session, at another door.
                    let pid = crate::server_of_pane().unwrap_or_default();
                    let gate = held.socket.display();
                    out.inside = Some(format!("{gate},{pid},{session}"));
                    out.held = Some(held);
                    out.way = Way::Gate;
                }
                Err(Some(ConnectError::Rpc(e))) if e.code == codes::METHOD_NOT_FOUND => {
                    println!("termos: {OLD_SERVER}");
                    out.way = Way::OldServer;
                }
                Err(Some(ConnectError::Rpc(e))) => {
                    println!(
                        "termos: TermOS hears nothing from this window: {}",
                        e.message
                    );
                }
                // Its server has gone.
                Err(_) => {}
            }
        }
        if let Some((tool, folder, compared)) = record {
            let mut r = Record {
                cli: tool.title().to_owned(),
                folder: folder.clone(),
                here: w.here.to_owned(),
                process: (me, began),
                gate: out.gate().map(Path::to_owned),
                deep: w.caps.bwrap.is_none() && !w.caps.seatbelt,
                told: false,
                files: Vec::new(),
            };
            r.looks(&compared);
            let file = boxes.join(format!("{id}.json"));
            if let Err(e) = r.save(&file) {
                tracing::warn!("{}: {e}", file.display());
            }
            out.record = Some((file, r));
        }
        out
    }

    /// What is read-only in it.
    pub(crate) fn read_only(&self) -> Vec<PathBuf> {
        [&self.kept[..], &self.kept_of_termos].concat()
    }

    /// The window's own endpoint.
    pub(crate) fn gate(&self) -> Option<&Path> {
        self.held.as_ref().map(|h| h.socket.as_path())
    }

    /// Says in the window how well it is held, and in the session where that is
    /// less than the user asked for: a CLI that fills the window covers what
    /// stood there.
    pub(crate) fn say(&self, w: &Window<'_>) {
        let (line, less) = said(w, !self.kept.is_empty(), !self.kept_of_termos.is_empty());
        let network = about_the_network(w.preset, self.way);
        let nobody = w.preset.network == AgentNetwork::Ask && self.way != Way::Gate;
        tell(&(line + network), less || nobody);
    }

    /// Gives the program its way to TermOS.
    pub(crate) fn apply(&self, cmd: &mut std::process::Command) {
        if let Some(t) = &self.inside {
            cmd.env("TERMOS", t);
        }
    }

    /// The program has ended. The server looks at the files when its gate
    /// closes; without one that is left to do here.
    pub(crate) fn over(self) {
        if self.way != Way::NoServer {
            // With an old server the window closes now, and nobody would read
            // it: the next server says it.
            return;
        }
        if let Some((file, r)) = self.record {
            if let Some(news) = file.parent().and_then(|dir| r.over(dir)) {
                eprintln!("termos: {news}");
            }
            let _ = std::fs::remove_file(file);
        }
    }
}

/// Says `line` in the window, and with `less` also in the session.
pub(crate) fn tell(line: &str, less: bool) {
    println!("termos: {line}");
    let Some((socket, session)) = crate::inside_termos().filter(|_| less) else {
        return;
    };
    let t = crate::Target {
        socket,
        name: String::new(),
        session: None,
    };
    let notice = json!({ "text": line, "level": "warn", "session": session });
    if let Err(e) = crate::call_within(&t, "notify.send", Some(notice), ANSWER) {
        tracing::warn!("{line} (the session was not told: {e:#})");
    }
}

/// Makes `preset`, whose `sandbox = true` macOS cannot give it
/// ([`termos_ai::external::keeps_its_own`]), start with `tool`'s own sandbox.
/// Returns what the user is told: that one holds less.
pub(crate) fn holds_itself(preset: &mut Preset, tool: Tool, args: &[String]) -> String {
    preset.sandbox = false;
    let who = &preset.description;
    let given = || preset.command.iter().skip(1).chain(args);
    let mut line = format!(
        "{who} is not in TermOS's sandbox: macOS starts no sandbox inside another, and {who} has one of its own."
    );
    let is_off = |a: &String| {
        a == "--yolo"
            || a == "--dangerously-bypass-approvals-and-sandbox"
            || a.contains("danger-full-access")
    };
    let sets = |a: &String| a == "--settings" || a.starts_with("--settings=");
    if given().any(is_off) {
        line += " Its options switch that off, too: nothing holds it.";
    } else {
        line += " That one holds the commands it runs, not its own reading and writing, its hooks and its servers.";
        // By itself Claude Code has it switched off, and Codex has it on. What
        // another program takes nobody knows.
        let program = Path::new(&preset.command[0]).file_stem();
        let is_claude = tool == Tool::Claude && program.is_some_and(|p| p == tool.name());
        if is_claude && !given().any(sets) {
            let on = json!({"sandbox": {
                "enabled": true,
                // Without these two it goes on without one: where it does not
                // start, and where a command asks for it.
                "failIfUnavailable": true,
                "allowUnsandboxedCommands": false,
            }});
            let on = ["--settings".to_owned(), on.to_string()];
            preset.command.splice(1..1, on);
        } else {
            line += " Whether it is on is up to the settings.";
        }
    }
    if preset.network == AgentNetwork::Off {
        line += " `network = false` does not count here.";
    }
    line
}

/// Starts what `line` makes, with what `set` gives it, and waits for its end.
///
/// bubblewrap is told of each socket that some program listens on. When one of
/// these has gone before bubblewrap comes to it, nothing starts, and a new
/// line without it is made. What has begun is never started twice:
/// bubblewrap itself says whether it has.
pub(crate) fn run(
    line: &dyn Fn() -> anyhow::Result<Vec<String>>,
    set: &dyn Fn(&mut std::process::Command),
    boxed: bool,
) -> anyhow::Result<std::io::Result<std::process::ExitStatus>> {
    let mut tries = 0;
    loop {
        tries += 1;
        let argv = line()?;
        let (status, began) = if boxed {
            match once(&argv, set) {
                Ok(run) => run,
                Err(e) => return Ok(Err(e)),
            }
        } else {
            let mut cmd = std::process::Command::new(&argv[0]);
            cmd.args(&argv[1..]);
            set(&mut cmd);
            return Ok(cmd.status());
        };
        if began || tries == sandbox::STARTS {
            return Ok(Ok(status));
        }
        tracing::info!("the sandbox did not start: once more");
    }
}

/// Runs `argv`, a bubblewrap's; its status, and whether the program inside had
/// begun.
#[cfg(target_os = "linux")]
fn once(
    argv: &[String],
    set: &dyn Fn(&mut std::process::Command),
) -> std::io::Result<(std::process::ExitStatus, bool)> {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    let (mut said, says) = std::io::pipe()?;
    let mut cmd = std::process::Command::new(&argv[0]);
    // It closes this before it starts the program.
    cmd.args(["--json-status-fd", &says.as_raw_fd().to_string()]);
    cmd.args(&argv[1..]);
    set(&mut cmd);
    rustix::io::fcntl_setfd(&says, rustix::io::FdFlags::empty())?;
    let child = cmd.spawn();
    drop(says);
    let status = child?.wait()?;
    let mut text = String::new();
    // What it says is ours alone to read, and never much.
    said.read_to_string(&mut text)?;
    // Nothing at all: it was ended from outside, or could not even begin.
    let failed = status.code() == Some(1) && text.contains("child-pid");
    Ok((status, !failed || text.contains("exit-code")))
}

#[cfg(not(target_os = "linux"))]
fn once(
    _argv: &[String],
    _set: &dyn Fn(&mut std::process::Command),
) -> std::io::Result<(std::process::ExitStatus, bool)> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// What a window says of a network that is not simply open.
fn about_the_network(preset: &Preset, way: Way) -> &'static str {
    match (preset.network, way) {
        // Who wrote a list may think that it is the end of it.
        (AgentNetwork::Open, _) if !preset.hosts.is_empty() => {
            " It goes everywhere on the network: `hosts` counts only with `network = \"ask\"`."
        }
        (AgentNetwork::Open | AgentNetwork::Off, _) => "",
        (AgentNetwork::Record, _) => {
            " It goes everywhere on the network, and TermOS writes down where that was: `termos agent hosts`."
        }
        (AgentNetwork::Ask, Way::Gate) => {
            " Before it goes to a new address, TermOS asks you in the command center."
        }
        (AgentNetwork::Ask, Way::OldServer) => {
            " New addresses are refused until TermOS is started again: only then can it ask you."
        }
        (AgentNetwork::Ask, Way::NoServer) => {
            " New addresses are refused, as only in a window of TermOS you can be asked."
        }
    }
}

/// How well `w` is held, and whether that is less than all of it. `kept`,
/// `ours`: something of the CLI's or of TermOS's is read-only.
fn said(w: &Window<'_>, kept: bool, ours: bool) -> (String, bool) {
    let (who, caps) = (&w.preset.description, w.caps);
    let why = || caps.missing().unwrap_or_default();
    match caps.confinement(SandboxMode::Auto) {
        Confinement::Full
            if w.home
                .is_some_and(|h| canonical(h).starts_with(canonical(w.here))) =>
        {
            (
                format!(
                    "{who} is in TermOS's sandbox, but may write in your whole home folder: also in what runs later outside, such as ~/.bashrc. Start it in the folder of a project."
                ),
                true,
            )
        }
        Confinement::Full => {
            let what = caps.describe(SandboxMode::Auto);
            let mut line = format!("{who} ({what}).");
            let what = match (kept, ours) {
                (true, true) => Some("Some of its settings and TermOS's"),
                (true, false) => Some("Some of its settings"),
                (false, true) => Some("TermOS's settings"),
                (false, false) => None,
            };
            if let Some(what) = what {
                line += &format!(" {what} are read-only in here: change them outside the sandbox.");
            }
            if w.tool.is_none() && !w.preset.write_paths.is_empty() {
                line +=
                    " TermOS does not know what it runs from its own folders: that is not held.";
            }
            if caps.appcontainer {
                line += " What it changes in its own settings, such as its hooks, runs outside the sandbox later: TermOS does not look at that on Windows.";
            }
            (line, !caps.masks && cfg!(target_os = "linux"))
        }
        Confinement::Partial => (
            format!(
                "{who} is only partly in TermOS's sandbox ({}): it cannot change other files, but it can read your keys and control TermOS.",
                why()
            ),
            true,
        ),
        Confinement::None => (format!("{who} is NOT in a sandbox: {}.", why()), true),
    }
}

/// Asks the server at `socket` for a gate. `None`: it did not answer in time,
/// or is not the one whose pane this is.
fn open_gate(socket: &Path, ask: Value) -> Result<Held, Option<ConnectError>> {
    let runtime = crate::runtime().map_err(|_| None)?;
    let open = async {
        let mut control = Control::open(socket).await?;
        // A shell in tmux outlives a server, and the next one has another pane
        // of that number.
        let is = control.call("server.info", None).await?;
        if is["pid"].as_u64() != crate::server_of_pane().map(u64::from) {
            return Err(ConnectError::NoServer(socket.to_owned()));
        }
        let said = control.call("gate.open", Some(ask)).await?;
        Ok((control, said))
    };
    let opened = runtime.block_on(async { tokio::time::timeout(ANSWER, open).await });
    let (control, said) = opened.map_err(|_| None)?.map_err(Some)?;
    let socket = said["socket"].as_str().ok_or(None)?.into();
    Ok(Held {
        socket,
        _control: control,
        _runtime: runtime,
    })
}

/// What other sessions of `tool` that are at work keep in its `folder`, and
/// where they listen. Folders are made: nothing can be put over what is not
/// there, and one made inside would be there for all of them.
fn at_work(tool: Tool, folder: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for name in own_code::at_work(tool) {
        let dir = folder.join(name);
        match ensure_private_dir(&dir) {
            Ok(()) => out.push(dir),
            Err(e) => tracing::warn!("{} cannot be hidden: {e}", dir.display()),
        }
    }
    let open = sandbox::listening_sockets(&Network::Full).into_iter();
    out.extend(open.filter(|s| canonical(s).starts_with(folder)));
    out
}

/// Whether some process still has the endpoint `gate` mounted: only those in
/// the window's own sandbox do. Its first process has it to the end. (On macOS
/// nobody can tell, and what the window leaves running can write later.)
fn is_somebody_in(gate: &Path) -> bool {
    let Some(gate) = gate.to_str() else {
        return false;
    };
    // As the kernel writes it there.
    let gate = gate.replace('\\', "\\134").replace(' ', "\\040");
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    let mut all = all.filter(|e| {
        let name = e.file_name();
        name.to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
    });
    all.any(|e| {
        let mounts = std::fs::read_to_string(e.path().join("mountinfo"));
        mounts.is_ok_and(|m| m.split_whitespace().any(|w| w == gate))
    })
}

/// Windows in the sandbox have ended: what changed of the files that count,
/// each in words. `id`: the record of one; `None`: of all whose process is
/// gone ([`termos_core::app::Launcher::boxes_ended`]).
pub(crate) fn ended(paths: &Paths, id: Option<&str>) -> Vec<String> {
    /// Longer than the kernel takes to end what is left of a window that was
    /// closed.
    const LAST: Duration = Duration::from_secs(5);
    let dir = own_code::records(&paths.state_dir);
    let mut all = own_code::all(&dir);
    if let Some(id) = id {
        all.retain(|(f, _)| f.file_stem().is_some_and(|n| n == id));
    }
    let mut out = Vec::new();
    for (file, r) in all {
        if r.told {
            // As it was: there is nothing to look at any more.
            if r.changed().is_empty() {
                let _ = std::fs::remove_file(&file);
            }
            continue;
        }
        let (pid, since) = r.process;
        let lives = || since.is_some() && began(pid) == since;
        if id.is_none() && lives() {
            continue;
        }
        // It was killed a moment ago, and what is inside goes after it: until
        // then that could still write.
        let start = Instant::now();
        while r.gate.as_deref().is_some_and(is_somebody_in) && start.elapsed() < LAST {
            std::thread::sleep(Duration::from_millis(10));
        }
        out.extend(r.over(&dir));
        let _ = std::fs::remove_file(&file);
    }
    out
}

/// `termos agent changed [--ok]`.
pub(crate) fn changed_command(paths: &Paths, ok: bool) -> anyhow::Result<String> {
    use std::fmt::Write as _;
    let mut all: BTreeMap<(String, PathBuf, bool), BTreeSet<String>> = BTreeMap::new();
    for (_, r) in own_code::all(&own_code::records(&paths.state_dir)) {
        let names = r.changed();
        if !names.is_empty() {
            let its = all.entry((r.cli, r.folder, r.told)).or_default();
            its.extend(names);
        }
    }
    if ok {
        own_code::right(paths).context("cannot write that down")?;
    }
    let mut out = String::new();
    if all.is_empty() {
        out.push_str(
            "Nothing that agent CLIs run or follow changed while one was in the sandbox.\n",
        );
    }
    for ((cli, folder, over), names) in all {
        let names = names.into_iter().collect::<Vec<_>>().join(", ");
        write!(out, "{cli}: {names} in {}", folder.display())?;
        out.push_str(match (over, ok) {
            (true, true) => ". It is right, you say.\n",
            (true, false) => "\n",
            (false, _) => " (it is still in the sandbox: look again when it has ended)\n",
        });
    }
    if !ok && !out.starts_with("Nothing") {
        out.push_str("If all of it is right: termos agent changed --ok\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(command: &str) -> Preset {
        Preset {
            name: command.into(),
            command: vec![command.into()],
            description: "Codex CLI".into(),
            sandbox: true,
            network: AgentNetwork::Open,
            hosts: Vec::new(),
            write_paths: Vec::new(),
            install: None,
        }
    }

    #[test]
    fn a_window_that_shows_a_background_session_is_not_held() {
        let args = |all: &[&str]| -> Vec<String> { all.iter().map(|a| (*a).into()).collect() };
        assert!(shows_what_runs_outside(
            "claude",
            &args(&["attach", "ab12"])
        ));
        for (program, all) in [
            ("claude", &["fix", "attach"][..]),
            ("claude", &["attach"]),
            ("claude", &[]),
            ("codex", &["attach"]),
        ] {
            assert!(!shows_what_runs_outside(program, &args(all)), "{all:?}");
        }
    }

    /// Nothing is called a sandbox that is less than one.
    #[test]
    fn a_window_says_how_well_it_is_held() {
        use termos_ai::sandbox::Landlock;
        let full = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            masks: true,
            landlock: Landlock::Full,
            ..Capabilities::none()
        };
        let p = preset("codex");
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env(|_| None);
        let project = dir.path().join("proj");
        let said = |caps: &Capabilities, here: &Path, kept: bool, ours: bool| {
            let w = Window {
                preset: &p,
                caps,
                paths: &paths,
                home: Some(dir.path()),
                here,
                tool: Some(Tool::Codex),
                folder: None,
                state: None,
                account: None,
            };
            said(&w, kept, ours)
        };
        let (line, less) = said(&full, &project, true, false);
        assert_eq!(
            line,
            "Codex CLI (sandbox: bubblewrap + Landlock). Some of its settings are read-only in here: change them outside the sandbox."
        );
        assert!(!less);
        let (line, _) = said(&full, &project, false, true);
        assert!(
            line.contains(" TermOS's settings are read-only in here"),
            "{line}"
        );
        let (line, less) = said(&full, dir.path(), true, true);
        assert!(less && line.contains("your whole home folder"), "{line}");
        let partly = Capabilities {
            bwrap: None,
            ..full
        };
        let (line, less) = said(&partly, &project, false, false);
        assert!(
            line.starts_with("Codex CLI is only partly in TermOS's sandbox ("),
            "{line}"
        );
        assert!(line.ends_with("read your keys and control TermOS.") && less);
        let windows = Capabilities {
            appcontainer: true,
            ..Capabilities::none()
        };
        let (line, _) = said(&windows, &project, false, false);
        assert!(
            line.ends_with("TermOS does not look at that on Windows."),
            "{line}"
        );
        let (line, less) = said(&Capabilities::none(), &project, false, false);
        assert!(
            line.starts_with("Codex CLI is NOT in a sandbox: ") && less,
            "{line}"
        );
    }

    /// A list alone limits nothing, and a window that writes down asks nothing.
    #[test]
    fn a_window_says_where_it_goes() {
        let mut p = preset("codex");
        assert_eq!(about_the_network(&p, Way::Gate), "");
        p.hosts.push("crates.io".into());
        assert!(about_the_network(&p, Way::Gate).contains("goes everywhere"));
        p.network = AgentNetwork::Record;
        assert!(about_the_network(&p, Way::Gate).contains("goes everywhere"));
        p.network = AgentNetwork::Ask;
        for (way, words) in [
            (Way::Gate, "TermOS asks you in the command center"),
            (Way::OldServer, "New addresses are refused"),
            (Way::NoServer, "New addresses are refused"),
        ] {
            assert!(about_the_network(&p, way).contains(words), "{way:?}");
        }
    }

    /// Claude Code and Codex on macOS.
    #[test]
    fn a_cli_with_its_own_sandbox_starts_with_that_one() {
        let start = |name: &str, tool, more: &[&str], args: &[&str]| {
            let mut p = preset(name);
            p.description = tool_title(tool);
            p.command = vec![format!("/opt/bin/{name}")];
            p.command.extend(more.iter().map(|a| (*a).to_owned()));
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let line = holds_itself(&mut p, tool, &args);
            assert!(!p.sandbox);
            // Never called ours.
            assert!(
                line.contains(" is not in TermOS's sandbox: macOS "),
                "{line}"
            );
            (p, line)
        };
        fn tool_title(tool: Tool) -> String {
            tool.title().to_owned()
        }
        let (p, line) = start("claude", Tool::Claude, &["--plugin-dir=x"], &["fix it"]);
        assert_eq!(
            p.command,
            [
                "/opt/bin/claude",
                "--settings",
                r#"{"sandbox":{"allowUnsandboxedCommands":false,"enabled":true,"failIfUnavailable":true}}"#,
                "--plugin-dir=x"
            ]
        );
        assert!(line.ends_with("its hooks and its servers."), "{line}");
        // The user's own settings stay the ones that count, and we do not
        // know the options of another program.
        let (p, line) = start("claude", Tool::Claude, &[], &["--settings", "x.json"]);
        assert_eq!(p.command, ["/opt/bin/claude"]);
        assert!(line.contains("up to the settings"), "{line}");
        let (p, line) = start("my-claude", Tool::Claude, &[], &[]);
        assert_eq!(p.command, ["/opt/bin/my-claude"]);
        assert!(line.contains("up to the settings"), "{line}");
        // Codex has it on by itself, and a wider one than the user's must not
        // come from here.
        let (p, line) = start("codex", Tool::Codex, &["--search"], &[]);
        assert_eq!(p.command, ["/opt/bin/codex", "--search"]);
        assert!(line.contains("up to the settings"), "{line}");
        for off in [&["--yolo"][..], &["-s", "danger-full-access"]] {
            let (_, line) = start("codex", Tool::Codex, off, &[]);
            assert!(line.contains("nothing holds it"), "{line}");
        }
    }

    #[test]
    fn a_record_is_compared_once_and_only_when_its_process_is_gone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths {
            config_dir: dir.path().join("c"),
            state_dir: dir.path().join("s"),
            runtime_dir: dir.path().join("r"),
            data_dir: dir.path().join("d"),
        };
        let own = canonical(dir.path()).join("own");
        std::fs::create_dir_all(&own).expect("mkdir");
        let boxes = own_code::records(&paths.state_dir);
        let write = |id: &str, process: (u32, Option<u64>)| {
            let mut r = Record {
                cli: "Codex CLI".into(),
                folder: own.clone(),
                here: dir.path().to_owned(),
                process,
                gate: None,
                deep: false,
                told: false,
                files: Vec::new(),
            };
            let at = own_code::Where {
                own: &own,
                state: None,
                home: None,
                here: dir.path(),
            };
            r.looks(&own_code::of(Tool::Codex, at).compared);
            r.save(&boxes.join(format!("{id}.json"))).expect("write");
        };
        let me = std::process::id();
        write("1-1", (me, began(me)));
        write("2-2", (u32::MAX, Some(1)));
        std::fs::write(own.join("hooks.json"), "{}").expect("write");
        assert!(ended(&paths, Some("../boxes/1-1")).is_empty());
        let killed = ended(&paths, None);
        // Windows does not say when a process began, and no windows are held
        // there.
        let says = cfg!(any(target_os = "linux", target_os = "macos"));
        let gone = if says { 1 } else { 2 };
        assert_eq!(killed.len(), gone, "{killed:?}");
        assert!(
            killed[0].contains("Codex CLI was in the sandbox: `hooks.json` in "),
            "{killed:?}"
        );
        if says {
            assert_eq!(ended(&paths, Some("1-1")).len(), 1);
        }
        assert!(ended(&paths, Some("1-1")).is_empty(), "once");

        // It stays written down, also when a later window changes nothing, until
        // it is again what it was or the user says that it is right.
        let changed = || own_code::changed(&paths.state_dir, &own);
        write("3-3", (u32::MAX, Some(1)));
        assert!(ended(&paths, None).is_empty());
        assert_eq!(changed(), ["`hooks.json`"]);
        let said = changed_command(&paths, false).expect("said");
        assert!(said.contains("Codex CLI: `hooks.json` in "), "{said}");
        std::fs::remove_file(own.join("hooks.json")).expect("rm");
        assert!(changed().is_empty() && own_code::all(&boxes).len() == 1);
        ended(&paths, None);
        assert!(own_code::all(&boxes).is_empty());

        // What it was before the first change that nobody has looked at.
        for text in ["a", "b"] {
            write("4-4", (u32::MAX, Some(1)));
            std::fs::write(own.join("hooks.json"), text).expect("write");
            assert_eq!(ended(&paths, None).len(), 1);
        }
        assert_eq!((changed().len(), own_code::all(&boxes).len()), (1, 1));
        changed_command(&paths, true).expect("said");
        assert!(changed().is_empty());
        // One that is still at work is not over.
        write("5-5", (me, began(me)));
        std::fs::write(own.join("hooks.json"), "c").expect("write");
        changed_command(&paths, true).expect("said");
        assert_eq!(changed(), ["`hooks.json`"]);
    }
}
