// SPDX-License-Identifier: GPL-3.0-or-later
//! Claude Code's sessions in the background, for the command center: each
//! account's `claude`, ready for `agents --json` and `stop`, and the way into
//! a session.

use std::process::Command;

use termos_center::background::Sessions;
use termos_core::paths::Paths;
use termos_devkit::accounts::credential_variables;
use termos_devkit::cli_agents::{self as ca, Tool};

/// The first Claude Code with `agents --json`. An older one could take that
/// for something else, so only the one TermOS installed is asked: of that it
/// knows the version without starting it.
const LISTS: (u32, u32, u32) = (2, 1, 145);

pub(crate) struct ClaudeSessions {
    pub(crate) paths: Paths,
    pub(crate) termos: Option<std::path::PathBuf>,
}

impl Sessions for ClaudeSessions {
    fn accounts(&self) -> Vec<(String, Command)> {
        let ours = ca::installed(&self.paths.data_dir, Tool::Claude);
        let Some(claude) = ours.filter(|i| ca::at_least(&i.version, LISTS)) else {
            return Vec::new();
        };
        let Ok(all) = crate::coding_agents::accounts(&self.paths) else {
            return Vec::new();
        };
        let accounts = all.list(Tool::Claude).into_iter();
        accounts
            .map(|a| {
                // It reads files of the account's folder: no key is needed,
                // and none is asked for.
                let mut c = Command::new(&claude.path);
                if a.isolated() {
                    for v in credential_variables(Tool::Claude) {
                        c.env_remove(v);
                    }
                }
                c.envs(a.env())
                    .env("DISABLE_AUTOUPDATER", "1")
                    .env_remove("TERMOS")
                    .env_remove("TERMOS_PANE");
                // Not where a project's settings could speak.
                if let Some(home) = crate::coding_agents::home().filter(|h| h.is_dir()) {
                    c.current_dir(home);
                }
                (a.name, c)
            })
            .collect()
    }

    fn attach(&self, account: &str, id: &str) -> Vec<String> {
        let termos = self.termos.as_ref();
        let termos = termos.map_or_else(|| "termos".to_owned(), |t| t.display().to_string());
        let args = [
            "agent",
            "external",
            "--account",
            account,
            "claude",
            "attach",
            id,
        ];
        std::iter::once(termos)
            .chain(args.map(str::to_owned))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a Claude Code whose version is known is started, once for each
    /// account, in that account's folder.
    #[test]
    fn each_account_is_asked_by_a_claude_that_can_tell() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths {
            config_dir: dir.path().join("config"),
            state_dir: dir.path().join("state"),
            runtime_dir: dir.path().join("run"),
            data_dir: dir.path().join("data"),
        };
        let sessions = ClaudeSessions {
            paths: paths.clone(),
            termos: Some("/opt/termos".into()),
        };
        assert!(sessions.accounts().is_empty(), "none installed");
        let install = |version: &str| {
            let at = paths.data_dir.join("agents/claude");
            std::fs::create_dir_all(at.join(version)).expect("mkdir");
            let name = if cfg!(windows) {
                "claude.exe"
            } else {
                "claude"
            };
            std::fs::write(at.join(version).join(name), "").expect("write");
            std::fs::write(at.join("current"), version).expect("write");
        };
        install("2.1.144");
        assert!(sessions.accounts().is_empty(), "too old to be asked");
        install("2.1.352");
        let mut all = crate::coding_agents::accounts(&paths).expect("accounts");
        all.add(Tool::Claude, "work", None, None).expect("added");
        let accounts = sessions.accounts();
        let names: Vec<&str> = accounts.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["default", "work"]);
        let var = |c: &Command, name: &str| {
            let mut envs = c.get_envs();
            let found = envs.find(|(k, _)| *k == name);
            found.map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
        };
        for (name, c) in &accounts {
            assert!(c.get_program().to_string_lossy().contains("2.1.352"));
            assert_eq!(var(c, "TERMOS_PANE"), Some(None), "it is in no pane");
            let folder = var(c, "CLAUDE_CONFIG_DIR").flatten();
            assert_eq!(folder.is_some(), name == "work");
        }
        assert_eq!(
            sessions.attach("work", "ab12"),
            [
                "/opt/termos",
                "agent",
                "external",
                "--account",
                "work",
                "claude",
                "attach",
                "ab12"
            ]
        );
    }
}
