// SPDX-License-Identifier: GPL-3.0-or-later
//! How the harness runs the CLIs (M14d): going on in a session, what is
//! counted then, and the sandbox that Claude Code runs a task's commands
//! in. The CLIs are stand-ins: shell scripts that keep what they were given
//! and print what a file says, so Unix only.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_ai::agent::SecretSlot;
use termos_core::config::Config;
use termos_core::config::agents::{SandboxMode, SecretStoreKind};
use termos_core::config::harness::BackendKind;
use termos_harness::backends::{
    self, ApiContext, Attempt, Outcome, Program, Programs, Progress, Resume, Sandboxed,
};
use termos_harness::claude_sandbox::{self, Wanted};
use termos_harness::events::Tokens;
use termos_harness::plan::Plan;
use termos_harness::route;
use termos_harness::runner::{Context, Harness, Phase, RunView, TaskState};

fn script(path: &Path, body: &str) {
    // Written by a short-lived `sh`: see tests/runner.rs.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("sh");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("#!/bin/sh\n{body}").as_bytes())
        .expect("write");
    assert!(child.wait().expect("sh").success());
}

/// A folder with the stand-ins, and what they were given.
struct Bin {
    dir: PathBuf,
    /// What Claude Code's sandbox needs: not where the project is, or its
    /// commands could change it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    tools: tempfile::TempDir,
    program: Program,
    /// The accounts that were asked for.
    asked: Mutex<Vec<Option<String>>>,
}

impl Programs for Bin {
    fn cli(&self, kind: BackendKind, account: Option<&str>) -> Result<Program, String> {
        self.asked
            .lock()
            .expect("lock")
            .push(account.map(str::to_owned));
        let name = match kind {
            BackendKind::Claude => "claude",
            BackendKind::Codex => "codex",
            BackendKind::Api => return Err("not a CLI".into()),
        };
        Ok(Program {
            path: self.dir.join(name),
            account: Some(account.unwrap_or("default").to_owned()),
            ..self.program.clone()
        })
    }
}

impl Bin {
    /// `claude` and `codex`: the nth start prints `answer-<n>` (after
    /// `do-<n>`, a shell script) and exits with `exit-<n>`. With a sandbox
    /// that works.
    fn new(dir: &Path) -> Self {
        let dir = dir.join("bin");
        std::fs::create_dir_all(&dir).expect("bin");
        for name in ["claude", "codex"] {
            script(
                &dir.join(name),
                r#"dir="$(dirname "$0")"
if [ "$1" = --version ]; then echo asked >> "$dir/versions"; cat "$dir/version"; exit; fi
n=$(($(cat "$dir/n" 2>/dev/null || echo 0) + 1))
echo $n > "$dir/n"
cat > "$dir/prompt-$n"
printf '%s\n' "$@" > "$dir/args-$n"
env > "$dir/env-$n"
[ -f "$dir/early-$n" ] && cat "$dir/early-$n"
[ -f "$dir/do-$n" ] && . "$dir/do-$n"
cat "$dir/answer-$n"
exit "$(cat "$dir/exit-$n" 2>/dev/null || echo 0)"
"#,
            );
        }
        let tools = tempfile::tempdir().expect("tempdir");
        for name in ["bwrap", "socat"] {
            script(&tools.path().join(name), "exit 0\n");
        }
        let path = [
            tools.path().into(),
            dir.clone(),
            "/usr/bin".into(),
            "/bin".into(),
        ];
        let path = std::env::join_paths(path).expect("PATH");
        Self {
            program: Program {
                env: vec![("PATH".into(), path.to_string_lossy().into_owned())],
                version: Some("2.1.358".into()),
                config_dir: Some(dir.join("account")),
                ..Program::default()
            },
            dir,
            tools,
            asked: Mutex::new(Vec::new()),
        }
    }

    /// Without what Claude Code's sandbox needs. (Not by a missing `socat`:
    /// this machine can have one.)
    fn no_sandbox(mut self) -> Self {
        self.program.version = Some("2.1.324".into());
        self
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.dir.join(name), text).expect("write");
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    fn args(&self, n: usize) -> Vec<String> {
        self.read(&format!("args-{n}"))
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The word after `flag`.
    fn flag(&self, n: usize, flag: &str) -> Option<String> {
        let args = self.args(n);
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1).cloned()
    }

    fn settings(&self, n: usize) -> Value {
        let text = self
            .flag(n, "--settings")
            .unwrap_or_else(|| panic!("{:?}", self.args(n)));
        serde_json::from_str(&text).expect("JSON")
    }

    fn starts(&self) -> usize {
        self.read("n").trim().parse().unwrap_or(0)
    }

    /// Runs `a`; its outcome, and what TermOS said on the way.
    fn run(&self, a: &Attempt) -> (Outcome, String) {
        run(a, self, None)
    }
}

fn run(a: &Attempt, programs: &dyn Programs, api: Option<&ApiContext>) -> (Outcome, String) {
    let (out, notes, _) = run_seen(a, programs, api);
    (out, notes)
}

/// The same, and how many calls of tools were shown.
fn run_seen(
    a: &Attempt,
    programs: &dyn Programs,
    api: Option<&ApiContext>,
) -> (Outcome, String, usize) {
    let notes = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&notes);
    let tools = Arc::new(AtomicUsize::new(0));
    let shown = Arc::clone(&tools);
    let (_never, stop) = tokio::sync::watch::channel(false);
    let out = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(backends::run(
            a,
            programs,
            api,
            Arc::new(move |p| match p {
                Progress::Note(t) => kept.lock().expect("lock").push(t),
                Progress::Tool { .. } => {
                    shown.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }),
            stop,
        ));
    let notes = notes.lock().expect("lock").join("\n");
    (out, notes, tools.load(Ordering::SeqCst))
}

fn config(toml: &str) -> Config {
    let mut c = Config::parse(toml, Path::new("config.toml")).expect("config");
    // The stand-ins here read their task to the end of their input. Those that
    // can be talked with are in `live.rs`.
    c.harness.talk = false;
    c
}

/// A task that changes files, for the backend named `name`.
fn attempt(name: &str, config: &Config, project: &Path) -> Attempt {
    Attempt {
        line: None,
        door: None,
        kept: None,
        choice: route::Choice {
            backend: route::backends(config)
                .into_iter()
                .find(|b| b.name == name)
                .expect("backend"),
            model: Some("fixture".into()),
        },
        prompt: "do it".into(),
        writes: true,
        project: project.to_owned(),
        commands: vec!["make fmt".into()],
        project_commands: vec!["cargo test".into(), "cargo test *".into()],
        unsandboxed_commands: false,
        claude_sandbox: Wanted::of(&config.harness),
        claude_box: termos_harness::claude_box::Wanted::of(&config.harness),
        trusted: false,
        rules: None,
        resume: None,
        timeout: Duration::from_secs(30),
    }
}

fn claude(project: &Path) -> Attempt {
    attempt("claude", &config(""), project)
}

fn codex(project: &Path) -> Attempt {
    attempt("codex", &config(""), project)
}

const INSTEAD: &str = "the whole task again";

fn resume(session: &str) -> Resume {
    Resume {
        session: session.into(),
        account: Some("work".into()),
        tokens: Tokens::default(),
        cost: None,
        instead: INSTEAD.into(),
    }
}

/// What Claude Code prints when it is done.
fn done(text: &str, cost: f64) -> String {
    format!(
        "{}\n{}\n",
        json!({"type": "system", "subtype": "init", "session_id": "cs-1", "model": "fixture"}),
        json!({"type": "result", "subtype": "success", "is_error": false, "result": text,
            "total_cost_usd": cost, "usage": {"input_tokens": 10, "output_tokens": 5}})
    )
}

/// What it prints when it does not start.
fn refused(why: &str) -> String {
    format!(
        "{}\n",
        json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
            "result": null, "errors": [why]})
    )
}

/// What Codex prints, with the tokens of its whole session.
fn turn(session: &str, input: u64, cached: u64, output: u64) -> String {
    [
        json!({"type": "thread.started", "thread_id": session}),
        json!({"type": "item.completed", "item": {"type": "agent_message", "text": "fixed"}}),
        json!({"type": "turn.completed", "usage": {"input_tokens": input,
            "cached_input_tokens": cached, "output_tokens": output}}),
    ]
    .map(|v| format!("{v}\n"))
    .concat()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=A", "-c", "user.email=a@b.test"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository in `dir/main`, and a worktree of it in `dir/task`.
fn repository(dir: &Path) -> (PathBuf, PathBuf) {
    let dir = dir.canonicalize().expect("path");
    let (main, task) = (dir.join("main"), dir.join("task"));
    std::fs::create_dir_all(&main).expect("mkdir");
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join("a.txt"), "a\n").expect("w");
    std::fs::write(main.join(".gitignore"), "out/\n").expect("w");
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "first"]);
    let to = task.display().to_string();
    git(&main, &["worktree", "add", "-q", "-b", "task", &to]);
    (main, task)
}

// ------------------------------------------------------------- sessions

/// A session keeps no flag, so a resumed run gets them all, the sandbox
/// too, and runs as the account that has the session.
#[test]
fn a_resumed_claude_code_gets_every_flag_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let mut a = claude(dir.path());
    bin.write("answer-1", &done("first", 0.01));
    let (out, _) = bin.run(&a);
    assert!(out.ok, "{out:?}");
    assert_eq!(out.account.as_deref(), Some("default"), "always named");

    a.prompt = "the tests failed".into();
    a.resume = out.resume(INSTEAD.into());
    bin.write("answer-2", &done("second", 0.03));
    let (out, notes) = bin.run(&a);
    assert!(out.ok, "{out:?}");
    assert_eq!(bin.starts(), 2, "{notes}");
    assert_eq!(bin.flag(2, "--resume").as_deref(), Some("cs-1"));
    let rest: Vec<String> = bin
        .args(2)
        .into_iter()
        .filter(|x| x != "--resume" && x != "cs-1")
        .collect();
    assert_eq!(rest, bin.args(1));
    for flag in ["--settings", "--permission-mode", "--setting-sources"] {
        assert!(rest.iter().any(|x| x == flag), "{flag}: {rest:?}");
    }
    assert!(rest.contains(&"Bash(cargo test:*)".to_owned()));
    assert_eq!(bin.read("prompt-2"), "the tests failed");
    // The account in use may be another one by now.
    let asked = bin.asked.lock().expect("lock").clone();
    assert_eq!(asked.last(), Some(&Some("default".to_owned())));

    // Tokens are of each run, the estimate is of the session.
    assert_eq!(out.tokens.total(), 15);
    assert_eq!(out.session_tokens.total(), 30);
    assert_eq!(out.estimate, Some(0.03));
    assert_eq!(out.cost, None);
}

#[test]
fn an_unknown_session_starts_a_new_one_with_the_whole_task() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let mut a = claude(dir.path());
    a.resume = Some(resume("s-gone"));
    bin.write("answer-1", &refused("No conversation found: s-gone"));
    bin.write("exit-1", "1");
    bin.write("answer-2", &done("new", 0.01));
    let (out, notes) = bin.run(&a);
    assert!(out.ok, "{out:?}");
    assert_eq!(bin.starts(), 2);
    assert_eq!(bin.flag(1, "--resume").as_deref(), Some("s-gone"));
    assert_eq!(bin.flag(2, "--resume"), None);
    assert!(bin.read("prompt-2").starts_with(INSTEAD));
    assert!(
        notes.contains("a new one") && notes.contains("No conversation found"),
        "{notes}"
    );
    assert_eq!(out.session.as_deref(), Some("cs-1"));
    assert_eq!(out.account.as_deref(), Some("work"));

    // An id that is an option never reaches a command line.
    let bin = Bin::new(&dir.path().join("2"));
    a.resume = Some(resume("--dangerously"));
    bin.write("answer-1", &done("new", 0.01));
    let (out, notes) = bin.run(&a);
    assert!(out.ok && notes.contains("a new one"), "{notes}");
    assert!(!bin.read("args-1").contains("--dangerously"));

    // A limit is one for a new session as well.
    let bin = Bin::new(&dir.path().join("3"));
    a.resume = Some(resume("s-1"));
    bin.write("answer-1", &refused("You've hit your weekly limit"));
    let (out, _) = bin.run(&a);
    assert!(out.limit && bin.starts() == 1, "{out:?}");
    assert_eq!(out.session.as_deref(), Some("s-1"), "still there later");
}

/// Codex begins a new session without a word when it does not find the one
/// it is given: it has the short prompt then, and would work on nothing.
#[test]
fn codex_is_stopped_when_it_begins_another_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let mut a = codex(dir.path());
    a.prompt = "the tests failed".into();
    a.resume = Some(resume("th-gone"));
    let started = json!({"type": "thread.started", "thread_id": "th-new"}).to_string();
    bin.write("early-1", &format!("{started}\n"));
    bin.write("do-1", "sleep 60; echo late > late\n");
    bin.write("answer-1", "");
    bin.write("answer-2", &turn("th-2", 100, 40, 7));
    let start = Instant::now();
    let (out, notes) = bin.run(&a);
    assert!(start.elapsed() < Duration::from_secs(20));
    assert!(out.ok, "{out:?}");
    assert_eq!(bin.starts(), 2);
    assert!(notes.contains("it began another one"), "{notes}");
    assert!(!bin.args(2).contains(&"resume".to_owned()));
    assert_eq!(bin.read("prompt-2"), INSTEAD);
    assert_eq!(out.session.as_deref(), Some("th-2"));
    assert!(!dir.path().join("late").exists());

    // The flags of the first try, in the order Codex reads them.
    let args = bin.args(1);
    let at = |f: &str| args.iter().position(|a| a == f).expect("a flag");
    assert!(at("--sandbox") < at("resume") && at("--cd") < at("resume"));
    assert_eq!(args[at("resume")..], ["resume", "th-gone", "-"]);
}

/// A lost connection is no lost session: the work so far stays in it.
#[test]
fn a_session_that_was_found_is_not_begun_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let mut a = codex(dir.path());
    a.resume = Some(resume("th-1"));
    let lines = [
        json!({"type": "thread.started", "thread_id": "TH-1"}),
        json!({"type": "turn.failed", "error": {"message": "stream disconnected"}}),
    ]
    .map(|v| format!("{v}\n"));
    bin.write("answer-1", &lines.concat());
    bin.write("exit-1", "1");
    let (out, notes) = bin.run(&a);
    assert!(!out.ok && notes.is_empty(), "{out:?} {notes}");
    assert_eq!(
        (bin.starts(), out.text.as_str()),
        (1, "stream disconnected")
    );
}

/// The same for Claude Code, which names its session first.
#[test]
fn a_claude_code_session_that_was_found_is_not_begun_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let mut a = claude(dir.path());
    a.resume = Some(resume("cs-1"));
    let init = json!({"type": "system", "subtype": "init", "session_id": "cs-1"});
    bin.write(
        "answer-1",
        &format!("{init}\n{}", refused("API Error: Connection error.")),
    );
    bin.write("exit-1", "1");
    bin.write("answer-2", &done("new", 0.01));
    let (out, notes) = bin.run(&a);
    assert_eq!(bin.starts(), 1, "{notes}");
    assert_eq!(out.session.as_deref(), Some("cs-1"));

    // It can name the session before it looks for it.
    let bin = Bin::new(&dir.path().join("2"));
    bin.write(
        "answer-1",
        &format!("{init}\n{}", refused("No conversation found: cs-1")),
    );
    bin.write("answer-2", &done("new", 0.01));
    let (out, _) = bin.run(&a);
    assert!(out.ok && bin.starts() == 2, "{out:?}");
}

/// Codex counts over a whole session.
#[test]
fn tokens_of_a_resumed_codex_are_not_counted_twice() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let mut a = codex(dir.path());
    let mut sum = Tokens::default();
    // The last one has begun to count again.
    for (n, (input, cached, output)) in [(100, 40, 7), (260, 140, 12), (30, 10, 14)]
        .into_iter()
        .enumerate()
    {
        bin.write(
            &format!("answer-{}", n + 1),
            &turn("th-1", input, cached, output),
        );
        let (out, notes) = bin.run(&a);
        assert!(out.ok && notes.is_empty(), "{out:?} {notes}");
        sum.add(out.tokens);
        a.resume = out.resume(INSTEAD.into());
        if n == 1 {
            assert_eq!(sum.total(), 272, "as Codex counts them");
            assert_eq!((sum.input, sum.cache_read, sum.output), (120, 140, 12));
        }
    }
    assert_eq!(bin.starts(), 3);
    assert_eq!((sum.input, sum.cache_read, sum.output), (120, 140, 14));
}

// -------------------------------------------------------------- sandbox

#[test]
fn claude_codes_commands_run_in_its_sandbox() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (main, task) = repository(dir.path());
    let hidden = dir.path().canonicalize().expect("path").join("other");
    let cache = hidden.with_file_name("cache");
    for d in [&hidden, &cache] {
        std::fs::create_dir_all(d).expect("mkdir");
    }
    let mut bin = Bin::new(dir.path());
    bin.program.hide = vec![hidden.clone()];
    bin.program
        .env
        .push((claude_sandbox::SCRUB.into(), "1".into()));
    let mut a = claude(&task);
    a.claude_sandbox.hosts = vec!["registry.example.com".into()];
    a.claude_sandbox.writable = vec![cache.clone(), dir.path().join("nowhere")];
    bin.write("answer-1", &done("ok", 0.0));
    let (out, notes) = bin.run(&a);
    assert!(out.ok, "{out:?}");

    let s = &bin.settings(1)["sandbox"];
    // Without each of these commands can run outside.
    for (key, value) in [
        ("/enabled", true),
        ("/failIfUnavailable", true),
        ("/allowUnsandboxedCommands", false),
        ("/autoAllowBashIfSandboxed", false),
        ("/filesystem/disabled", false),
        ("/network/strictAllowlist", true),
    ] {
        assert_eq!(s.pointer(key), Some(&json!(value)), "{key}: {s}");
    }
    assert_eq!(
        s["filesystem"]["denyWrite"],
        json!([task.join(".git"), main.join(".git")])
    );
    assert_eq!(s["filesystem"]["allowWrite"], json!([cache]));
    assert_eq!(
        s["network"]["allowedDomains"],
        json!(["registry.example.com"])
    );
    assert_eq!(
        s["credentials"]["files"],
        json!([{"path": hidden, "mode": "deny"}])
    );
    let vars = s["credentials"]["envVars"].as_array().expect("a list");
    assert!(vars.contains(&json!({"name": "ANTHROPIC_API_KEY", "mode": "deny"})));

    let args = bin.args(1);
    assert!(args.contains(&"Bash(cargo test:*)".to_owned()), "{args:?}");
    assert!(args.contains(&"Bash(make fmt)".to_owned()), "{args:?}");
    assert!(!bin.read("env-1").contains(claude_sandbox::SCRUB));
    assert!(bin.read("prompt-1").contains("registry.example.com"));
    assert!(
        notes.contains("in its own sandbox") && notes.contains("nowhere"),
        "{notes}"
    );
    assert_eq!(backends::sandboxed(&a, &bin, None), Sandboxed::Yes);

    // A task that only reads has no commands to keep anywhere.
    a.writes = false;
    bin.write("answer-2", &done("ok", 0.0));
    let (_, notes) = bin.run(&a);
    assert!(notes.is_empty() && !bin.args(2).contains(&"--settings".to_owned()));
}

/// Through TermOS's MCP server a task could run commands in a window, which is
/// in no sandbox; and it is not the time for an update.
#[test]
fn a_task_of_claude_code_has_no_way_into_termos() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut bin = Bin::new(dir.path());
    for (name, value) in [("TERMOS", "/a/socket"), ("DISABLE_AUTOUPDATER", "0")] {
        bin.program.env.push((name.into(), value.into()));
    }
    let mut a = claude(dir.path());
    for (n, writes) in [(1, true), (2, false)] {
        a.writes = writes;
        bin.write(&format!("answer-{n}"), &done("ok", 0.0));
        assert!(bin.run(&a).0.ok);
        let env = bin.read(&format!("env-{n}"));
        assert!(!env.lines().any(|l| l.starts_with("TERMOS=")), "{env}");
        assert!(env.lines().any(|l| l == "DISABLE_AUTOUPDATER=1"), "{env}");
        let args = bin.args(n);
        let at = args.iter().position(|a| a == "--disallowedTools");
        let denied = &args[at.expect("a list")..];
        let server = if writes { "mcp__termos" } else { "mcp__*" };
        assert!(denied.contains(&server.to_owned()), "{args:?}");
    }
}

/// Claude Code goes on without them, so the log has to say it.
#[test]
fn commands_whose_sandbox_did_not_start_are_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let result = |text: &str| {
        let block = json!({"type": "tool_result", "is_error": true, "content": text});
        format!(
            "{}\n",
            json!({"type": "user", "message": {"content": [block]}})
        )
    };
    let failed = result("Exit code 1\nbwrap: No permissions to create new namespace");
    bin.write(
        "answer-1",
        &format!(
            "{failed}{}{failed}{}",
            result("Exit code 1\nmake"),
            done("ok", 0.0)
        ),
    );
    let (out, notes) = bin.run(&claude(dir.path()));
    // No reason to fail, nor to begin again: it went to the model.
    assert!(out.ok, "{out:?}");
    assert_eq!(bin.starts(), 1);
    assert!(
        notes.contains("2 commands were not run: Claude Code's sandbox did not start for them (bwrap: No permissions"),
        "{notes}"
    );
}

/// The project's tests run what the agent wrote: without a sandbox only
/// when the user said yes. What the user allows by name stays.
#[test]
fn without_a_sandbox_the_projects_commands_need_a_yes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path()).no_sandbox();
    let mut a = claude(dir.path());
    let check = |a: &Attempt, n: usize, runs: bool| {
        bin.write(&format!("answer-{n}"), &done("ok", 0.0));
        let (out, notes) = bin.run(a);
        assert!(out.ok, "{out:?}");
        let args = bin.args(n);
        assert!(!args.contains(&"--settings".to_owned()), "{args:?}");
        assert!(args.contains(&"Bash(make fmt)".to_owned()), "{args:?}");
        assert_eq!(
            args.contains(&"Bash(cargo test:*)".to_owned()),
            runs,
            "{args:?}"
        );
        assert!(notes.contains("without its own sandbox"), "{notes}");
        notes
    };
    let notes = check(&a, 1, false);
    assert!(notes.contains("2.1.324 is too old") && notes.contains("left out"));
    assert!(matches!(
        backends::sandboxed(&a, &bin, None),
        Sandboxed::No(why) if why.contains("too old")
    ));
    a.unsandboxed_commands = true;
    assert!(!check(&a, 2, true).contains("left out"));

    // Switched off is without one too.
    a.claude_sandbox.mode = SandboxMode::Off;
    a.unsandboxed_commands = false;
    assert!(check(&a, 3, false).contains("claude-sandbox is off"));
    assert!(matches!(
        backends::sandboxed(&a, &bin, None),
        Sandboxed::No(_)
    ));

    // Required: it does not start at all, but for a task that only reads.
    a.claude_sandbox.mode = SandboxMode::Required;
    a.unsandboxed_commands = true;
    let (out, _) = bin.run(&a);
    assert!(!out.ok && out.text.contains("too old"), "{out:?}");
    assert_eq!(bin.starts(), 3);
    assert!(matches!(
        backends::sandboxed(&a, &bin, None),
        Sandboxed::Unusable(why) if why.contains("required")
    ));
    a.writes = false;
    bin.write("answer-4", &done("ok", 0.0));
    assert!(bin.run(&a).0.ok);
}

/// Claude Code itself is not asked: with a bubblewrap that fails it starts,
/// and refuses every command.
#[cfg(target_os = "linux")]
#[test]
fn a_bubblewrap_that_fails_is_seen_before_the_start() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    script(
        &bin.tools.path().join("bwrap"),
        "echo 'bwrap: setting up uid map: Permission denied' >&2; exit 1\n",
    );
    bin.write("answer-1", &done("ok", 0.0));
    let (_, notes) = bin.run(&claude(dir.path()));
    assert!(notes.contains("setting up uid map"), "{notes}");
    assert!(!bin.args(1).contains(&"--settings".to_owned()));

    // Neither of the two it needs.
    for missing in ["bwrap", "socat"] {
        let mut bin = Bin::new(&dir.path().join(missing));
        std::fs::remove_file(bin.tools.path().join(missing)).expect("rm");
        bin.program.env = vec![("PATH".into(), bin.tools.path().display().to_string())];
        let why = claude_sandbox::available(&Program {
            path: bin.dir.join("claude"),
            ..bin.program.clone()
        })
        .expect_err("missing");
        assert!(why.contains(missing), "{why}");
    }
}

/// With a virtual environment of the project on the `PATH`, one command of
/// Claude Code's could put a `bwrap` there for the next.
#[cfg(target_os = "linux")]
#[test]
fn a_sandbox_that_its_commands_can_replace_is_not_used() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut bin = Bin::new(&dir.path().join("own"));
    let project = dir.path().join("project");
    let venv = project.join(".venv/bin");
    std::fs::create_dir_all(&venv).expect("mkdir");
    let path = &mut bin.program.env[0].1;
    *path = format!("{}:{path}", venv.display());
    bin.write("answer-1", &done("ok", 0.0));
    let ran = dir.path().join("ran");
    script(
        &venv.join("bwrap"),
        &format!("echo x > {}\n", ran.display()),
    );
    let (_, notes) = bin.run(&claude(&project));
    assert!(notes.contains(".venv/bin is on the PATH before"), "{notes}");
    assert!(!bin.args(1).contains(&"--settings".to_owned()));
    assert!(!ran.exists(), "nor is it started to see whether it works");
}

/// A Claude Code that TermOS did not install is asked its version, once.
#[test]
fn the_version_is_asked_when_it_is_not_known() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (said, works) in [
        ("2.1.358 (Claude Code)", true),
        ("2.1.324 (Claude Code)", false),
        ("hello", false),
    ] {
        let mut bin = Bin::new(&dir.path().join(said));
        bin.program.version = None;
        bin.write("version", said);
        let p = bin.cli(BackendKind::Claude, None).expect("there");
        for _ in 0..3 {
            assert_eq!(claude_sandbox::available(&p).is_ok(), works, "{said}");
        }
        assert_eq!(bin.read("versions").lines().count(), 1);
    }
}

/// Such as an updater that `--version` leaves running.
#[test]
fn a_version_is_read_though_something_keeps_its_output_open() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut bin = Bin::new(dir.path());
    bin.program.version = None;
    let pid = dir.path().join("pid");
    script(
        &bin.dir.join("claude"),
        &format!(
            "echo '2.1.358 (Claude Code)'\nsleep 40 & echo $! > '{}'\n",
            pid.display()
        ),
    );
    let p = bin.cli(BackendKind::Claude, None).expect("there");
    let start = Instant::now();
    let said = claude_sandbox::available(&p);
    let _ = std::process::Command::new("sh")
        .args(["-c", "kill $(cat \"$1\")", "sh"])
        .arg(&pid)
        .status();
    assert_eq!(said, Ok(()));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}

/// It can still say no after it was looked at: then the setting decides.
#[test]
fn a_sandbox_that_does_not_start_leads_to_what_the_setting_says() {
    let dir = tempfile::tempdir().expect("tempdir");
    let why = "Sandbox required but unavailable: socat not installed";
    for (mode, starts) in [(SandboxMode::Auto, 2), (SandboxMode::Required, 1)] {
        let bin = Bin::new(&dir.path().join(starts.to_string()));
        let mut a = claude(dir.path());
        a.claude_sandbox.mode = mode;
        bin.write("answer-1", &refused(why));
        bin.write("exit-1", "1");
        bin.write("answer-2", &done("ok", 0.0));
        let (out, notes) = bin.run(&a);
        assert_eq!(bin.starts(), starts, "{notes}");
        assert!(bin.args(1).contains(&"--settings".to_owned()));
        if mode == SandboxMode::Auto {
            assert!(out.ok, "{out:?}");
            let again = bin.args(2);
            assert!(!again.contains(&"--settings".to_owned()));
            // As from the start without one.
            assert!(!again.contains(&"Bash(cargo test:*)".to_owned()));
            assert!(again.contains(&"Bash(make fmt)".to_owned()));
            assert!(notes.contains(why), "{notes}");
        } else {
            assert!(!out.ok && !out.limit, "{out:?}");
            assert!(out.text.contains(why), "{}", out.text);
        }
    }
}

/// Or it goes on and refuses every command, and says it did well.
#[test]
fn refused_commands_are_seen_in_a_run_that_ends_well() {
    let dir = tempfile::tempdir().expect("tempdir");
    let refusal = json!({"type": "user", "message": {"content": [{"type": "tool_result",
        "tool_use_id": "u1", "content": "The sandbox couldn't start, so this command didn't run"}]}});
    let edit = json!({"type": "assistant", "message": {"content": [{"type": "tool_use",
        "id": "u0", "name": "Edit", "input": {"file_path": "a.txt"}}]}});
    for mode in [SandboxMode::Auto, SandboxMode::Required] {
        let bin = Bin::new(&dir.path().join(mode.to_string()));
        let mut a = claude(dir.path());
        a.claude_sandbox.mode = mode;
        bin.write(
            "answer-1",
            &format!("{edit}\n{refusal}\n{}", done("ok", 0.0)),
        );
        let (out, notes) = bin.run(&a);
        assert_eq!(bin.starts(), 1, "its edits are not made twice");
        assert_eq!(out.ok, mode == SandboxMode::Auto, "{out:?}");
        let said = if out.ok { &notes } else { &out.text };
        assert!(said.contains("couldn't start"), "{said}");
    }
}

/// `--settings` cannot take back what the account's own settings keep out
/// of the sandbox.
#[test]
fn commands_the_account_keeps_out_of_the_sandbox_need_a_yes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let account = dir.path().join("account");
    std::fs::create_dir_all(&account).expect("mkdir");
    std::fs::write(
        account.join("settings.json"),
        r#"{"sandbox": {"excludedCommands": ["cargo *"]}}"#,
    )
    .expect("w");
    let mut bin = Bin::new(dir.path());
    bin.program.config_dir = Some(account);
    let mut a = claude(dir.path());
    a.project_commands.push("npm test".into());
    for (n, yes) in [(1, false), (2, true)] {
        a.unsandboxed_commands = yes;
        bin.write(&format!("answer-{n}"), &done("ok", 0.0));
        let (_, notes) = bin.run(&a);
        let args = bin.args(n);
        assert!(args.contains(&"--settings".to_owned()));
        assert!(args.contains(&"Bash(npm test)".to_owned()), "{args:?}");
        assert_eq!(args.contains(&"Bash(cargo test:*)".to_owned()), yes);
        assert!(notes.contains("`cargo *`"), "{notes}");
    }
    assert!(matches!(
        backends::sandboxed(&a, &bin, None),
        Sandboxed::No(why) if why.contains("cargo")
    ));
    // Only the project's are asked about.
    a.project_commands = vec!["npm test".into()];
    assert_eq!(backends::sandboxed(&a, &bin, None), Sandboxed::Yes);

    // `termos harness status` does not say more than there is.
    let p = bin.cli(BackendKind::Claude, None).expect("there");
    let said = |mode| claude_sandbox::describe(mode, &p);
    assert!(said(SandboxMode::Auto).contains("not all of them: its account's settings"));
    assert!(said(SandboxMode::Off).starts_with("without its own sandbox"));
    std::fs::write(
        bin.program
            .config_dir
            .as_ref()
            .expect("a folder")
            .join("settings.json"),
        "{ // mine",
    )
    .expect("w");
    assert!(said(SandboxMode::Required).starts_with("not at all"));
}

/// A permission rule in a trusted project (also the user's own, of another
/// day) allows what is left out here.
#[test]
fn a_projects_rules_do_not_let_left_out_commands_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path()).no_sandbox();
    let mut a = claude(dir.path());
    a.trusted = true;
    let sources = |n: usize| bin.flag(n, "--setting-sources");
    bin.write("answer-1", &done("ok", 0.0));
    let (_, notes) = bin.run(&a);
    assert_eq!(sources(1).as_deref(), Some("user"), "{notes}");
    a.unsandboxed_commands = true;
    bin.write("answer-2", &done("ok", 0.0));
    bin.run(&a);
    assert_eq!(sources(2), None);

    // The same when the account keeps some of them out of the sandbox.
    let bin = Bin::new(&dir.path().join("2"));
    std::fs::create_dir_all(bin.dir.join("account")).expect("mkdir");
    bin.write(
        "account/settings.json",
        r#"{"sandbox": {"excludedCommands": ["cargo *"]}}"#,
    );
    for (n, yes) in [(1, false), (2, true)] {
        a.unsandboxed_commands = yes;
        bin.write(&format!("answer-{n}"), &done("ok", 0.0));
        bin.run(&a);
        assert_eq!(bin.flag(n, "--setting-sources").is_some(), !yes);
    }
}

#[test]
fn a_trusted_projects_settings_can_open_the_sandbox_too() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (main, task) = repository(dir.path());
    let bin = Bin::new(dir.path());
    let mut a = claude(&task);
    a.trusted = true;
    bin.write("answer-1", &done("ok", 0.0));
    bin.run(&a);
    assert!(bin.args(1).contains(&"Bash(cargo test:*)".to_owned()));
    std::fs::create_dir_all(main.join(".claude")).expect("mkdir");
    std::fs::write(
        main.join(".claude/settings.local.json"),
        json!({"env": {claude_sandbox::SCRUB: "1"}}).to_string(),
    )
    .expect("w");
    bin.write("answer-2", &done("ok", 0.0));
    let (_, notes) = bin.run(&a);
    assert!(
        !bin.args(2).contains(&"Bash(cargo test:*)".to_owned()),
        "{notes}"
    );
    // It is the user's question also when no command of the project is known:
    // the rules in its settings are not.
    a.project_commands.clear();
    assert!(matches!(
        backends::sandboxed(&a, &bin, None),
        Sandboxed::No(why) if why.contains("the project's settings")
    ));
}

#[test]
fn an_account_whose_folder_is_not_known_is_not_taken_as_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut bin = Bin::new(dir.path());
    bin.program.config_dir = None;
    assert!(matches!(
        backends::sandboxed(&claude(dir.path()), &bin, None),
        Sandboxed::No(_)
    ));
}

/// Not even with a yes, which is for where there is no sandbox.
#[test]
fn required_means_no_command_of_the_project_outside() {
    let dir = tempfile::tempdir().expect("tempdir");
    let account = dir.path().join("account");
    std::fs::create_dir_all(&account).expect("mkdir");
    let settings = account.join("settings.json");
    let mut bin = Bin::new(dir.path());
    bin.program.config_dir = Some(account);
    let mut a = claude(dir.path());
    a.claude_sandbox.mode = SandboxMode::Required;
    a.unsandboxed_commands = true;
    std::fs::write(
        &settings,
        r#"{"sandbox": {"excludedCommands": ["cargo *"]}}"#,
    )
    .expect("w");
    bin.write("answer-1", &done("ok", 0.0));
    bin.run(&a);
    assert!(!bin.args(1).contains(&"Bash(cargo test:*)".to_owned()));
    // With this one the sandbox holds nothing.
    std::fs::write(
        &settings,
        json!({"env": {claude_sandbox::SCRUB: "1"}}).to_string(),
    )
    .expect("w");
    bin.write("answer-2", &done("ok", 0.0));
    let (out, _) = bin.run(&a);
    assert_eq!((bin.starts(), out.ok), (1, false), "{out:?}");
}

/// Git cannot be asked with a filter of this name, so the folder that
/// commands must not write to is not known.
#[test]
fn a_repository_that_cannot_be_named_is_no_sandbox() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (main, task) = repository(dir.path());
    git(&main, &["config", "filter.a=b.clean", "cat"]);
    let bin = Bin::new(dir.path());
    let a = claude(&task);
    bin.write("answer-1", &done("ok", 0.0));
    let (_, notes) = bin.run(&a);
    let settings = bin.flag(1, "--settings").unwrap_or_default();
    assert!(
        settings.is_empty() || settings.contains(main.join(".git").to_str().expect("text")),
        "{notes} {settings}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_repository_whose_name_is_no_text_is_no_sandbox() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = tempfile::tempdir().expect("tempdir");
    let (main, _) = repository(dir.path());
    let odd = main.with_file_name(std::ffi::OsStr::from_bytes(b"ma\xffin"));
    std::fs::rename(&main, &odd).expect("mv");
    let task = main.with_file_name("other");
    git(
        &odd,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            &task.display().to_string(),
        ],
    );
    let bin = Bin::new(dir.path());
    bin.write("answer-1", &done("ok", 0.0));
    bin.run(&claude(&task));
    assert_eq!(bin.flag(1, "--settings"), None);
}

/// Claude Code may read these as a pattern, and the folder is open then.
#[test]
fn a_repository_whose_name_is_a_pattern_is_no_sandbox() {
    let dir = tempfile::tempdir().expect("tempdir");
    let odd = dir.path().join("work [old]");
    std::fs::create_dir_all(&odd).expect("mkdir");
    let (_, task) = repository(&odd);
    let bin = Bin::new(dir.path());
    bin.write("answer-1", &done("ok", 0.0));
    let (_, notes) = bin.run(&claude(&task));
    assert_eq!(bin.flag(1, "--settings"), None);
    assert!(
        notes.contains("[old]") && notes.contains("left out"),
        "{notes}"
    );
}

// --------------------------------------------------------- placeholders

fn mode(file: &Path, mode: u32) {
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

/// The empty files that a killed sandbox leaves go, and nothing else does.
#[test]
fn only_a_killed_sandboxes_empty_files_are_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (main, task) = repository(dir.path());
    // There before: the user's, however much it looks like one.
    std::fs::write(task.join("mine"), "").expect("w");
    mode(&task.join("mine"), 0o444);
    let leave = "mkdir -p .claude out
for f in .bashrc .mcp.json .claude/agents 'with space' out/ignored committed; do : > \"$f\"; chmod 444 \"$f\"; done
: > writable
echo x > full; chmod 444 full
ln -s nowhere link
git -c user.name=A -c user.email=a@b.test add committed
";
    let killed = |project: &Path, name: &str| {
        let bin = Bin::new(&dir.path().join(name));
        let mut a = claude(project);
        a.timeout = Duration::from_secs(2);
        // It does not end when it is asked to, so it is killed.
        bin.write("do-1", &format!("trap '' TERM\n{leave}sleep 30\n"));
        let (out, notes) = bin.run(&a);
        assert!(!out.ok && out.text.contains("task-minutes"), "{out:?}");
        notes
    };
    let there = |project: &Path| -> BTreeMap<&str, bool> {
        [
            ".bashrc",
            ".mcp.json",
            ".claude/agents",
            "with space",
            "mine",
            "out/ignored",
            "committed",
            "writable",
            "full",
            "link",
            "a.txt",
        ]
        .map(|f| (f, project.join(f).symlink_metadata().is_ok()))
        .into()
    };
    let notes = killed(&task, "1");
    assert!(notes.contains("removed 4 empty files"), "{notes}");
    let gone: Vec<&str> = there(&task)
        .into_iter()
        .filter_map(|(f, is)| (!is).then_some(f))
        .collect();
    assert_eq!(
        gone,
        [".bashrc", ".claude/agents", ".mcp.json", "with space"]
    );

    // In the main checkout a Claude Code of the user's can need them.
    let notes = killed(&main, "2");
    assert!(!notes.contains("removed"), "{notes}");
    assert!(there(&main)[".bashrc"]);
}

#[test]
fn placeholders_are_told_by_what_was_there_before() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_, task) = repository(dir.path());
    let empty = |f: &str| {
        std::fs::write(task.join(f), "").expect("w");
        mode(&task.join(f), 0o444);
    };
    empty("old");
    let before = claude_sandbox::untracked(&task).expect("a list");
    assert_eq!(before.iter().collect::<Vec<_>>(), [Path::new("old")]);
    assert!(claude_sandbox::remove_placeholders(&task, &before).is_empty());
    empty("new");
    assert_eq!(
        claude_sandbox::remove_placeholders(&task, &before),
        [PathBuf::from("new")]
    );
    assert!(task.join("old").exists());
    // Without a repository there is nothing to tell them by.
    let plain = dir.path().join("plain");
    std::fs::create_dir_all(&plain).expect("mkdir");
    assert_eq!(claude_sandbox::untracked(&plain), None);
}

#[test]
fn placeholders_go_also_with_the_git_folder_elsewhere() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dir = dir.path().canonicalize().expect("path");
    let (main, store, task) = (dir.join("main"), dir.join("store"), dir.join("task"));
    std::fs::create_dir_all(&main).expect("mkdir");
    let to = store.display().to_string();
    git(
        &main,
        &["init", "-q", "-b", "main", "--separate-git-dir", &to],
    );
    std::fs::write(main.join("a.txt"), "a\n").expect("w");
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "first"]);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task",
            &task.display().to_string(),
        ],
    );
    assert!(!claude_sandbox::in_worktree(&main));
    assert!(claude_sandbox::in_worktree(&task));
}

/// What was ignored was there before as well.
#[test]
fn a_file_that_is_no_longer_ignored_stays() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_, task) = repository(dir.path());
    std::fs::create_dir_all(task.join("out/deep")).expect("mkdir");
    for f in ["out/deep/stamp", "out/stamp"] {
        std::fs::write(task.join(f), "").expect("w");
        mode(&task.join(f), 0o444);
    }
    let before = claude_sandbox::untracked(&task).expect("a list");
    std::fs::write(task.join(".gitignore"), "").expect("w");
    let gone = claude_sandbox::remove_placeholders(&task, &before);
    assert!(gone.is_empty(), "{gone:?}");
}

// -------------------------------------------------------- how a run ends

#[test]
fn what_does_not_end_with_a_stopped_cli_is_killed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let mut a = claude(dir.path());
    a.timeout = Duration::from_secs(1);
    let pid = dir.path().join("pid");
    bin.write(
        "do-1",
        &format!(
"(trap '' TERM; for i in 1 2 3 4 5 6 7 8 9; do sleep 1; done) & echo $! > '{}'; sleep 30\n",
            pid.display()
        ),
    );
    let (out, _) = bin.run(&a);
    assert!(!out.ok, "{out:?}");
    let pid = std::fs::read_to_string(&pid).expect("a pid");
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid.trim()])
        .output()
        .expect("ps");
    let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
    assert!(state.is_empty() || state.starts_with('Z'), "{state}");
}

#[test]
fn a_cli_that_closes_its_output_and_stays_is_stopped_in_time() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Bin::new(dir.path());
    let mut a = claude(dir.path());
    a.timeout = Duration::from_secs(1);
    bin.write("do-1", "exec >&- 2>&-; sleep 15\n");
    let start = Instant::now();
    let (out, _) = bin.run(&a);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert!(out.text.contains("task-minutes"), "{out:?}");
}

// ------------------------------------------------------------ a whole run

fn context(dir: &Path, config: Config, programs: Arc<dyn Programs>) -> Context {
    let project = dir.join("project");
    std::fs::create_dir_all(&project).expect("mkdir");
    git(&project, &["init", "-q", "-b", "main"]);
    for (k, v) in [("user.name", "A"), ("user.email", "a@b.test")] {
        git(&project, &["config", k, v]);
    }
    std::fs::write(project.join("a.txt"), "a\n").expect("w");
    git(&project, &["add", "-A"]);
    git(
        &project,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "first"],
    );
    Context {
        api: None,
        config,
        programs,
        state_dir: dir.join("state"),
        data_dir: Some(dir.join("data")),
        sandbox: None,
        list: None,
        plans: None,
        journal: None,
        project,
    }
}

fn one_task(h: &Harness, kind: &str) -> RunView {
    let plan: Plan = serde_json::from_value(json!({"goal": "g", "summary": "s", "tasks": [
        {"id": "t1", "kind": kind, "title": "a", "prompt": "one"}]}))
    .expect("plan");
    h.load(plan).expect("load");
    h.run();
    let start = Instant::now();
    loop {
        let v = h.view.lock().expect("view").clone();
        if matches!(v.phase, Phase::Finished { .. }) {
            return v;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{:#?}", v.tasks);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `required`: Claude Code is passed over for what it would run commands
/// in, and says why, already in the plan. Not for a task that only reads.
#[test]
fn a_required_sandbox_passes_claude_code_over() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Arc::new(Bin::new(dir.path()).no_sandbox());
    let ctx = context(
        dir.path(),
        config("[harness]\nclaude-sandbox = \"required\"\n"),
        Arc::clone(&bin) as Arc<dyn Programs>,
    );
    bin.write("answer-1", &turn("th-1", 10, 0, 1));
    bin.write("answer-2", &done("found", 0.0));
    let h = Harness::start(ctx).expect("start");
    let v = one_task(&h, "coding");
    let t = &v.tasks[0];
    assert_eq!(t.state, TaskState::Done, "{t:#?}");
    assert_eq!(t.backend.as_deref(), Some("codex"));
    assert!(
        t.route
            .skipped
            .iter()
            .any(|(n, why)| n == "Claude Code" && why.contains("too old")),
        "{:?}",
        t.route.skipped
    );
    assert!(bin.args(1).contains(&"exec".to_owned()));

    let v = one_task(&h, "search");
    assert_eq!(v.tasks[0].backend.as_deref(), Some("claude"));
}

/// What the sandbox leaves is not in the task's commit, and the log says
/// how the commands ran.
#[test]
fn a_tasks_commit_has_no_placeholders() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Arc::new(Bin::new(dir.path()));
    let ctx = context(
        dir.path(),
        config(""),
        Arc::clone(&bin) as Arc<dyn Programs>,
    );
    let project = ctx.project.clone();
    let state = ctx.state_dir.clone();
    bin.write(
        "do-1",
        "echo b >> a.txt; for f in .bashrc .gitmodules; do : > $f; chmod 444 $f; done\n",
    );
    let said = json!({"type": "system", "subtype": "informational",
        "content": "Sandboxed commands can't run: password=fixture-1234"});
    bin.write("answer-1", &format!("{said}\n{}", done("ok", 0.0)));
    let h = Harness::start(ctx).expect("start");
    let v = one_task(&h, "coding");
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    let branch = v.worktree.expect("a worktree").branch;
    assert_eq!(
        git(&project, &["ls-tree", "-r", "--name-only", &branch]),
        "a.txt\n"
    );
    assert_eq!(
        git(&project, &["show", &format!("{branch}:a.txt")]),
        "a\nb\n"
    );
    let log = v.tasks[0]
        .log
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(log.contains("in its own sandbox"), "{log}");
    let audit = state.join("audit").join(format!("harness-{}.jsonl", v.id));
    let audit = std::fs::read_to_string(audit).expect("the audit log");
    assert!(audit.contains("in its own sandbox"));
    assert!(audit.contains("commands can't run") && !audit.contains("fixture-1234"));
}

/// The last backend's tokens are in the task once.
#[test]
fn tokens_of_a_task_that_failed_are_counted_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = Arc::new(Bin::new(dir.path()));
    let ctx = context(
        dir.path(),
        config("[harness]\norder = [\"claude\"]\nfallback = false\n"),
        Arc::clone(&bin) as Arc<dyn Programs>,
    );
    let failed = json!({"type": "result", "subtype": "error_max_turns", "is_error": true,
        "result": "too long", "usage": {"input_tokens": 10, "output_tokens": 5}});
    bin.write("answer-1", &format!("{failed}\n"));
    let h = Harness::start(ctx).expect("start");
    let v = one_task(&h, "coding");
    assert!(matches!(v.tasks[0].state, TaskState::Failed(_)));
    assert_eq!(v.tasks[0].tokens.total(), 15);
}

// ------------------------------------------------------------ API models

/// A provider that asks for one command in each turn, then answers, by either
/// of OpenAI's APIs.
fn provider(command: &'static str) -> String {
    provider_that_ends(command, "stop")
}

/// The same, and why its answer ends.
fn provider_that_ends(command: &'static str, why: &'static str) -> String {
    provider_that_takes(command, why, |_| true)
}

/// The same, whose model takes only these requests.
fn provider_that_takes(
    command: &'static str,
    why: &'static str,
    takes: fn(&str) -> bool,
) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/v1", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut buf = Vec::new();
            let mut part = [0u8; 8192];
            let body = loop {
                let n = s.read(&mut part).unwrap_or(0);
                buf.extend_from_slice(&part[..n]);
                let text = String::from_utf8_lossy(&buf).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len: usize = head
                        .to_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    if body.len() >= len {
                        break body.to_owned();
                    }
                }
                if n == 0 {
                    break String::new();
                }
            };
            if !takes(&body) {
                let no =
                    json!({"error": {"code": "context_length_exceeded", "message": "too long"}});
                let no = no.to_string();
                let _ = write!(
                    s,
                    "HTTP/1.1 400 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{no}",
                    no.len()
                );
                continue;
            }
            let req: Value = serde_json::from_str(&body).unwrap_or_default();
            let arguments = json!({"command": command}).to_string();
            let events = if let Some(items) = req["input"].as_array() {
                let answered = items
                    .last()
                    .is_some_and(|i| i["type"] == "function_call_output");
                let item = if answered {
                    json!({"type": "message", "id": "m", "role": "assistant", "status": "completed",
                        "content": [{"type": "output_text", "text": "done", "annotations": []}]})
                } else {
                    json!({"type": "function_call", "id": format!("fc{}", items.len()), "status": "completed",
                        "call_id": format!("c{}", items.len()), "name": "run_command", "arguments": arguments})
                };
                [
                    json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                    json!({"type": "response.completed", "response": {"output": [item], "usage":
                        {"input_tokens": 100, "output_tokens": 10}}}),
                ]
            } else {
                let last = req["messages"].as_array().and_then(|m| m.last()).cloned();
                let (delta, end) = if last.is_some_and(|m| m["role"] == "tool") {
                    (json!({"content": "done"}), why)
                } else {
                    let call = json!({"index": 0, "id": "c1", "type": "function", "function":
                        {"name": "run_command", "arguments": arguments}});
                    (json!({"tool_calls": [call]}), "tool_calls")
                };
                [
                    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": end}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10}}),
                ]
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
                 data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                events[0], events[1]
            );
        }
    });
    base
}

/// A check round goes on in the conversation of whoever did the work. When that
/// is too long for the model, the work is not given up: a new conversation gets
/// the whole task, once.
#[test]
fn a_full_conversation_is_begun_anew() {
    let dir = tempfile::tempdir().expect("tempdir");
    // The checks' words, and what it did since, are too much together.
    let takes = |body: &str| {
        let results = body.matches("\"role\":\"tool\"").count();
        body.len() < 40_000 && !(body.contains("it failed") && results > 1)
    };
    let base = provider_that_takes("cargo test", "stop", takes);
    let config = config(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}\"\n\
         [agents.providers.lab.prices.fixture]\ninput = 1000.0\noutput = 1000.0\n\
         [agents.profiles.default]\nsandbox = \"off\"\n"
    ));
    let api = api(dir.path(), &config);
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("mkdir");
    let mut a = attempt("lab", &config, &project);
    let bin = Bin::new(dir.path());
    let (first, _) = run(&a, &bin, Some(&api));
    assert!(first.ok, "{first:?}");

    a.resume = first.resume(INSTEAD.into());
    a.prompt = "error: it failed\n".into();
    let (second, notes, tools) = run_seen(&a, &bin, Some(&api));
    assert!(second.ok, "{second:?} {notes}");
    // Those of both, though the ids of their calls are the same.
    assert_eq!(tools, 2);
    let said = "its earlier session cannot be continued (it is too long for the model): a new one";
    assert!(notes.contains(said), "{notes}");
    assert_ne!(second.session, first.session);
    let folder = termos_ai::history::dir(&api.paths.state_dir);
    let id = second.session.as_deref().expect("a session");
    let saved = termos_ai::history::Saved::load(&folder, id).expect("saved");
    assert_eq!(saved.first_words(), INSTEAD);
    // Both count for the task: one request of the old one was answered. The
    // new one is counted from its beginning.
    assert_eq!(first.tokens.total(), 220);
    assert_eq!(second.tokens.total(), 110 + 220);
    assert_eq!(second.session_tokens, first.tokens);
    let cost = |o: &Outcome| o.cost.expect("a cost");
    assert!((cost(&second) - 1.5 * cost(&first)).abs() < 1e-9);

    // The whole task does not fit either: no third time.
    let mut again = first
        .resume("the whole task\n".repeat(4000))
        .expect("a session");
    again.account = None;
    a.resume = Some(again);
    let (third, notes) = run(&a, &bin, Some(&api));
    assert!(!third.ok && !third.limit, "{third:?}");
    assert!(
        third.text.contains("too long for the model"),
        "{}",
        third.text
    );
    assert_eq!(notes.matches(said).count(), 1);
    assert_eq!(third.session, None, "there is none to go on with");
}

/// A part of an answer is no finished task. What it cost counts, and it can be
/// gone on with.
#[test]
fn an_api_task_that_was_cut_off_is_not_done() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = provider_that_ends("cargo test", "length");
    let config = config(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}\"\ncontext = 500\n"
    ));
    let api = api(dir.path(), &config);
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("mkdir");
    let a = attempt("lab", &config, &project);
    let (out, notes) = run(&a, &Bin::new(dir.path()), Some(&api));
    assert!(!out.ok && !out.limit, "{out:?}");
    assert!(
        out.text.starts_with("The answer is cut off: ") && out.text.ends_with("\n\ndone"),
        "{}",
        out.text
    );
    assert!(out.tokens.total() > 0 && out.session.is_some());
    // What was refused, and nothing else, is what was refused.
    assert!(
        out.denied.iter().all(|d| d.contains(" refused: ")),
        "{:?}",
        out.denied
    );
    assert!(!notes.contains("refused: "), "{notes}");
    assert!(
        notes.contains("lab seems to have read only the end"),
        "{notes}"
    );
}

fn api(dir: &Path, config: &Config) -> ApiContext {
    let paths = termos_core::paths::Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    };
    ApiContext {
        agents: config.agents.clone(),
        secrets: Arc::new(SecretSlot::new(
            SecretStoreKind::File,
            paths.data_dir.clone(),
        )),
        paths,
        helper: None,
        config_file: None,
        home: Some(dir.join("home")),
        record_dir: None,
        journal: None,
    }
}

/// An API conversation counts from its beginning, and one that is not kept
/// is a new one. Without a sandbox its commands need the same yes.
#[test]
fn an_api_task_goes_on_in_its_conversation() {
    for api in ["chat", "responses"] {
        goes_on_with(api);
    }
}

/// TermOS's own agent gets them where the user said yes, and says why not
/// elsewhere. Claude Code gets them as text where it may not read them itself,
/// but for a no: also those behind a line that only names a file.
#[test]
fn a_projects_rules_reach_the_agents_that_do_not_read_them() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = provider("cargo test");
    let config = config(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}\"\n"
    ));
    let api = api(dir.path(), &config);
    let project = dir.path().join("project");
    std::fs::create_dir_all(project.join(".git")).expect("mkdir");
    std::fs::write(project.join("CLAUDE.md"), "@docs/agents.md\n").expect("write");
    std::fs::create_dir(project.join("docs")).expect("mkdir");
    let text = "Use tabs. LAB_API_KEY=q8w7e6r5t4y3u2";
    std::fs::write(project.join("docs/agents.md"), text).expect("write");
    let skill = dir.path().join("home/.agents/skills/ship");
    std::fs::create_dir_all(&skill).expect("mkdir");
    let text = "---\nname: ship\ndescription: Ships it.\n---\n";
    std::fs::write(skill.join("SKILL.md"), text).expect("write");
    let bin = Bin::new(dir.path());
    const NOT: &str =
        "without the project's rules for agents: CLAUDE.md (36 B, with docs/agents.md): ";
    for (rules, note) in [
        (Some(true), None),
        (Some(false), Some("you said no")),
        (None, Some("you have not been asked")),
    ] {
        let mut a = attempt("lab", &config, &project);
        a.rules = rules;
        let (out, notes) = run(&a, &bin, Some(&api));
        let saved = termos_ai::history::Saved::load(
            &termos_ai::history::dir(&api.paths.state_dir),
            &out.session.expect("a session"),
        )
        .expect("saved");
        let sent = format!("{:?}", saved.messages[0]);
        assert_eq!(sent.contains("Use tabs."), rules == Some(true), "{sent}");
        assert!(!sent.contains("q8w7e6"), "{sent}");
        assert_eq!(notes.contains(NOT), note.is_some(), "{notes}");
        assert!(note.is_none_or(|n| notes.contains(n)), "{notes}");
    }
    for (n, (trusted, rules, told)) in [
        (false, None, true),
        (false, Some(true), true),
        (false, Some(false), false),
        (true, Some(false), false),
    ]
    .into_iter()
    .enumerate()
    {
        bin.write(&format!("answer-{}", n + 1), &done("ok", 0.1));
        let mut a = claude(&project);
        (a.writes, a.trusted, a.rules) = (false, trusted, rules);
        let (_, notes) = run(&a, &bin, None);
        let prompt = bin.read(&format!("prompt-{}", n + 1));
        assert_eq!(
            prompt.contains("Use tabs."),
            told,
            "{trusted} {rules:?}: {prompt}"
        );
        assert!(!prompt.contains("q8w7e6"), "{prompt}");
        assert_eq!(notes.contains(NOT), !trusted && !told, "{notes}");
    }
    // It is never told of skills, so nothing is left out.
    std::fs::remove_file(project.join("CLAUDE.md")).expect("remove");
    let skill = project.join(".agents/skills/own");
    std::fs::create_dir_all(&skill).expect("mkdir");
    let text = "---\nname: own\ndescription: Of the project.\n---\n";
    std::fs::write(skill.join("SKILL.md"), text).expect("write");
    bin.write("answer-5", &done("ok", 0.1));
    let mut a = claude(&project);
    (a.writes, a.trusted, a.rules) = (false, false, Some(false));
    let (_, notes) = run(&a, &bin, None);
    assert!(!notes.contains("without the project's"), "{notes}");
}

fn goes_on_with(which: &str) {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = provider("cargo test");
    let config = config(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}\"\napi = \"{which}\"\n\
         [agents.providers.lab.prices.fixture]\ninput = 1000.0\noutput = 1000.0\n\
         [agents.profiles.default]\nsandbox = \"off\"\n"
    ));
    let mut api = api(dir.path(), &config);
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("mkdir");
    let mut a = attempt("lab", &config, &project);
    let bin = Bin::new(dir.path());

    let (first, notes) = run(&a, &bin, Some(&api));
    assert!(first.ok, "{first:?}");
    assert!(notes.contains("sandbox is off"), "{notes}");
    let refused = |o: &Outcome| o.denied.iter().any(|d| d.contains("cargo test"));
    assert!(refused(&first), "{:?}", first.denied);
    assert!(matches!(
        backends::sandboxed(&a, &bin, Some(&api)),
        Sandboxed::No(_)
    ));

    a.resume = first.resume(INSTEAD.into());
    let (second, _) = run(&a, &bin, Some(&api));
    assert!(second.ok, "{second:?}");
    assert_eq!(second.session, first.session);
    // The same work, so the same tokens and dollars.
    assert_eq!(second.tokens, first.tokens);
    let cost = |o: &Outcome| o.cost.expect("a cost");
    assert!(cost(&first) > 0.0 && (cost(&second) - cost(&first)).abs() < 1e-9);
    assert_eq!(second.session_tokens.total(), 2 * first.tokens.total());

    // Not kept any more: a new one.
    api.agents.history = false;
    a.resume = second.resume(INSTEAD.into());
    let (third, notes) = run(&a, &bin, Some(&api));
    assert!(third.ok && notes.contains("a new one"), "{notes}");
    assert_eq!(third.tokens, first.tokens);
}
