// SPDX-License-Identifier: GPL-3.0-or-later
//! External CLI agents (Claude Code, Codex CLI, …) in terminal windows
//! (ARCHITECTURE.md §11, D-063).
//!
//! `agent.external NAME` opens a float running `termos agent external
//! NAME`, which starts the preset's program in the focused pane's folder,
//! under the sandbox when the preset asks for it: the workspace and the
//! agent's own settings folders writable, credentials hidden, the network
//! on (they talk to their APIs). Their own keys and settings are theirs:
//! the environment is passed on unchanged.
//!
//! The runtime folder and the sockets that programs listen on are hidden:
//! behind them are the desktop, the user's keys and TermOS itself, which all
//! start programs outside. TermOS answers at a [`Place::gate`] (D-166).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use termos_core::config::agents::{AgentNetwork, ExternalAgentConfig, SandboxMode};

use crate::sandbox;
use crate::sandbox::around::{self, Bind, Cli};

/// A ready-to-run preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    pub name: String,
    pub command: Vec<String>,
    pub description: String,
    pub sandbox: bool,
    pub network: AgentNetwork,
    /// What it reaches without a question ([`AgentNetwork::Ask`]).
    pub hosts: Vec<String>,
    pub write_paths: Vec<PathBuf>,
    /// Where to get it, for the "not installed" message.
    pub install: Option<&'static str>,
}

/// The built-in presets: name, program, description, its settings
/// folders, where to get it.
const BUILTIN: &[(&str, &str, &str, &[&str], &str)] = &[
    (
        "claude",
        "claude",
        "Claude Code",
        &["~/.claude", "~/.claude.json"],
        "https://code.claude.com/docs",
    ),
    (
        "codex",
        "codex",
        "Codex CLI",
        &["~/.codex"],
        "https://github.com/openai/codex",
    ),
    (
        "gemini",
        "gemini",
        "Gemini CLI",
        &["~/.gemini"],
        "https://github.com/google-gemini/gemini-cli",
    ),
    (
        "antigravity",
        "agy",
        "Antigravity CLI",
        &["~/.gemini"],
        "https://antigravity.google/product/antigravity-cli",
    ),
    (
        "aider",
        "aider",
        "aider",
        &["~/.aider"],
        "https://aider.chat",
    ),
    (
        "opencode",
        "opencode",
        "opencode",
        &["~/.local/share/opencode", "~/.config/opencode"],
        "https://opencode.ai",
    ),
];

/// Every preset: the built-in ones, then the config's (which add to or
/// replace them).
pub fn presets(config: &BTreeMap<String, ExternalAgentConfig>) -> BTreeMap<String, Preset> {
    let mut out: BTreeMap<String, Preset> = BUILTIN
        .iter()
        .map(|(name, program, description, writes, install)| {
            (
                (*name).to_owned(),
                Preset {
                    name: (*name).to_owned(),
                    command: vec![(*program).to_owned()],
                    description: (*description).to_owned(),
                    sandbox: false,
                    network: AgentNetwork::Open,
                    hosts: Vec::new(),
                    write_paths: writes.iter().map(PathBuf::from).collect(),
                    install: Some(install),
                },
            )
        })
        .collect();
    for (name, c) in config {
        let base = out.remove(name);
        let preset = Preset {
            name: name.clone(),
            command: if c.command.is_empty() {
                base.as_ref().map(|b| b.command.clone()).unwrap_or_default()
            } else {
                c.command.clone()
            },
            description: c
                .description
                .clone()
                .or_else(|| base.as_ref().map(|b| b.description.clone()))
                .unwrap_or_else(|| name.clone()),
            sandbox: c.sandbox,
            network: c.network,
            hosts: c.hosts.clone(),
            write_paths: if c.write_paths.is_empty() {
                base.as_ref()
                    .map(|b| b.write_paths.clone())
                    .unwrap_or_default()
            } else {
                c.write_paths.clone()
            },
            install: base.and_then(|b| b.install),
        };
        out.insert(name.clone(), preset);
    }
    out
}

/// The settings folders of the CLI `program` itself, as its preset has them.
pub fn own_paths(program: &str) -> Vec<PathBuf> {
    let it = BUILTIN.iter().find(|b| b.1 == program);
    it.map(|b| b.3.iter().map(PathBuf::from).collect())
        .unwrap_or_default()
}

/// Whether TermOS's sandbox is not for the window of the CLI `program` on this
/// system. macOS starts no sandbox inside another, and Claude Code and Codex
/// make one for the commands they run: in ours they could run none.
pub fn keeps_its_own(program: &str) -> bool {
    cfg!(target_os = "macos") && has_its_own(program)
}

fn has_its_own(program: &str) -> bool {
    matches!(program, "claude" | "codex")
}

/// Where an agent runs, and what the sandbox does there.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    pub workspace: &'a Path,
    pub home: Option<&'a Path>,
    /// Hidden besides the sign-ins and keys.
    pub private: &'a [PathBuf],
    /// Of what is hidden, what the account shares, read-only: how it really
    /// is, and where.
    pub shared: &'a [(PathBuf, PathBuf)],
    /// The endpoint where TermOS answers this window. It has to be there.
    pub gate: Option<&'a Path>,
    /// Read-only, though in a folder where the agent writes: what is run or
    /// followed later, outside.
    pub kept: &'a [PathBuf],
    /// Hidden whatever `write_paths` says, and inside the agent's own folders.
    pub out_of_sight: &'a [PathBuf],
    /// The agent makes a sandbox of its own for its commands, so without
    /// Landlock's rules for files ([`around`]).
    pub nested: bool,
    /// Its network where TermOS stands in between ([`AgentNetwork::is_watched`]).
    pub walled: Option<&'a sandbox::Network>,
}

/// The command line for `preset` at `place`: the program itself, or the
/// sandbox around it.
pub fn command_line(
    preset: &Preset,
    extra_args: &[String],
    place: Place<'_>,
    caps: &sandbox::Capabilities,
    helper: Option<&Path>,
) -> Result<Vec<String>, String> {
    if preset.command.is_empty() {
        return Err(format!(
            "[agents.external.{}] has no `command`",
            preset.name
        ));
    }
    let network = match (preset.network, place.walled) {
        (AgentNetwork::Open, _) => sandbox::Network::Full,
        (AgentNetwork::Off, _) => sandbox::Network::full(false),
        (_, Some(n)) if preset.sandbox => n.clone(),
        // Never more than was asked for.
        _ => return Err("nothing stands between it and the network".into()),
    };
    let mut argv = preset.command.clone();
    argv.extend(extra_args.iter().cloned());
    if !preset.sandbox {
        return Ok(argv);
    }
    let writable: Vec<PathBuf> = preset
        .write_paths
        .iter()
        .map(|p| crate::policy::expand_home(p, place.home))
        .collect();
    let run = sandbox::runtime_dir();
    let hidden: Vec<PathBuf> = sandbox::credentials(place.home)
        .into_iter()
        .chain(sandbox::container_sockets_here())
        .chain(run.clone())
        .chain(place.private.iter().cloned())
        // Not what the user names. Where that is one thing in a folder, the
        // others there stay hidden: `write-paths` can let one socket in.
        .filter(|h| !writable.iter().any(|w| h.starts_with(w)))
        .chain(place.out_of_sight.iter().cloned())
        .collect();
    let spec = sandbox::Spec {
        workspace: place.workspace.to_owned(),
        writable,
        readable: Vec::new(),
        hidden,
        hide_sockets: true,
        network,
        cwd: place.workspace.to_owned(),
        keep_env: true,
        git_writable: false,
    };
    // Some keep their programs there: fnm has a folder for each shell in it,
    // which leads to Node.js and what npm has installed.
    let programs = programs_in(run.as_deref(), std::env::var_os("PATH").unwrap_or_default());
    let read = |from: &PathBuf, to: &PathBuf| Bind {
        from: from.clone(),
        to: to.clone(),
        write: false,
    };
    // Only a mount or a rule takes something away. An AppContainer has nothing
    // that it was not given, and would be given these.
    let takes_away = caps.bwrap.is_some() || caps.seatbelt;
    let kept = place.kept.iter().filter(|_| takes_away);
    let binds: Vec<Bind> = place
        .shared
        .iter()
        .map(|(from, to)| read(from, to))
        .chain(kept.map(|p| read(p, p)))
        .chain(programs.iter().map(|p| read(p, p)))
        .chain(place.gate.map(|g| Bind {
            write: true,
            ..read(&g.to_owned(), &g.to_owned())
        }))
        .collect();
    match helper.filter(|_| place.nested) {
        Some(helper) => {
            // It needs its terminal.
            let cli = Cli { headless: false };
            around::wrap_cli(&spec, &binds, caps, helper, cli, &argv)
        }
        None => sandbox::build(&spec, &binds, None, caps, SandboxMode::Auto, helper, &argv),
    }
    .map_err(|e| e.to_string())
}

/// What leads to the folders of `path` that are in the runtime folder `run`:
/// the first link on the way, else the folder itself.
fn programs_in(run: Option<&Path>, path: std::ffi::OsString) -> Vec<PathBuf> {
    let Some(run) = run else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(&path) {
        if dir == run || !dir.starts_with(run) || !dir.is_dir() {
            continue;
        }
        let on_the_way = dir.ancestors().take_while(|a| *a != run);
        let link = on_the_way.filter(|a| a.is_symlink()).last();
        let shown = link.unwrap_or(&dir).to_owned();
        if !out.contains(&shown) {
            out.push(shown);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_in_the_runtime_folder_stay_in_sight() {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = dir.path().join("run");
        let bin = run.join("fnm/1/bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        let all = [
            run.clone(),
            bin.clone(),
            run.join("gone"),
            dir.path().into(),
        ];
        let path = std::env::join_paths(all).expect("a PATH");
        assert_eq!(
            programs_in(Some(&run), path.clone()),
            std::slice::from_ref(&bin)
        );
        #[cfg(unix)]
        {
            let link = run.join("fnm/2");
            std::os::unix::fs::symlink(dir.path().join("run/fnm/1"), &link).expect("link");
            let path = link.join("bin").into_os_string();
            assert_eq!(programs_in(Some(&run), path), [link]);
        }
        assert!(programs_in(None, path).is_empty());
    }

    /// The others have none that is on by itself, so ours is for them.
    #[test]
    fn who_has_a_sandbox_of_its_own() {
        let own: Vec<&str> = BUILTIN.iter().map(|b| b.0).collect();
        let own: Vec<&str> = own.into_iter().filter(|p| has_its_own(p)).collect();
        assert_eq!(own, ["claude", "codex"]);
        assert_eq!(keeps_its_own("codex"), cfg!(target_os = "macos"));
        assert!(!keeps_its_own("aider"));
    }

    #[test]
    fn built_in_and_configured_presets() {
        let mut cfg = BTreeMap::new();
        cfg.insert(
            "claude".to_owned(),
            ExternalAgentConfig {
                sandbox: true,
                ..ExternalAgentConfig::default()
            },
        );
        cfg.insert(
            "mine".to_owned(),
            ExternalAgentConfig {
                command: vec!["my-agent".into(), "--fast".into()],
                ..ExternalAgentConfig::default()
            },
        );
        let p = presets(&cfg);
        assert_eq!(p["claude"].command, ["claude"]);
        assert!(p["claude"].sandbox && p["claude"].network == AgentNetwork::Open);
        assert_eq!(
            p["claude"].write_paths,
            [PathBuf::from("~/.claude"), PathBuf::from("~/.claude.json")]
        );
        assert!(!p["codex"].sandbox);
        assert_eq!(p["antigravity"].command, ["agy"]);
        assert_eq!(p["mine"].command, ["my-agent", "--fast"]);
        assert_eq!(p["mine"].description, "mine");

        let caps = sandbox::Capabilities::none();
        let place = Place {
            workspace: Path::new("/w"),
            home: None,
            private: &[],
            shared: &[],
            gate: None,
            kept: &[],
            out_of_sight: &[],
            nested: false,
            walled: None,
        };
        let line = command_line(&p["codex"], &["--help".into()], place, &caps, None).expect("line");
        assert_eq!(line, ["codex", "--help"]);
        // Whoever forgets the wall gets no window, not an open one.
        for (sandbox, network) in [
            (true, AgentNetwork::Ask),
            (true, AgentNetwork::Record),
            (false, AgentNetwork::Ask),
        ] {
            let asks = Preset {
                sandbox,
                network,
                ..p["codex"].clone()
            };
            let line = command_line(&asks, &[], place, &caps, None);
            assert!(line.is_err(), "{line:?}");
        }
    }

    /// On Windows nothing is mounted: what the account shares with the default
    /// one, its rules among it, has to be granted by name.
    #[test]
    fn an_appcontainer_reads_what_its_account_shares() {
        let preset = Preset {
            name: "claude".into(),
            command: vec!["claude".into()],
            description: String::new(),
            sandbox: true,
            network: AgentNetwork::Open,
            hosts: Vec::new(),
            write_paths: Vec::new(),
            install: None,
        };
        let caps = sandbox::Capabilities {
            appcontainer: true,
            ..sandbox::Capabilities::none()
        };
        let settings = PathBuf::from("/h/.claude/settings.json");
        let shared = [(settings, PathBuf::from("/d/work/settings.json"))];
        let place = Place {
            workspace: Path::new("/p"),
            home: None,
            private: &[],
            shared: &shared,
            gate: None,
            kept: &[],
            out_of_sight: &[],
            nested: false,
            walled: None,
        };
        let helper = Some(Path::new("/t/termos"));
        let line = command_line(&preset, &[], place, &caps, helper).expect("line");
        let at = line.iter().position(|a| a == "--read").expect("--read");
        assert_eq!(line[at + 1], "/h/.claude/settings.json");
        assert!(at < line.iter().position(|a| a == "--").expect("--"));
    }

    /// The default account's folder is as hidden as any other, but for what
    /// this one shares with it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_window_sees_what_its_account_shares_and_no_more() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = crate::policy::canonical(dir.path());
        for d in [".claude/skills", "work", "proj"] {
            std::fs::create_dir_all(home.join(d)).expect("mkdir");
        }
        let preset = Preset {
            name: "claude".into(),
            command: vec!["/usr/bin/claude".into()],
            description: String::new(),
            sandbox: true,
            network: AgentNetwork::Open,
            hosts: Vec::new(),
            write_paths: vec![home.join("work")],
            install: None,
        };
        let caps = sandbox::Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            masks: true,
            ..sandbox::Capabilities::none()
        };
        let skills = home.join(".claude/skills");
        let shared = [(skills.clone(), skills.clone())];
        for nested in [false, true] {
            let place = Place {
                workspace: &home.join("proj"),
                home: Some(&home),
                private: &[],
                shared: &shared,
                gate: None,
                kept: &[],
                out_of_sight: &[],
                nested,
                walled: None,
            };
            let helper = Some(Path::new("/usr/bin/termos"));
            let line = command_line(&preset, &[], place, &caps, helper).expect("line");
            let line = line.join(" ");
            let hidden = line.find(&format!("--tmpfs {}/.claude ", home.display()));
            let shown = line.find(&format!("--ro-bind {0} {0} ", skills.display()));
            assert!(hidden.is_some() && hidden < shown, "{line}");
            assert_eq!(line.contains("--scopes-only"), nested, "{line}");
            assert!(!line.contains("--new-session"), "{line}");
        }
    }

    /// One thing in a hidden folder that the user names is all that shows
    /// there. What is out of sight stays so whatever they name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_named_path_does_not_show_what_is_beside_it() {
        // Not in `/tmp`, which is another one inside.
        let dir = tempfile::tempdir_in("/var/tmp").expect("tempdir");
        let top = crate::policy::canonical(dir.path());
        for d in ["run/termos/gate", "own/skills", "own/ide", "proj"] {
            std::fs::create_dir_all(top.join(d)).expect("mkdir");
        }
        let sockets = ["run/pulse", "run/bus", "run/termos/gate/1-1.sock"];
        let _open = sockets.map(|s| std::os::unix::net::UnixListener::bind(top.join(s)));
        let caps = sandbox::Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            masks: true,
            ..sandbox::Capabilities::none()
        };
        let preset = |writes: &[&str]| Preset {
            name: "claude".into(),
            command: vec!["/usr/bin/claude".into()],
            description: String::new(),
            sandbox: true,
            network: AgentNetwork::Open,
            hosts: Vec::new(),
            write_paths: writes.iter().map(|w| top.join(w)).collect(),
            install: None,
        };
        let (gate, run) = (top.join("run/termos/gate/1-1.sock"), [top.join("run")]);
        let kept = [top.join("own/skills")];
        let never = [top.join("run/termos"), top.join("own/ide")];
        let workspace = top.join("proj");
        let place = Place {
            workspace: &workspace,
            home: Some(&top),
            private: &run,
            shared: &[],
            gate: Some(&gate),
            kept: &kept,
            out_of_sight: &never,
            nested: false,
            walled: None,
        };
        let line = |writes: &[&str]| {
            let helper = Some(Path::new("/usr/bin/termos"));
            let line = command_line(&preset(writes), &[], place, &caps, helper);
            line.expect("line").join(" ")
        };
        let at = |line: &str, how: &str, what: &str| {
            let what = top.join(what).display().to_string();
            let twice = if how == "--tmpfs" {
                String::new()
            } else {
                format!("{what} ")
            };
            line.find(&format!("{how} {what} {twice}"))
        };
        let one = line(&["own", "run/pulse"]);
        let hidden = at(&one, "--tmpfs", "run");
        assert!(
            hidden.is_some() && hidden < at(&one, "--bind", "run/pulse"),
            "{one}"
        );
        assert!(hidden < at(&one, "--bind", "run/termos/gate/1-1.sock"));
        // Over the folder it writes in.
        let own = at(&one, "--bind", "own");
        assert!(
            own.is_some() && own < at(&one, "--ro-bind", "own/skills"),
            "{one}"
        );
        assert!(own < at(&one, "--tmpfs", "own/ide"), "{one}");
        // The whole folder: the other sockets in it are theirs to give.
        let all = line(&["own", "run"]);
        assert_eq!(at(&all, "--tmpfs", "run"), None, "{all}");
        let ours = at(&all, "--tmpfs", "run/termos");
        assert!(ours.is_some() && ours < at(&all, "--bind", "run/termos/gate/1-1.sock"));
        // Without its gate it does not start.
        std::fs::remove_file(&gate).expect("rm");
        let helper = Some(Path::new("/usr/bin/termos"));
        assert!(command_line(&preset(&["own"]), &[], place, &caps, helper).is_err());
    }

    /// The same on macOS, by rules: only what is named, and the endpoint, is in
    /// reach, and what runs later is not written.
    #[cfg(unix)]
    #[test]
    fn a_window_on_macos_has_the_same_places() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = crate::policy::canonical(dir.path());
        for d in ["run/gate", "own/skills", "proj"] {
            std::fs::create_dir_all(top.join(d)).expect("mkdir");
        }
        // Short names: macOS takes 104 bytes.
        let sockets = ["run/p", "run/b", "run/gate/1"];
        let _open = sockets.map(|s| std::os::unix::net::UnixListener::bind(top.join(s)));
        let caps = sandbox::Capabilities {
            seatbelt: true,
            ..sandbox::Capabilities::none()
        };
        let preset = Preset {
            name: "aider".into(),
            command: vec!["/usr/bin/aider".into()],
            description: String::new(),
            sandbox: true,
            network: AgentNetwork::Open,
            hosts: Vec::new(),
            write_paths: vec![top.join("own"), top.join("run/p")],
            install: None,
        };
        let gate = top.join("run/gate/1");
        let place = Place {
            workspace: &top.join("proj"),
            home: Some(&top),
            private: &[top.join("run")],
            shared: &[],
            gate: Some(&gate),
            kept: &[top.join("own/skills")],
            out_of_sight: &[],
            nested: false,
            walled: None,
        };
        let helper = Some(Path::new("/usr/bin/termos"));
        let line = command_line(&preset, &[], place, &caps, helper).expect("line");
        // With each path in the place of its name.
        let mut rules = line[2].clone();
        for (name, path) in line
            .iter()
            .filter_map(|a| a.strip_prefix("-D")?.split_once('='))
        {
            rules = rules.replace(&format!("(param \"{name}\")"), path);
        }
        let at =
            |rule: &str, what: &str| rules.find(&format!("({rule} {}))", top.join(what).display()));
        let reach = "allow network-outbound (remote unix-socket (subpath";
        let closed = rules.find("(deny network-outbound (remote unix-socket)");
        for s in ["run/p", "run/gate/1"] {
            let open = rules.find(&format!("({reach} {})))", top.join(s).display()));
            assert!(closed.is_some() && closed < open, "{s}: {rules}");
        }
        assert!(!rules.contains(&top.join("run/b").display().to_string()));
        let hidden = rules.find(&format!(
            "(deny file-read* file-write* (subpath {}) ",
            top.join("run").display()
        ));
        assert!(hidden.is_some() && hidden < at("allow file-read* (subpath", "run/p"));
        let own = at("allow file-write* (subpath", "own");
        let kept = rules.find(&format!(
            "(deny file-write* (subpath {}) ",
            top.join("own/skills").display()
        ));
        assert!(own.is_some() && own < kept, "{rules}");
        // Its own keys stay with it.
        assert!(line.contains(&"--keep-env".to_owned()));
        assert_eq!(line.last().map(String::as_str), Some("/usr/bin/aider"));
        // Without its gate it does not start.
        std::fs::remove_file(&gate).expect("rm");
        assert!(command_line(&preset, &[], place, &caps, helper).is_err());
        // The one folder that is made for it, outside of this test's.
        let tmp = line.iter().position(|a| a == "--tmp").expect("--tmp");
        std::fs::remove_dir(&line[tmp + 1]).expect("its temporary folder");
    }
}
