// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos harness` through the real binary (M11c, D-100), with stand-ins
//! for Claude Code and Codex on `PATH` that print their JSON lines: a goal
//! planned and run, a plan saved and run again, and where each kind of
//! task goes.

#![cfg(unix)]

mod common;

use std::path::Path;
use std::time::Duration;

fn script(path: &Path, body: &str) {
    common::write_script(path, &format!("#!/bin/sh\n{body}"));
}

/// How the Claude Code stand-ins begin: they can be asked their version,
/// and are too old for its sandbox.
const VERSION: &str = "[ \"$1\" = --version ] && { echo '2.1.100 (Claude Code)'; exit; }\n";

const PLAN: &str = r#"{"summary": "Add a line", "tasks": [{"id": "t1", "kind": "coding", "title": "Write it", "prompt": "Add a line to notes.txt."}, {"id": "t2", "kind": "review", "title": "Check it", "prompt": "Check notes.txt.", "depends_on": ["t1"]}]}"#;

#[test]
fn a_goal_is_planned_run_and_audited() {
    let bin = tempfile::tempdir().expect("tempdir");
    let calls = bin.path().join("calls");
    // Claude Code plans and writes; the review goes to Codex, another
    // backend than the author (cross-review). (The scripts quote their
    // lines in '…'.)
    let result = |text: &str, error: bool| {
        serde_json::json!({"type": "result", "subtype": "success", "is_error": error, "result": text,
            "usage": {"input_tokens": 3, "output_tokens": 2}})
        .to_string()
    };
    script(
        &bin.path().join("claude"),
        &format!(
            r#"{VERSION}prompt="$(cat)"
echo "claude $*" >> '{calls}'
case "$prompt" in
  *"Answer with only this JSON"*) printf '%s\n' '{plan}';;
  *"task t2 "*) printf '%s\n' '{limit}'; exit 1;;
  *) echo "a new line" >> notes.txt; printf '%s\n' '{wrote}';;
esac
"#,
            calls = calls.display(),
            plan = result(PLAN, false),
            limit = result("You have hit your limit · resets 5pm", true),
            wrote = result("Added the line.", false),
        ),
    );
    script(
        &bin.path().join("codex"),
        &format!(
            r#"cat > /dev/null
echo "codex $*" >> '{calls}'
printf '%s\n' '{msg}'
"#,
            calls = calls.display(),
            msg = serde_json::json!({"type": "item.completed", "item": {"type": "agent_message", "text": "The line reads well."}}),
        ),
    );
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let env = common::Env::with_vars("", vec![("PATH", path.into())]);
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let p = project.display().to_string();

    // Where things would go.
    let out = env.run(&["harness", "status", "--project", &p]);
    let status = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{status}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        status.contains("ready (") && status.contains("coding → balanced: Claude Code"),
        "{status}"
    );
    assert!(
        status.contains("Claude Code runs them without its own sandbox: "),
        "{status}"
    );

    // Planned and run.
    let out = env.run(&[
        "harness",
        "run",
        "--yes",
        "--project",
        &p,
        "add",
        "a",
        "line",
    ]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for want in [
        "Plan: Add a line",
        "t1   coding",
        "→ Claude Code (its default model), then Codex CLI (its default model)",
        "[t1] done in",
        "[t2] → Codex CLI",
        "[t2] done in",
        "2 of 2 tasks done",
        "The line reads well.",
    ] {
        assert!(text.contains(want), "{want:?} in:\n{text}");
    }
    assert_eq!(
        std::fs::read_to_string(project.join("notes.txt")).expect("notes"),
        "a new line\n"
    );
    let id = text
        .lines()
        .find_map(|l| l.strip_prefix("Hand-offs: `termos audit show "))
        .and_then(|l| l.strip_suffix('`'))
        .expect("the log's name")
        .to_owned();
    let out = env.run(&["audit", "show", &id]);
    let log = String::from_utf8_lossy(&out.stdout);
    assert!(
        log.contains("handoff") || log.contains("Handoff") || log.contains("\"outcome\""),
        "{log}"
    );
    let out = env.run(&["audit", "verify"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    // A plan saved, then run as it is.
    let out = env.run(&[
        "harness",
        "plan",
        "--json",
        "--project",
        &p,
        "add",
        "a",
        "line",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let saved = env.path().join("plan.json");
    std::fs::write(&saved, &out.stdout).expect("save");
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(plan["tasks"][1]["kind"], "review");
    let out = env.run(&[
        "harness",
        "run",
        "--yes",
        "--project",
        &p,
        "--plan",
        &saved.display().to_string(),
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    // Without --yes and without a terminal, nothing runs.
    let before = std::fs::read_to_string(project.join("notes.txt")).expect("notes");
    let out = env.run(&[
        "harness",
        "run",
        "--project",
        &p,
        "--plan",
        &saved.display().to_string(),
    ]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("Not run"));
    assert_eq!(
        std::fs::read_to_string(project.join("notes.txt")).expect("notes"),
        before
    );
    let calls = std::fs::read_to_string(&calls).expect("calls");
    assert!(calls.contains("--permission-mode acceptEdits"), "{calls}");
    assert!(calls.contains("--sandbox read-only"), "{calls}");
}

/// `termos harness best` (D-114): Claude Code and Codex stand-ins answer
/// one prompt, each in a worktree of its own; the project's tests run on
/// each; the attempts are listed side by side with their worktrees.
#[test]
fn best_of_n_lists_attempts_side_by_side() {
    let bin = tempfile::tempdir().expect("tempdir");
    let claude_done = serde_json::json!({"type": "result", "subtype": "success", "is_error": false,
        "result": "Wrote it.", "usage": {"input_tokens": 3, "output_tokens": 2}});
    script(
        &bin.path().join("claude"),
        &format!("{VERSION}cat > /dev/null\necho good > a.txt\nprintf '%s\\n' '{claude_done}'\n"),
    );
    let codex_done = serde_json::json!({"type": "item.completed", "item": {"type": "agent_message", "text": "Wrote it too."}});
    script(
        &bin.path().join("codex"),
        &format!("cat > /dev/null\necho bad > a.txt\nprintf '%s\\n' '{codex_done}'\n"),
    );
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let env = common::Env::with_vars("", vec![("PATH", path.into())]);
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(args)
            .status()
            .expect("git")
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.name", "Fixture"]);
    git(&["config", "user.email", "fixture@example.com"]);
    std::fs::write(project.join("a.txt"), "start\n").expect("w");
    std::fs::write(
        project.join("termos.toml"),
        "[tasks]\ntest = \"grep -q good a.txt\"\n",
    )
    .expect("w");
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "first"]);
    let p = project.display().to_string();
    // For the systems without a sandbox (D-140).
    let data = env.paths().data_dir;
    termos_devkit::trust::unsandboxed_checks(Some(&data), &project)
        .save(&data, true)
        .expect("save");

    let out = env.run(&[
        "harness",
        "best",
        "--with",
        "claude",
        "--project",
        &p,
        "write",
        "it",
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("at least two"));

    let out = env.run(&[
        "harness",
        "best",
        "--with",
        "claude,codex",
        "--trust",
        "--project",
        &p,
        "make",
        "a.txt",
        "good",
    ]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let row = |id: &str| {
        text.lines()
            .find(|l| l.trim_start().starts_with(&format!("{id} ")))
            .unwrap_or_else(|| panic!("no {id} in:\n{text}"))
            .to_owned()
    };
    let (a1, a2) = (row("a1"), row("a2"));
    assert!(
        a1.contains("Claude Code") && a1.contains("tests passed") && a1.contains("best-"),
        "{a1}"
    );
    assert!(
        a2.contains("Codex CLI") && a2.contains("tests failed") && a2.contains("+1 -1 in 1 file"),
        "{a2}"
    );
    assert!(text.contains("2 of 2 tasks done"), "{text}");
    // The attempts are worktrees, as `termos worktree` sees them.
    let list = env.run_in(&project, &["worktree", "list"]);
    let list = String::from_utf8_lossy(&list.stdout);
    assert_eq!(
        list.lines()
            .filter(|l| l.trim_start().starts_with("best-"))
            .count(),
        2,
        "{list}"
    );
    assert!(list.contains("1 commit"), "{list}");
}

/// A project in git with `files`, and a Claude Code that does `work` in each
/// task (its calls are in `calls` beside the project).
struct Planned {
    _bin: tempfile::TempDir,
    env: std::sync::Arc<common::Env>,
    project: std::path::PathBuf,
    plan: std::path::PathBuf,
}

fn planned(work: &str, files: &[(&str, &str)]) -> Planned {
    let bin = tempfile::tempdir().expect("tempdir");
    let done = serde_json::json!({"type": "result", "subtype": "success", "is_error": false,
        "result": "All tests pass.", "usage": {"input_tokens": 3, "output_tokens": 2}});
    script(
        &bin.path().join("claude"),
        &format!(
            "{VERSION}cat > /dev/null\necho x >> \"$HOME/calls\"\n{work}\nprintf '%s\\n' '{done}'\n"
        ),
    );
    // No sandbox works here, on every system.
    script(
        &bin.path().join("bwrap"),
        "echo 'bwrap: setting up uid map: Permission denied' >&2\nexit 1\n",
    );
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let env = common::Env::with_vars("", vec![("PATH", path.into())]);
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    for (name, text) in files {
        std::fs::write(project.join(name), text).expect("write");
    }
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Fixture"],
        &["config", "user.email", "fixture@example.com"],
        &["config", "commit.gpgsign", "false"],
        &["add", "-A"],
        &["commit", "-q", "-m", "first"],
    ] {
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(args)
            .status();
        assert!(git.expect("git").success(), "git {args:?}");
    }
    let plan = env.path().join("plan.json");
    let task = serde_json::json!({"goal": "g", "summary": "s", "tasks": [
        {"id": "t1", "kind": "coding", "title": "Do it", "prompt": "Do it."}]});
    std::fs::write(&plan, task.to_string()).expect("plan");
    Planned {
        _bin: bin,
        env,
        project,
        plan,
    }
}

impl Planned {
    /// `termos harness run` with this plan.
    fn args(&self) -> Vec<&str> {
        vec![
            "harness",
            "run",
            "--project",
            self.project.to_str().expect("text"),
            "--plan",
            self.plan.to_str().expect("text"),
        ]
    }

    /// Its checks may run here (D-140).
    fn allow(&self) {
        let data = self.env.paths().data_dir;
        termos_devkit::trust::unsandboxed_checks(Some(&data), &self.project)
            .save(&data, true)
            .expect("save");
    }

    fn run(&self, more: &[&str]) -> (bool, String) {
        let args = [&self.args()[..], more].concat();
        let out = self.env.run(&args);
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let all = text(&out.stdout) + &text(&out.stderr);
        (out.status.success(), all)
    }
}

#[test]
fn a_plan_whose_work_fails_its_checks_exits_with_an_error() {
    for (work, ok) in [("echo good > a.txt", true), ("echo bad > a.txt", false)] {
        let p = planned(
            work,
            &[
                ("Makefile", "test:\n\t@grep -q good a.txt\n"),
                ("a.txt", "good\n"),
            ],
        );
        p.allow();
        let (success, text) = p.run(&["--yes"]);
        assert_eq!(success, ok, "{text}");
        assert!(text.contains("1 of 1 tasks done"), "{text}");
        let end = "Checks on the result: test failed (exit status";
        assert_eq!(text.contains(end), !ok, "{text}");
        assert_eq!(text.contains("though its checks fail"), !ok, "{text}");
    }
}

/// What did not happen is as visible as what did.
#[test]
fn what_was_not_set_up_or_not_checked_is_printed() {
    let p = planned(
        "echo x > a.txt",
        &[(
            "termos.toml",
            "[worktree]\nsetup = \"sleep 1; echo cannot reach the registry; exit 7\"\n",
        )],
    );
    let (success, text) = p.run(&["--yes", "--trust"]);
    assert!(success, "{text}");
    for want in [
        "Setting up the plan's worktree: sleep 1;",
        "exit 7` failed (exit status 7): cannot reach the registry",
        "note: The work is merged unchecked: TermOS found no check, lint or test task.",
        "The work is unchecked: TermOS ran no check on it.",
    ] {
        assert!(text.contains(want), "{want:?} in:\n{text}");
    }
}

/// Nothing has begun when a question is open, so Ctrl-C ends the command
/// there and then, without Enter.
#[test]
fn ctrl_c_at_a_question_ends_the_command() {
    let p = planned(
        "echo x > a.txt",
        &[("Makefile", "test:\n\t@true\n"), ("a.txt", "good\n")],
    );
    const UNSANDBOXED: &str = "Run them without a sandbox, here and from now on?";
    let yes = [&p.args()[..], &["--yes"]].concat();
    let project = p.project.to_str().expect("text");
    let best = "harness best --with claude:2 --project";
    let best = best.split(' ').chain([project, "Do it."]).collect();
    for (args, question) in [
        (yes, UNSANDBOXED),
        (best, UNSANDBOXED),
        (p.args(), "Run it?"),
    ] {
        let mut t = common::Termos::spawn(std::sync::Arc::clone(&p.env), &args);
        t.wait_output(Duration::from_secs(30), question);
        t.send(b"\x03");
        let status = t.wait_exit(Duration::from_secs(10));
        assert!(!status.success());
    }
    assert!(!p.env.path().join("calls").exists(), "no agent was asked");
    let data = p.env.paths().data_dir;
    let answer = termos_devkit::trust::unsandboxed_checks(Some(&data), &p.project);
    assert!(answer.unanswered(), "stopping is no answer");
}
