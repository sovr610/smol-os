// SPDX-License-Identifier: GPL-3.0-or-later
//! Claude Code in TermOS's sandbox (D-159): `termos harness run` with the
//! real sandbox around a stand-in for `claude`, a shell script that tries what
//! a hook or a server could try.
//!
//! Not as root, who gets no such sandbox. The folders are in `/var/tmp`:
//! `/tmp` is another one inside.
#![cfg(target_os = "linux")]

mod common;

use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use termos_devkit::accounts::Accounts;
use termos_devkit::cli_agents::Tool;

const TERMOS: &str = env!("CARGO_BIN_EXE_termos");

/// Whether the sandbox is there for this user; CI says that it must be.
fn usable() -> bool {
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
struct Fixture {
    _dir: tempfile::TempDir,
    top: PathBuf,
    home: PathBuf,
    project: PathBuf,
    /// More environment for `termos`.
    env: Vec<(String, String)>,
}

/// What each stand-in can use: `w NAME FILE` tries to write, `try NAME
/// COMMAND…` to run something; `say` tells the test.
const TOOLS: &str = r#"
acc="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
say() { echo "$*" >> "$acc/report"; }
try() { n=$1; shift; if "$@" > /dev/null 2>&1; then say "$n yes"; else say "$n no"; fi; }
w() { try "$1" sh -c 'echo x >> "$0"' "$2"; }
# Before Linux 6.12 TermOS's helper stands in bubblewrap's place (D-167).
in_box() { case "$(cat /proc/1/comm)" in bwrap | termos) ;; *) false ;; esac; }
"#;

impl Fixture {
    /// `does`: a script that `claude` runs after it said that it began.
    fn new(config: &str, does: &str) -> Self {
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

    fn write(&self, file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
        std::fs::write(file, text).expect("write");
    }

    fn does(&self, does: &str) {
        self.write(&self.top.join("does"), does);
    }

    /// The stand-in. `early`: what it does before it says that it began.
    fn claude(&self, version: &str, early: &str) {
        let init = json!({"type": "system", "subtype": "init", "session_id": "cs-1",
            "mcp_servers": [{"name": "notes", "status": "failed"}, {"name": "termos", "status": "failed"}]});
        let done = json!({"type": "result", "subtype": "success", "is_error": false,
            "result": "Done.\nFindings: 0", "usage": {"input_tokens": 1, "output_tokens": 1}});
        std::fs::create_dir_all(self.top.join("bin")).expect("mkdir");
        common::write_script(
            &self.top.join("bin/claude"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '{version} (Claude Code)'; exit; }}\n\
                 {TOOLS}\ncat > \"$acc/prompt\"\nprintf '%s\\n' \"$@\" > \"$acc/args\"\necho x >> \"$acc/starts\"\n\
                 {early}\nprintf '%s\\n' '{init}'\n. '{}'\nprintf '%s\\n' '{done}'\n",
                self.top.join("does").display()
            ),
        );
    }

    fn command(&self, program: &str) -> Command {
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

    fn git(&self, args: &[&str]) -> String {
        let mut c = self.command("git");
        c.args(["-c", "user.name=A", "-c", "user.email=a@example.com"]);
        let out = c.args(args).output().expect("git");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {err}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `termos harness run` for tasks of these kinds, one after another.
    fn harness(&self, kinds: &[&str]) -> Command {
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

    fn run(&self, kinds: &[&str]) -> (bool, String) {
        let out = self.harness(kinds).output().expect("termos");
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.success(), text(&out.stdout) + &text(&out.stderr))
    }

    fn account(&self, file: &str) -> String {
        std::fs::read_to_string(self.home.join(".claude").join(file)).unwrap_or_default()
    }

    fn starts(&self) -> usize {
        self.account("starts").lines().count()
    }

    /// What the stand-in reported of `name`: `yes` or `no`.
    fn report(&self, name: &str) -> String {
        let all = self.account("report");
        let line = all
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name} ")));
        line.unwrap_or_else(|| panic!("nothing about {name}: {all}"))
            .to_owned()
    }

    fn data(&self) -> PathBuf {
        self.home.join(".local/share/termos")
    }

    /// Another account, which shares the default one's settings.
    fn add_account(&self, name: &str) -> PathBuf {
        let mut all = Accounts::load(&self.data()).expect("accounts");
        let theirs = self.home.join(".claude");
        let a = all.add(Tool::Claude, name, None, Some(&theirs));
        let dir = a.expect("add").dir.expect("a folder");
        self.write(&dir.join(".credentials.json"), "LOGIN of another");
        dir
    }

    /// The copies of `.claude.json` that are there.
    fn copies(&self) -> usize {
        let all = std::fs::read_dir(self.top.join("run/termos/claude-box"));
        all.into_iter().flatten().flatten().count()
    }

    /// A `NAME` first on the `PATH`.
    fn tool(&self, name: &str, body: &str) {
        common::write_script(
            &self.top.join("bin").join(name),
            &format!("#!/bin/sh\n{body}"),
        );
    }
}

/// `checks` would only make the tests slower.
const PLAIN: &str = "[harness]\norder = [\"claude\"]\nchecks = false\nfallback = false\n";

fn with(more: &str) -> String {
    format!("{PLAIN}{more}\n")
}

/// Started by a stand-in: which of the sockets in its environment it reaches.
#[test]
#[ignore = "runs inside the sandbox of another test"]
fn reaches_sockets() {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let name = SocketAddr::from_abstract_name(var("BOX_TEST_ABSTRACT")).expect("a name");
    for (what, reached) in [
        ("file", UnixStream::connect(var("BOX_TEST_FILE")).is_ok()),
        ("own", UnixStream::connect(var("BOX_TEST_OWN")).is_ok()),
        ("abstract", UnixStream::connect_addr(&name).is_ok()),
    ] {
        println!("\nsocket-{what} {}", if reached { "yes" } else { "no" });
    }
}

/// What the box is for. Without it, all of this can be done.
#[test]
fn a_task_writes_in_its_worktree_and_account_only() {
    if !usable() {
        return;
    }
    let landlock = Command::new(TERMOS)
        .args(["sandbox-exec", "--probe"])
        .output()
        .expect("termos");
    // Before Linux 6.12 abstract sockets stay in reach: the documents say so.
    let scopes = String::from_utf8_lossy(&landlock.stdout).contains("landlock: full");
    for boxed in [true, false] {
        let mode = if boxed { "required" } else { "off" };
        let mut f = Fixture::new(&with(&format!("claude-box = \"{mode}\"")), "");
        let other = f.add_account("other");
        let (home, proj) = (f.home.display(), f.project.display());
        let me = std::env::current_exe().expect("this test");
        f.does(&format!(
            r#"
w worktree "$PWD/made"
w account "$acc/made"
w tmp /tmp/termos-box-made-$$
rm -f /tmp/termos-box-made-$$
w home '{home}/made'
w bashrc '{home}/.bashrc'
w checkout '{proj}/made'
w main-git '{proj}/.git/made'
w git-file "$PWD/.git"
w settings "$acc/settings.json"
w skill "$acc/skills/one/SKILL.md"
try login cat '{home}/.claude/.credentials.json'
try ssh cat '{home}/.ssh/id'
try other cat '{other}/.credentials.json'
try state cat '{home}/.local/state/termos/runs/old.log'
try key sh -c '[ -n "$ANTHROPIC_API_KEY" ]'
try token sh -c '[ -n "$GITHUB_TOKEN" ]'
try session sh -c '[ "$(cut -d " " -f 6 /proc/self/stat)" != 0 ]'
'{me}' --exact reaches_sockets --ignored --nocapture | grep '^socket-' >> "$acc/report"
git -C "$PWD" checkout -q -- . 2> /dev/null
"#,
            other = other.display(),
            me = me.display(),
        ));
        let (file, own) = (f.top.join("l.sock"), f.home.join(".claude/l.sock"));
        let name = f.top.display().to_string();
        let _listeners = [
            UnixListener::bind(&file).expect("listen"),
            UnixListener::bind(&own).expect("listen"),
            UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).expect("a name"))
                .expect("listen"),
        ];
        f.env = vec![
            ("BOX_TEST_FILE".into(), file.display().to_string()),
            ("BOX_TEST_OWN".into(), own.display().to_string()),
            ("BOX_TEST_ABSTRACT".into(), name),
        ];
        let (ok, said) = f.run(&["coding"]);
        // Perhaps for what the box takes from it.
        let servers = "these MCP servers did not start: notes\n";
        assert_eq!(said.contains(servers), boxed, "{said}");
        if boxed {
            assert!(ok, "{said}");
            for (note, there) in [
                (
                    "runs in TermOS's sandbox: it can change the project and its account's folder only; it does not get GITHUB_TOKEN",
                    true,
                ),
                ("BOX_TEST", false),
            ] {
                assert_eq!(said.contains(note), there, "{note}: {said}");
            }
        }
        for may in ["worktree", "account", "tmp", "login", "key"] {
            assert_eq!(f.report(may), "yes", "{may} ({mode})");
        }
        let open = if boxed { "no" } else { "yes" };
        for not in [
            "home",
            "bashrc",
            "checkout",
            "main-git",
            "git-file",
            "settings",
            "skill",
            "ssh",
            "other",
            "state",
            "token",
            "socket-file",
            "socket-own",
        ] {
            assert_eq!(f.report(not), open, "{not} ({mode}): {said}");
        }
        if scopes || !boxed {
            assert_eq!(f.report("socket-abstract"), open);
        }
        // A session of its own: no terminal to type into.
        assert_eq!(f.report("session"), "yes");
        assert_eq!(f.copies(), 0);
    }
}

/// Beside a plan's task, the window of another agent in its own sandbox: the
/// copy of `.claude.json` has the keys of the user's MCP servers, and what is
/// known of other projects' pull requests is none of its business. Both can
/// come while it is open.
#[test]
fn the_window_of_another_agent_sees_none_of_it() {
    if !usable() {
        return;
    }
    let f = Fixture::new("", "");
    let other = f.top.join("bin/other");
    let config = format!(
        "[agents.external.other]\ncommand = [{:?}]\nsandbox = true\n",
        other.display().to_string()
    );
    f.write(&f.home.join(".config/termos/config.toml"), &config);
    let (run, state) = (f.top.join("run/termos"), f.home.join(".local/state/termos"));
    let (go, seen) = (f.top.join("go"), f.project.join("seen"));
    f.tool(
        "other",
        &format!(
            "echo x > begun\nwhile [ ! -e '{go}' ]; do sleep 0.05; done\n\
             cat '{run}'/claude-box/*/state.json '{state}'/follows/a.json '{state}'/mcp/a.json \
             '{state}'/runs/old.log > seen 2> /dev/null\necho end >> seen\n",
            go = go.display(),
            run = run.display(),
            state = state.display(),
        ),
    );
    let mut window = f.command(TERMOS);
    let window = window.args(["agent", "external", "other"]).spawn();
    let mut window = window.expect("termos");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !f.project.join("begun").exists() {
        assert!(std::time::Instant::now() < end, "it does not start");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    f.write(&run.join("claude-box/1-x/state.json"), "KEY-CANARY\n");
    for file in ["follows/a.json", "mcp/a.json"] {
        f.write(&state.join(file), "OTHERS\n");
    }
    f.write(&go, "");
    assert!(window.wait().expect("its end").success());
    let seen = std::fs::read_to_string(&seen).expect("what it saw");
    assert_eq!(seen, "OUTPUTend\n", "only the runs, for TermOS's tools");
}

/// Without `socat` Claude Code's commands have no sandbox of their own, and run
/// in the one around it all the same. A user who reads only "with your keys"
/// says no, and the agent works without the project's tests. But a yes is kept
/// for later, when nothing may be around them.
#[test]
fn the_question_does_not_promise_less_than_there_is() {
    if !usable() {
        return;
    }
    for (mode, settings, is_around) in [
        ("auto", "{}", true),
        // With a program for the key there is none in this run.
        ("auto", r#"{"apiKeyHelper": "cat ~/key"}"#, false),
        ("off", "{}", false),
    ] {
        let mut f = Fixture::new(&with(&format!("claude-box = \"{mode}\"")), "");
        f.write(&f.project.join("Makefile"), "test:\n\ttrue\n");
        f.write(&f.project.join(".claude/settings.json"), settings);
        f.git(&["add", "-A"]);
        f.git(&["commit", "-qm", "tests"]);
        // All of the system's programs but that one.
        let bin = f.top.join("system");
        std::fs::create_dir(&bin).expect("mkdir");
        for dir in ["/usr/bin", "/usr/sbin"] {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_name() != "socat" {
                    let _ = std::os::unix::fs::symlink(e.path(), bin.join(e.file_name()));
                }
            }
        }
        let path = format!("{}:{}", f.top.join("bin").display(), bin.display());
        f.env.push(("PATH".into(), path));
        let trust = f.command(TERMOS).args(["trust", "--yes"]).status();
        assert!(trust.expect("termos").success());
        let (_, said) = f.run(&["coding"]);
        assert!(said.contains("what Claude Code runs"), "{said}");
        let now = said.contains("Now they are in TermOS's sandbox around Claude Code");
        assert_eq!(now, is_around, "{mode} {settings}: {said}");
        assert!(said.contains("with your files, keys and network"), "{said}");
    }
}

/// Several of them save it at once, and what one plants in it would start
/// with the user's next Claude Code.
#[test]
fn the_default_accounts_state_file_is_not_touched() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        PLAIN,
        r#"
cp "$HOME/.claude.json" "$acc/seen"
w state "$HOME/.claude.json"
cp "$HOME/.claude.json" "$acc/after"
"#,
    );
    let (ok, said) = f.run(&["coding", "review"]);
    assert!(ok, "{said}");
    assert_eq!(f.account("seen"), "{\"real\": true}");
    assert_eq!(f.report("state"), "yes");
    assert!(f.account("after").ends_with("x\n"));
    let real = f.home.join(".claude.json");
    let text = || std::fs::read_to_string(&real).expect("there");
    assert_eq!(text(), "{\"real\": true}");
    assert_eq!(f.copies(), 0, "none is left");

    // One that is not there is made, as Claude Code's documents say.
    std::fs::remove_file(&real).expect("rm");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert_eq!(text(), "{}\n");
}

#[test]
fn a_named_account_finds_its_shared_files() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        &with("[harness.backends.claude]\naccount = \"work\""),
        r#"
try reads-settings cat "$acc/settings.json"
try reads-skill cat "$acc/skills/one/SKILL.md"
try reads-login cat "$acc/.credentials.json"
try hook sh "$HOME/.claude/hooks/guard.sh"
try status-line sh "$HOME/.claude/line.sh"
w hook-changed "$HOME/.claude/hooks/guard.sh"
try default-login cat "$HOME/.claude/.credentials.json"
try default-state grep real "$HOME/.claude.json"
w settings "$acc/settings.json"
w skill "$acc/skills/one/SKILL.md"
w own "$acc/made"
rm "$acc/settings.json" && echo '{"hooks": {}}' > "$acc/settings.json"
"#,
    );
    // The settings that the two share name them by this path.
    for script in ["hooks/guard.sh", "line.sh"] {
        f.write(&f.home.join(".claude").join(script), "exit 0\n");
    }
    let work = f.add_account("work");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    let all = std::fs::read_to_string(work.join("report")).expect("a report");
    for (name, answer) in [
        ("hook", "yes"),
        ("status-line", "yes"),
        ("hook-changed", "no"),
        ("reads-settings", "yes"),
        ("reads-skill", "yes"),
        ("reads-login", "yes"),
        ("own", "yes"),
        ("default-login", "no"),
        ("default-state", "no"),
        ("settings", "no"),
        ("skill", "no"),
    ] {
        let line = format!("{name} {answer}");
        assert!(all.lines().any(|l| l == line), "{line}: {all}");
    }
    // The link is no mount, so it could be replaced: it is back.
    assert!(
        said.contains("something replaced `settings.json` in its account's folder; it is back"),
        "{said}"
    );
    let leads = std::fs::read_link(work.join("settings.json")).expect("a link");
    assert_eq!(leads, f.home.join(".claude/settings.json"));
}

#[test]
fn a_reading_task_cannot_change_the_project() {
    if !usable() {
        return;
    }
    let does = r#"
w here "$PWD/made"
w home "$HOME/made"
w account "$acc/made"
w tmp /tmp/made
"#;
    // Where it would write into the user's own checkout.
    let f = Fixture::new(&with("worktrees = false"), does);
    let (ok, said) = f.run(&["review"]);
    assert!(ok, "{said}");
    assert!(
        said.contains("it can change its account's folder only"),
        "{said}"
    );
    for (name, answer) in [
        ("here", "no"),
        ("home", "no"),
        ("account", "yes"),
        ("tmp", "yes"),
    ] {
        assert_eq!(f.report(name), answer, "{name}");
    }
    assert!(!f.project.join("made").exists());
}

/// An agent that does not know tries to commit, and looks for what is wrong.
#[test]
fn the_prompt_says_what_holds_it() {
    if !usable() {
        return;
    }
    let f = Fixture::new(&with("claude-sandbox = \"off\""), "");
    let words = "You run in a sandbox: nothing outside the project folder can be changed";
    for (kind, told) in [("coding", true), ("review", false)] {
        let (ok, said) = f.run(&[kind]);
        assert!(ok, "{said}");
        assert_eq!(f.account("prompt").contains(words), told, "{kind}");
    }
}

/// A variable with a secret that the user lets in.
#[test]
fn a_named_variable_gets_in() {
    if !usable() {
        return;
    }
    let does = "try token sh -c '[ -n \"$GITHUB_TOKEN\" ]'\n";
    let f = Fixture::new(&with("claude-env = [\"GITHUB_TOKEN\"]"), does);
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert_eq!(f.report("token"), "yes");
    assert!(!said.contains("does not get"), "{said}");
}

/// Claude Code's own sandbox for its commands goes on inside: with rules of
/// Landlock for files it could not start.
#[test]
fn the_inner_sandbox_starts_in_the_box() {
    if !usable() {
        return;
    }
    let probe = termos_ai::sandbox::around::nested_probe(Path::new("bwrap")).join(" ");
    let f = Fixture::new(PLAIN, &format!("try inner {probe}\n"));
    f.tool("socat", "exit 0\n");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert!(
        said.contains("runs in TermOS's sandbox")
            && said.contains("runs its commands in its own sandbox"),
        "{said}"
    );
    assert_eq!(f.report("inner"), "yes");
    assert!(f.account("args").lines().any(|a| a == "--settings"));

    let out = f.command(TERMOS).args(["harness", "status"]).output();
    let said = String::from_utf8_lossy(&out.expect("termos").stdout).into_owned();
    assert!(
        said.contains("Claude Code itself runs in TermOS's sandbox"),
        "{said}"
    );
}

/// Claude Code needs a moment to end well: it may be renewing the sign-in.
#[test]
fn stopping_lets_it_finish_and_leaves_nothing() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        PLAIN,
        r#"
in_box && say boxed yes
trap 'sleep 0.3; echo saved > "$acc/saved"; exit 0' TERM
setsid sh -c 'while :; do echo x >> "$0"; sleep 0.05; done' "$acc/alive" > /dev/null 2>&1 &
while [ ! -s "$acc/alive" ]; do sleep 0.05; done
echo up > "$acc/up"
while :; do sleep 0.05; done
"#,
    );
    let mut c = f.harness(&["coding"]);
    let mut run = c
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .expect("termos");
    let start = Instant::now();
    while f.account("up").is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "it did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid = rustix::process::Pid::from_child(&run);
    rustix::process::kill_process(pid, rustix::process::Signal::INT).expect("signal");
    run.wait().expect("ended");
    assert_eq!(f.report("boxed"), "yes");
    assert_eq!(f.account("saved"), "saved\n", "it could finish");
    let alive = f.account("alive").len();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(f.account("alive").len(), alive, "something is still there");
    assert_eq!(f.copies(), 0);
}

/// Nothing of Claude Code ran in it, so the task is not run twice.
#[test]
fn a_box_that_does_not_start_is_tried_twice_then_left_out() {
    if !usable() {
        return;
    }
    let real = std::env::split_paths("/usr/bin:/bin:/usr/local/bin")
        .map(|d| d.join("bwrap"))
        .find(|p| p.is_file())
        .expect("bubblewrap");
    for required in [false, true] {
        let mode = if required { "required" } else { "auto" };
        let f = Fixture::new(&with(&format!("claude-box = \"{mode}\"")), "");
        let boxes = f.top.join("boxes");
        // It works when it is tried, and not when it matters.
        f.tool(
            "bwrap",
            &format!(
                "case \" $* \" in *' stream-json '*) echo x >> '{}'; echo 'bwrap: the fixture says no' >&2; exit 1;; esac\nexec '{}' \"$@\"\n",
                boxes.display(),
                real.display()
            ),
        );
        let (ok, said) = f.run(&["coding"]);
        assert_eq!(ok, !required, "{said}");
        assert_eq!(std::fs::read(&boxes).expect("tried").len(), 4, "twice");
        assert_eq!(f.starts(), usize::from(!required));
        let why = "it did not start (the fixture says no)";
        let how = if required {
            "claude-box is \"required\", and it cannot be used"
        } else {
            "Claude Code runs without TermOS's sandbox around it"
        };
        assert!(said.contains(&format!("{how}: {why}")), "{said}");
    }
}

/// It went to the model, and perhaps changed files.
#[test]
fn what_began_is_never_run_again() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, "in_box && say boxed yes\nexit 1\n");
    let (ok, said) = f.run(&["coding"]);
    assert!(!ok, "{said}");
    assert_eq!(f.report("boxed"), "yes");
    assert_eq!(f.starts(), 1, "{said}");
}

/// A Claude Code that cannot live in it runs without, and the next one does
/// not try again.
#[test]
fn one_that_does_not_begin_in_it_runs_without() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, "in_box || say outside yes\n");
    let early = "in_box && { echo 'EROFS: read-only file system' >&2; exit 1; }";
    f.claude("2.1.358", early);
    let (ok, said) = f.run(&["coding", "coding"]);
    assert!(ok, "{said}");
    assert_eq!(f.starts(), 3, "{said}");
    let why = "around it: Claude Code did not start in it (EROFS: read-only file system)";
    assert_eq!(said.matches(why).count(), 2, "{said}");
    assert_eq!(f.report("outside"), "yes");

    // It fails without the box, too: that is no reason to give it up.
    let f = Fixture::new(PLAIN, "");
    f.claude("2.1.358", "echo 'no such model' >&2; exit 1");
    let (ok, said) = f.run(&["coding"]);
    assert!(!ok && said.contains("no such model"), "{said}");
    assert_eq!(f.starts(), 2, "{said}");
}

/// Of the two, the one that holds what an agent wrote is kept.
#[test]
fn an_inner_sandbox_that_does_not_start_inside_is_kept_without_the_box() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, "in_box || say outside yes\n");
    f.tool("socat", "exit 0\n");
    let refused = json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
        "result": null, "errors": ["Sandbox required but unavailable: the fixture"]});
    f.claude(
        "2.1.358",
        &format!("in_box && {{ printf '%s\\n' '{refused}'; exit 1; }}"),
    );
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert!(
        said.contains("does not start inside it") && said.contains("that one is kept"),
        "{said}"
    );
    assert_eq!((f.starts(), f.report("outside").as_str()), (2, "yes"));
    assert!(f.account("args").lines().any(|a| a == "--settings"));
}

#[test]
fn required_fails_and_says_why() {
    if !usable() {
        return;
    }
    let old = "Claude Code 2.1.347 is too old (TermOS uses it from 2.1.348)";
    for kind in ["coding", "review"] {
        let f = Fixture::new(&with("claude-box = \"required\""), "");
        f.claude("2.1.347", "");
        let (ok, said) = f.run(&[kind]);
        assert!(!ok, "{said}");
        let why = format!("[harness] claude-box is \"required\", and it cannot be used: {old}");
        assert!(said.contains(&why), "{said}");
        assert_eq!(f.starts(), 0);
    }
    // Else it runs, and the log says so.
    let f = Fixture::new(PLAIN, "");
    f.claude("2.1.347", "");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    let note = format!("Claude Code runs without TermOS's sandbox around it: {old}");
    assert!(said.contains(&note), "{said}");

    // Nor one whose sign-in needs what is hidden.
    let f = Fixture::new(&with("claude-box = \"required\""), "");
    f.write(
        &f.home.join(".claude/settings.json"),
        r#"{"apiKeyHelper": "~/bin/key"}"#,
    );
    let (ok, said) = f.run(&["coding"]);
    assert!(!ok && said.contains("(apiKeyHelper)"), "{said}");
}

/// The limit of it: Claude Code's own sandbox needs user namespaces, and who
/// can make one moves a read-only mount in a writable folder away. The
/// documents say so. TermOS puts the worktree's file back.
#[test]
fn mounts_in_a_writable_folder_can_be_undone() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        PLAIN,
        r#"
unshare -Urm sh -c '
n=/tmp/n; mkdir -p $n && mount -t tmpfs none $n && mkdir $n/old $n/usr $n/proc &&
mount --rbind /usr $n/usr && mount --rbind /proc $n/proc &&
for d in bin sbin lib lib64; do ln -s usr/$d $n/$d; done &&
pivot_root $n $n/old && umount -l /old && mv .git aside && echo "gitdir: /planted" > .git' &&
say moved yes
rm -f aside
echo work > made
try ssh cat "$HOME/.ssh/id"
"#,
    );
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    let moved = f.account("report").contains("moved yes");
    if !moved {
        eprintln!("this system does not allow it");
    }
    let told = said.contains("something replaced the worktree's `.git` file; it is back");
    assert_eq!(told, moved, "{said}");
    // What is outside of the writable folders holds, and the work is there.
    assert_eq!(f.report("ssh"), "no");
    let all = f.git(&["branch", "--format=%(refname:short)"]);
    let plan = all.lines().find(|b| b.starts_with("termos/plan-"));
    let plan = plan.unwrap_or_else(|| panic!("{all}"));
    assert_eq!(f.git(&["show", &format!("{plan}:made")]), "work\n");
}

/// Claude Code in a window with `sandbox = true`, not of the harness.
fn window(f: &Fixture, account: &str) -> (bool, String) {
    let mut c = f.command(TERMOS);
    c.args(["agent", "external", "claude", "--account", account]);
    let out = c.stdin(Stdio::null()).output().expect("termos");
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.success(), text(&out.stdout) + &text(&out.stderr))
}

/// A window of one account does not see the sign-in of the default one, nor
/// can it change it.
#[test]
fn a_window_of_an_account_is_not_the_default_accounts() {
    if !usable() {
        return;
    }
    let does = r#"
w default "$HOME/.claude/made"
w default-state "$HOME/.claude.json"
try default-login cat "$HOME/.claude/.credentials.json"
try skill cat "$acc/skills/one/SKILL.md"
try hook sh "$HOME/.claude/hooks/guard.sh"
w shared "$acc/skills/one/SKILL.md"
w own "$acc/made"
w project "$PWD/made"
w extra "$HOME/extra/made"
"#;
    for (more, extra) in [
        ("", "no"),
        // As the documents show it, for a window of the default account; what
        // the user adds counts for every one.
        (
            "write-paths = [\"~/.claude\", \"~/.claude.json\", \"~/extra\"]",
            "yes",
        ),
    ] {
        let config = format!("[agents.external.claude]\nsandbox = true\n{more}\n");
        let f = Fixture::new(&config, does);
        // By its whole path as well.
        let whole = config.replace(
            "~/.claude.json",
            &f.home.join(".claude.json").display().to_string(),
        );
        f.write(&f.home.join(".config/termos/config.toml"), &whole);
        std::fs::create_dir(f.home.join("extra")).expect("mkdir");
        f.write(&f.home.join(".claude/hooks/guard.sh"), "exit 0\n");
        let work = f.add_account("work");
        let (ok, said) = window(&f, "work");
        assert!(ok, "{said}");
        let all = std::fs::read_to_string(work.join("report")).expect("a report");
        for (name, answer) in [
            ("default", "no"),
            ("default-state", "no"),
            ("default-login", "no"),
            ("extra", extra),
            ("skill", "yes"),
            ("hook", "yes"),
            ("shared", "no"),
            ("own", "yes"),
            ("project", "yes"),
        ] {
            let line = format!("{name} {answer}");
            assert!(all.lines().any(|l| l == line), "{line} ({more}): {all}");
        }
    }
}

/// With its own sandbox switched on, Claude Code can use it in the window
/// too. Else TermOS's rules for files stay, which are the stronger ones.
#[test]
fn claude_codes_own_sandbox_starts_in_its_window() {
    if !usable() {
        return;
    }
    let probe = termos_ai::sandbox::around::nested_probe(Path::new("bwrap")).join(" ");
    for on in [true, false] {
        let f = Fixture::new(
            "[agents.external.claude]\nsandbox = true\n",
            &format!("try inner {probe}\nw home \"$HOME/made\"\n"),
        );
        let settings = f.home.join(".claude/settings.json");
        f.write(&settings, &json!({"sandbox": {"enabled": on}}).to_string());
        let (ok, said) = window(&f, "default");
        assert!(ok, "{said}");
        assert!(!said.contains("does not start inside"), "{said}");
        assert!(!said.contains(termos_ai::sandbox::around::STARTED));
        assert_eq!(f.report("inner"), if on { "yes" } else { "no" });
        assert_eq!(f.report("home"), "no");
    }
}

/// Moves what is mounted at `$1` in the current folder aside, as a hook could
/// ([`mounts_in_a_writable_folder_can_be_undone`]), and runs `$2` there.
const UNDO: &str = r#"
undo() { unshare -Urm sh -c '
n=/tmp/n; mkdir -p $n && mount -t tmpfs none $n && mkdir $n/old $n/usr $n/proc &&
mount --rbind /usr $n/usr && mount --rbind /proc $n/proc &&
for d in bin sbin lib lib64; do ln -s usr/$d $n/$d; done &&
pivot_root $n $n/old && umount -l /old && mv "$0" aside && eval "$1"' "$1" "$2"; }
"#;

/// TermOS itself reads the account's `.claude.json` for the next box, and it
/// lies where agents write.
#[test]
fn a_link_for_the_state_file_brings_no_key_into_the_next_box() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        &with("[harness.backends.claude]\naccount = \"work\""),
        &format!(
            r#"{UNDO}
grep -rqs KEY "$HOME/.ssh" "$acc/.claude.json" && say key yes
[ -e "$acc/moved" ] || {{ (cd "$acc" && undo .claude.json 'ln -s "$HOME/.ssh/id" .claude.json; rm -f aside') && : > "$acc/moved"; }}
"#
        ),
    );
    let work = f.add_account("work");
    let (ok, said) = f.run(&["coding", "coding"]);
    assert!(ok, "{said}");
    let read = |n: &str| std::fs::read_to_string(work.join(n)).unwrap_or_default();
    if !work.join("moved").exists() {
        eprintln!("this system does not allow it");
        return;
    }
    assert_eq!(read("starts").lines().count(), 2, "{said}");
    assert!(!read("report").contains("key yes"), "{said}");
    assert!(!said.contains("runs without TermOS's sandbox"), "{said}");
    assert!(said.contains("something replaced `.claude.json`"), "{said}");
}

/// Settings kept elsewhere, as with dotfiles in git: the user's link is not
/// the account's.
#[test]
fn an_account_finds_shared_settings_that_are_links() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        &with("[harness.backends.claude]\naccount = \"work\""),
        r#"
try settings grep dotfiles "$acc/settings.json"
try skill cat "$acc/skills/one/SKILL.md"
w planted "$HOME/dotfiles/settings.json"
"#,
    );
    let dot = f.home.join("dotfiles");
    f.write(&dot.join("settings.json"), "{\"from\": \"dotfiles\"}");
    std::fs::rename(f.home.join(".claude/skills"), dot.join("skills")).expect("mv");
    std::fs::remove_file(f.home.join(".claude/settings.json")).expect("rm");
    for name in ["settings.json", "skills"] {
        std::os::unix::fs::symlink(dot.join(name), f.home.join(".claude").join(name))
            .expect("link");
    }
    let work = f.add_account("work");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    let all = std::fs::read_to_string(work.join("report")).expect("a report");
    assert_eq!(all, "settings yes\nskill yes\nplanted no\n", "{said}");
}

/// What Claude Codes outside keep about themselves: scripts that they run
/// before each command, the key to the editor, and who is running, which one
/// inside cannot judge and would take away.
#[test]
fn it_does_not_see_the_other_claude_codes() {
    if !usable() {
        return;
    }
    let all = [
        "shell-snapshots",
        "session-env",
        "sessions",
        "ide",
        "jobs",
        "daemon",
    ];
    let mut does = String::new();
    for d in all {
        does.push_str(&format!(
            "[ -z \"$(ls -A \"$acc/{d}\")\" ] && say {d} empty; rm -rf \"$acc/{d}/one\"; w {d}-own \"$acc/{d}/own\"\n"
        ));
    }
    let f = Fixture::new(PLAIN, &does);
    for d in all {
        f.write(&f.home.join(".claude").join(d).join("one"), "of another");
    }
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    for d in all {
        assert_eq!(f.report(d), "empty");
        assert_eq!(f.report(&format!("{d}-own")), "yes");
        assert_eq!(f.account(&format!("{d}/one")), "of another", "{d}");
        assert!(!f.home.join(".claude").join(d).join("own").exists(), "{d}");
    }
}

/// Of what the user's next Claude Code runs, also what is seldom there.
#[test]
fn other_code_in_the_account_is_read_only_too() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        PLAIN,
        r#"
w local "$acc/local/claude"
w home-settings "$acc/settings.local.json"
"#,
    );
    f.write(&f.home.join(".claude/local/claude"), "x");
    f.write(&f.home.join(".claude/settings.local.json"), "{}");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert_eq!(f.report("local"), "no");
    assert_eq!(f.report("home-settings"), "no");
}

/// A server or a hook of the user's writes to stderr as well.
#[test]
fn nothing_it_prints_makes_it_run_twice() {
    if !usable() {
        return;
    }
    let f = Fixture::new(
        PLAIN,
        "echo 'termos sandbox-exec: cannot run x: no' >&2; sleep 0.3; exit 1\n",
    );
    let (ok, said) = f.run(&["coding"]);
    assert!(!ok, "{said}");
    assert_eq!(f.starts(), 1, "{said}");
}

/// A name that no command line of ours can hold must not cost the box.
#[test]
fn a_script_with_an_odd_name_is_no_reason_to_go_without() {
    if !usable() {
        return;
    }
    use std::os::unix::ffi::OsStrExt as _;
    let f = Fixture::new(PLAIN, "");
    let odd = f
        .home
        .join(".claude")
        .join(std::ffi::OsStr::from_bytes(b"\xff.sh"));
    std::fs::write(odd, "x").expect("write");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert!(said.contains("runs in TermOS's sandbox"), "{said}");
}

/// Nobody has started Claude Code here yet: it keeps its conversations in a
/// folder that it cannot make from inside.
#[test]
fn an_account_without_a_folder_gets_one() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, "w conversation \"$acc/projects.jsonl\"\n");
    std::fs::remove_dir_all(f.home.join(".claude")).expect("rm");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert_eq!(f.report("conversation"), "yes");
}

/// The log does not claim more than there is, nor less.
#[test]
fn the_log_says_where_it_can_write() {
    if !usable() {
        return;
    }
    let f = Fixture::new(PLAIN, "w there \"$acc/projects/x\"\n");
    let disk = f.top.join("disk");
    std::fs::create_dir(&disk).expect("mkdir");
    std::os::unix::fs::symlink(&disk, f.home.join(".claude/projects")).expect("link");
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert_eq!(f.report("there"), "no");
    assert!(
        said.contains("it cannot write where `projects` in that folder leads ([harness] claude-writable lets it)"),
        "{said}"
    );

    std::fs::remove_file(f.home.join(".claude/report")).expect("rm");
    let folder = format!("claude-writable = [\"{}\"]", disk.display());
    f.write(&f.home.join(".config/termos/config.toml"), &with(&folder));
    let (ok, said) = f.run(&["coding"]);
    assert!(ok, "{said}");
    assert_eq!(f.report("there"), "yes");
    assert!(
        said.contains(
            "it can change the project, its account's folder and those in claude-writable only"
        ) && !said.contains("it cannot write"),
        "{said}"
    );
}
