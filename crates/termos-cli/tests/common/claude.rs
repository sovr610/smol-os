// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos harness run` with a stand-in for `claude`, a shell script that tries
//! what a hook or a server could try. For the tests of the sandbox around it
//! and of its network.

#![allow(dead_code, unreachable_pub)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;
use termos_devkit::accounts::Accounts;
use termos_devkit::cli_agents::Tool;

use crate::common;

pub const TERMOS: &str = env!("CARGO_BIN_EXE_termos");

/// Whether the sandbox is there for this user; CI says that it must be.
pub fn usable() -> bool {
    if termos_core::paths::current_uid() == 0 {
        eprintln!("skipped: root gets no sandbox around Claude Code");
        return false;
    }
    let out = Command::new(TERMOS).args(["sandbox", "status"]).output();
    let said = String::from_utf8_lossy(&out.expect("termos").stdout).into_owned();
    let works = said.contains("sandbox: bubblewrap") && !said.contains("older than");
    let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
    assert!(works || !must, "no sandbox here: {said}");
    if !works {
        eprintln!("skipped: {said}");
    }
    works
}

/// A home folder with sign-ins, a project in git, and a `claude`.
pub struct Fixture {
    _dir: tempfile::TempDir,
    pub top: PathBuf,
    pub home: PathBuf,
    pub project: PathBuf,
    /// More environment for `termos`.
    pub env: Vec<(String, String)>,
}

/// Its task: a line where more can come, else all that there is.
const READS: &str = "case \" $* \" in *' --input-format '*) head -n 1;; *) cat;; esac";

/// What each stand-in can use: `w NAME FILE` tries to write, `try NAME
/// COMMAND…` to run something; `say` tells the test.
pub const TOOLS: &str = r#"
acc="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
say() { echo "$*" >> "$acc/report"; }
try() { n=$1; shift; if "$@" > /dev/null 2>&1; then say "$n yes"; else say "$n no"; fi; }
w() { try "$1" sh -c 'echo x >> "$0"' "$2"; }
# Before Linux 6.12 TermOS's helper stands in bubblewrap's place (D-167).
in_box() { case "$(cat /proc/1/comm)" in bwrap | termos) ;; *) false ;; esac; }
"#;

/// Moves what is mounted at `$1` in the current folder aside, as a hook could
/// (`mounts_in_a_writable_folder_can_be_undone`), and runs `$2` there.
pub const UNDO: &str = r#"
undo() { unshare -Urm sh -c '
n=/tmp/n; mkdir -p $n && mount -t tmpfs none $n && mkdir $n/old $n/usr $n/proc &&
mount --rbind /usr $n/usr && mount --rbind /proc $n/proc &&
for d in bin sbin lib lib64; do ln -s usr/$d $n/$d; done &&
pivot_root $n $n/old && umount -l /old && mv "$0" aside && eval "$1"' "$1" "$2"; }
"#;

impl Fixture {
    /// `does`: a script that `claude` runs after it said that it began.
    pub fn new(config: &str, does: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("termos-box-")
            .tempdir_in("/var/tmp")
            .expect("tempdir");
        let top = dir.path().canonicalize().expect("path");
        let home = top.join("home");
        let project = home.join("proj");
        let f = Self {
            _dir: dir,
            home,
            project,
            env: Vec::new(),
            top,
        };
        for (file, text) in [
            (".ssh/id", "KEY"),
            (".claude/settings.json", "{}"),
            (".claude/skills/one/SKILL.md", "a skill"),
            (".claude/.credentials.json", "LOGIN"),
            (".claude.json", "{\"real\": true}"),
            (".config/termos/config.toml", config),
            (".local/state/termos/runs/old.log", "OUTPUT"),
            ("proj/a.txt", "a\n"),
        ] {
            f.write(&f.home.join(file), text);
        }
        std::fs::create_dir(f.top.join("run")).expect("mkdir");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "-A"],
            &["commit", "-qm", "first"],
        ] {
            f.git(args);
        }
        f.does(does);
        f.claude("2.1.358", "");
        f
    }

    pub fn write(&self, file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
        std::fs::write(file, text).expect("write");
    }

    pub fn does(&self, does: &str) {
        self.write(&self.top.join("does"), does);
    }

    /// The stand-in, which can be talked with: it reads its task, and no message.
    /// `early`: what it does before it says that it began.
    pub fn claude(&self, version: &str, early: &str) {
        let init = json!({"type": "system", "subtype": "init", "session_id": "cs-1",
            "mcp_servers": [{"name": "notes", "status": "failed"}, {"name": "termos", "status": "failed"}]});
        let done = json!({"type": "result", "subtype": "success", "is_error": false,
            "result": "Done.\nFindings: 0", "usage": {"input_tokens": 1, "output_tokens": 1}});
        std::fs::create_dir_all(self.top.join("bin")).expect("mkdir");
        common::write_script(
            &self.top.join("bin/claude"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '{version} (Claude Code)'; exit; }}\n\
                 {TOOLS}\n{READS} > \"$acc/prompt\"\nprintf '%s\\n' \"$@\" > \"$acc/args\"\necho x >> \"$acc/starts\"\n\
                 {early}\nprintf '%s\\n' '{init}'\n. '{}'\nprintf '%s\\n' '{done}'\n",
                self.top.join("does").display()
            ),
        );
    }

    pub fn command(&self, program: &str) -> Command {
        let bin = self.top.join("bin");
        let mut c = Command::new(program);
        c.env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin", bin.display()))
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", self.top.join("run"))
            .env("SHELL", "/bin/sh")
            .env("LANG", "C.UTF-8")
            .env("ANTHROPIC_API_KEY", "fixture")
            .env("GITHUB_TOKEN", "fixture")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.project);
        c
    }

    pub fn git(&self, args: &[&str]) -> String {
        let mut c = self.command("git");
        c.args(["-c", "user.name=A", "-c", "user.email=a@example.com"]);
        let out = c.args(args).output().expect("git");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {err}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `termos harness run` for tasks of these kinds, one after another.
    pub fn harness(&self, kinds: &[&str]) -> Command {
        let tasks: Vec<_> = kinds
            .iter()
            .enumerate()
            .map(|(n, kind)| {
                let after: Vec<String> = (n > 0).then(|| format!("t{n}")).into_iter().collect();
                json!({"id": format!("t{}", n + 1), "kind": kind, "title": "Do it",
                    "prompt": "Do it.", "depends_on": after})
            })
            .collect();
        let plan = json!({"goal": "g", "summary": "s", "tasks": tasks});
        let file = self.top.join("plan.json");
        self.write(&file, &plan.to_string());
        let mut c = self.command(TERMOS);
        c.args(["harness", "run", "--yes", "--plan"]).arg(file);
        c
    }

    pub fn run(&self, kinds: &[&str]) -> (bool, String) {
        let out = self.harness(kinds).output().expect("termos");
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.success(), text(&out.stdout) + &text(&out.stderr))
    }

    pub fn account(&self, file: &str) -> String {
        std::fs::read_to_string(self.home.join(".claude").join(file)).unwrap_or_default()
    }

    pub fn starts(&self) -> usize {
        self.account("starts").lines().count()
    }

    /// What the stand-in reported of `name`: `yes` or `no`.
    pub fn report(&self, name: &str) -> String {
        let all = self.account("report");
        let line = all
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name} ")));
        line.unwrap_or_else(|| panic!("nothing about {name}: {all}"))
            .to_owned()
    }

    pub fn data(&self) -> PathBuf {
        self.home.join(".local/share/termos")
    }

    /// Another account, which shares the default one's settings.
    pub fn add_account(&self, name: &str) -> PathBuf {
        let mut all = Accounts::load(&self.data()).expect("accounts");
        let theirs = self.home.join(".claude");
        let a = all.add(Tool::Claude, name, None, Some(&theirs));
        let dir = a.expect("add").dir.expect("a folder");
        self.write(&dir.join(".credentials.json"), "LOGIN of another");
        dir
    }

    /// The copies of `.claude.json` that are there.
    pub fn copies(&self) -> usize {
        let all = std::fs::read_dir(self.top.join("run/termos/claude-box"));
        all.into_iter().flatten().flatten().count()
    }

    /// A `NAME` first on the `PATH`.
    pub fn tool(&self, name: &str, body: &str) {
        common::write_script(
            &self.top.join("bin").join(name),
            &format!("#!/bin/sh\n{body}"),
        );
    }
}

/// `checks` would only make the tests slower.
pub const PLAIN: &str = "[harness]\norder = [\"claude\"]\nchecks = false\nfallback = false\n";

pub fn with(more: &str) -> String {
    format!("{PLAIN}{more}\n")
}
