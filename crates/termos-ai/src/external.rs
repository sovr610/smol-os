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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use termos_core::config::agents::{ExternalAgentConfig, SandboxMode};

use crate::sandbox;
use crate::sandbox::around::{self, Bind, Cli};

/// A ready-to-run preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    pub name: String,
    pub command: Vec<String>,
    pub description: String,
    pub sandbox: bool,
    pub network: bool,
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
                    network: true,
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
            network: c.network.unwrap_or(true),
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
    /// The agent makes a sandbox of its own for its commands, so without
    /// Landlock's rules for files ([`around`]).
    pub nested: bool,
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
    let hidden: Vec<PathBuf> = sandbox::credentials(place.home)
        .into_iter()
        .chain(sandbox::container_sockets_here())
        .chain(place.private.iter().cloned())
        .filter(|h| {
            !writable
                .iter()
                .any(|w| w.starts_with(h) || h.starts_with(w))
        })
        .collect();
    let spec = sandbox::Spec {
        workspace: place.workspace.to_owned(),
        writable,
        readable: Vec::new(),
        hidden,
        // TermOS's own among them, for its MCP server.
        hide_sockets: false,
        network: sandbox::Network::full(preset.network),
        cwd: place.workspace.to_owned(),
        keep_env: true,
        git_writable: false,
    };
    let binds: Vec<Bind> = place
        .shared
        .iter()
        .map(|(from, to)| Bind {
            from: from.clone(),
            to: to.clone(),
            write: false,
        })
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(p["claude"].sandbox && p["claude"].network);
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
            nested: false,
        };
        let line = command_line(&p["codex"], &["--help".into()], place, &caps, None).expect("line");
        assert_eq!(line, ["codex", "--help"]);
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
            network: true,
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
            nested: false,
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
            network: true,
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
                nested,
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
}
