// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos worktree` with real git (M12a, D-114): made with its ports and
//! setup, reviewed, committed, merged and archived, restored, discarded;
//! pull requests through a stand-in `gh`.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A project with one commit on `main`, an ignored `.env` and a setup
/// that writes its port.
fn project(env: &common::Env) -> PathBuf {
    let root = env.path().join("proj");
    std::fs::create_dir_all(&root).expect("mkdir");
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.com"]);
    git(&root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("a.txt"), "one\n").expect("write");
    std::fs::write(root.join(".gitignore"), ".env\nport.txt\n").expect("write");
    std::fs::write(root.join(".env"), "TOKEN=fixture\n").expect("write");
    let setup = if cfg!(windows) {
        "echo %PORT%> port.txt"
    } else {
        "echo $PORT > port.txt"
    };
    std::fs::write(
        root.join("termos.toml"),
        format!("[worktree]\nsetup = {setup:?}\n"),
    )
    .expect("write");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "first"]);
    root
}

fn run(env: &common::Env, dir: &Path, args: &[&str]) -> String {
    let out = env.run_in(dir, args);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "termos {}: {text}", args.join(" "));
    text
}

fn fails(env: &common::Env, dir: &Path, args: &[&str]) -> String {
    let out = env.run_in(dir, args);
    assert!(
        !out.status.success(),
        "termos {} should fail",
        args.join(" ")
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

const CONFIG: &str = "[worktrees]\nport-range = [47000, 47999]\nports = 4\n";

#[test]
fn worktrees_are_made_merged_archived_and_restored() {
    let env = common::Env::new(CONFIG);
    let root = project(&env);
    // The project's setup is its own command: not from a script without
    // an answer (D-131).
    let out = run(&env, &root, &["worktree", "new", "asked"]);
    assert!(
        out.contains("termos.toml  runs in a new worktree: echo")
            && out.contains("the setup was not run"),
        "{out}"
    );
    run(&env, &root, &["worktree", "discard", "asked", "--yes"]);
    let out = run(
        &env,
        &root,
        &["worktree", "new", "--title", "Add docs", "--trust"],
    );
    assert!(out.contains("is trusted"), "{out}");
    assert!(run(&env, &root, &["trust", "--list"]).contains("trusted"));
    assert!(
        out.contains("worktree add-docs on termos/add-docs (from main)"),
        "{out}"
    );
    assert!(out.contains("copied .env"), "{out}");
    let wt = env
        .paths()
        .data_dir
        .join("worktrees")
        .read_dir()
        .expect("worktrees")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("the repository's folder")
        .join("add-docs");
    assert!(wt.join(".env").exists(), "the ignored file came along");
    // The setup ran there, with the worktree's first port.
    let port: u16 = std::fs::read_to_string(wt.join("port.txt"))
        .expect("port.txt")
        .trim()
        .parse()
        .expect("a port");
    assert!((47000..=47999).contains(&port));
    let envs = run(&env, &wt, &["worktree", "env"]);
    assert!(envs.contains(&format!("PORT={port}")), "{envs}");
    assert!(envs.contains("TERMOS_PORT_3="), "{envs}");
    assert!(envs.contains("TERMOS_WORKTREE=add-docs"), "{envs}");

    let list = run(&env, &root, &["worktree", "list"]);
    assert!(
        list.contains("add-docs") && list.contains("no changes"),
        "{list}"
    );
    // A second one: its own ports, its own name.
    let out = run(&env, &root, &["worktree", "new", "--no-setup"]);
    assert!(out.contains("worktree task-1"), "{out}");
    assert!(fails(&env, &root, &["worktree", "new", "task-1"]).contains("already has a worktree"));

    // Review: an edit and a new file, then a commit.
    std::fs::write(wt.join("a.txt"), "one\ntwo\n").expect("write");
    std::fs::write(wt.join("docs.md"), "# Docs\n").expect("write");
    let status = run(&env, &root, &["worktree", "status", "add-docs"]);
    assert!(status.contains("M a.txt  +1 -0"), "{status}");
    assert!(status.contains("? docs.md  +1 -0"), "{status}");
    let diff = run(&env, &wt, &["worktree", "diff"]);
    assert!(diff.contains("+two") && diff.contains("+# Docs"), "{diff}");
    assert!(fails(&env, &wt, &["worktree", "merge"]).contains("not committed"));
    run(&env, &wt, &["worktree", "commit", "-m", "Docs"]);

    // Merged into main, archived, its branch gone.
    let out = run(&env, &root, &["worktree", "merge", "add-docs"]);
    assert!(
        out.contains("main moved forward") && out.contains("archived add-docs"),
        "{out}"
    );
    assert!(root.join("docs.md").exists());
    assert!(!wt.exists());
    let list = run(&env, &root, &["worktree", "list"]);
    assert!(!list.contains("add-docs"), "{list}");
    let all = run(&env, &root, &["worktree", "list", "--all"]);
    assert!(
        all.contains("add-docs") && all.contains("archived"),
        "{all}"
    );

    // Restored from what was kept, then discarded and forgotten.
    let out = run(&env, &root, &["worktree", "restore", "add-docs"]);
    assert!(out.contains("restored add-docs"), "{out}");
    assert!(wt.join("docs.md").exists() && wt.join(".env").exists());
    std::fs::write(wt.join("scratch.txt"), "x").expect("write");
    assert!(fails(&env, &root, &["worktree", "archive", "add-docs"]).contains("untracked"));
    run(&env, &root, &["worktree", "discard", "add-docs", "--yes"]);
    assert!(!wt.exists());
    run(&env, &root, &["worktree", "forget", "add-docs"]);
    let all = run(&env, &root, &["worktree", "list", "--all"]);
    assert!(!all.contains("add-docs") && all.contains("task-1"), "{all}");
    assert!(fails(&env, env.path(), &["worktree", "status"]).contains("not in a worktree"));
}

/// A stand-in for `gh`, first on the `PATH`, and where it notes what it was
/// called with.
#[cfg(unix)]
fn with_gh() -> (tempfile::TempDir, PathBuf, std::sync::Arc<common::Env>) {
    let bin = tempfile::tempdir().expect("tempdir");
    let calls = bin.path().join("calls");
    let gh = bin.path().join("gh");
    common::write_script(
        &gh,
        &format!(
            "#!/bin/sh\nprintf '%s|' \"$@\" > '{}'\necho https://github.com/owner/repo/pull/7\n",
            calls.display()
        ),
    );
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let env = common::Env::with_vars(CONFIG, vec![("PATH", path.into())]);
    (bin, calls, env)
}

/// Gives the project a GitHub remote whose pushes land in a bare repository
/// here: that one.
#[cfg(unix)]
fn on_github(env: &common::Env, root: &Path) -> PathBuf {
    let bare = env.path().join("remote.git");
    git(
        env.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            &bare.to_string_lossy(),
        ],
    );
    let url = "https://github.com/owner/repo.git";
    git(root, &["remote", "add", "origin", url]);
    git(
        root,
        &[
            "config",
            &format!("url.{}.pushInsteadOf", bare.display()),
            url,
        ],
    );
    git(root, &["push", "-q", "origin", "main"]);
    bare
}

/// The worktree `fix`, "Fix the bug".
#[cfg(unix)]
fn fix(env: &common::Env, root: &Path) -> PathBuf {
    let new = ["worktree", "new", "fix", "--title", "Fix the bug"];
    run(env, root, &[&new[..], &["--no-setup"]].concat());
    let status = run(env, root, &["worktree", "status", "fix"]);
    PathBuf::from(status.lines().nth(2).expect("its folder").trim())
}

/// A failure is said wherever the work goes on: by its status, to whoever
/// merges it, and to whoever reads the pull request. A run of a part of the
/// checks takes nothing of that back.
#[cfg(unix)]
#[test]
fn checks_that_fail_are_told_wherever_the_work_goes() {
    let (_bin, calls, env) = with_gh();
    let root = project(&env);
    let make = "check:\n\t@true\ntest:\n\t@printf 'not ok 1 - adds\\n1..1\\n'; exit 1\n";
    std::fs::write(root.join("Makefile"), make).expect("write");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "checks"]);
    on_github(&env, &root);
    let wt = fix(&env, &root);
    let status = || run(&env, &root, &["worktree", "status", "fix"]);
    assert!(!status().contains("checks:"), "they never ran");
    let commit = |file: &str, text: &str| {
        std::fs::write(wt.join(file), text).expect("write");
        run(&env, &wt, &["worktree", "commit", "-m", "Fix it"]);
    };
    commit("fix.txt", "fixed\n");
    // Without a sandbox, as not every system has one.
    let check = |more: &[&str]| {
        let args = [&["check", "--no-sandbox"], more].concat();
        env.run_in(&wt, &args).status.code()
    };
    assert_eq!(check(&[]), Some(0));
    assert!(
        status().contains("  checks: check passed · test not run · run without a sandbox\n"),
        "{}",
        status()
    );
    assert_eq!(check(&["--all"]), Some(1));
    let failed = "test failed (exit status 2); check passed";
    assert!(
        status().contains(&format!("  checks: {failed} · run")),
        "{}",
        status()
    );
    assert_eq!(check(&[]), Some(0), "only a part of them");
    assert!(
        status().contains(&format!("  checks: {failed} · run")),
        "{}",
        status()
    );

    let out = run(&env, &root, &["worktree", "pr", "fix"]);
    assert!(
        out.contains(&format!(
            "! its checks fail, which the pull request says: {failed}"
        )),
        "{out}"
    );
    let args = std::fs::read_to_string(&calls).expect("gh ran");
    assert!(
        args.contains(&format!("The project's checks fail on this: {failed}.")),
        "{args}"
    );

    // An agent that changes the check has it pass, also with a commit of its
    // own.
    commit(
        "Makefile",
        &make.replace("exit 1", "true").replace("not ok", "ok"),
    );
    assert!(
        status().contains(&format!(
            "{failed} · run without a sandbox (before the last changes)"
        )),
        "{}",
        status()
    );
    let out = run(&env, &wt, &["check", "--no-sandbox", "--all"]);
    assert!(
        out.contains("not what it was when this worktree was made: check, test"),
        "{out}"
    );
    assert!(
        status().contains("checks: check, test passed · the checks themselves were changed"),
        "{}",
        status()
    );
    let out = run(&env, &root, &["worktree", "pr", "fix"]);
    assert!(!out.contains("checks fail"), "{out}");
    // The very code from before has its result again.
    commit("Makefile", make);
    let out = run(&env, &root, &["worktree", "merge", "fix"]);
    assert!(
        out.contains("main moved forward") && out.contains(&format!("! its checks fail: {failed}")),
        "{out}"
    );
}

#[cfg(unix)]
#[test]
fn pull_requests_go_through_gh_or_the_forge_page() {
    let (_bin, calls, env) = with_gh();
    let root = project(&env);
    let bare = on_github(&env, &root);
    let wt = fix(&env, &root);
    assert!(fails(&env, &root, &["worktree", "pr", "fix"]).contains("no commits"));
    std::fs::write(wt.join("fix.txt"), "fixed\n").expect("write");
    run(&env, &wt, &["worktree", "commit", "-m", "Fix it"]);
    let out = run(&env, &root, &["worktree", "pr", "fix", "--draft"]);
    assert!(
        out.contains("pull request https://github.com/owner/repo/pull/7"),
        "{out}"
    );
    let args = std::fs::read_to_string(&calls).expect("gh ran");
    assert!(
        args.starts_with(
            "pr|create|--base|main|--head|termos/fix|--title|Fix the bug|--body|Fix the bug"
        ),
        "{args}"
    );
    assert!(
        args.contains("- Fix it") && args.ends_with("--draft|"),
        "{args}"
    );
    assert!(
        git(&bare, &["branch", "--list", "termos/fix"]).contains("termos/fix"),
        "pushed"
    );
    let list = run(&env, &root, &["worktree", "list"]);
    assert!(
        list.contains("https://github.com/owner/repo/pull/7"),
        "{list}"
    );

    // Without gh: pushed, and the page to open one. Only git is on
    // `PATH`, so no real gh (CI runners have one) is ever reached.
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH");
    let only_git = tempfile::tempdir().expect("tempdir");
    std::os::unix::fs::symlink(&real_git, only_git.path().join("git")).expect("link");
    std::fs::write(wt.join("more.txt"), "more\n").expect("write");
    run(&env, &wt, &["worktree", "commit", "-m", "More"]);
    let out = env
        .command_in(&root, &["worktree", "pr", "fix"])
        .env("PATH", only_git.path())
        .output()
        .expect("termos");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.contains("https://github.com/owner/repo/compare/main...termos/fix?expand=1"),
        "{out}"
    );
}

/// In the desktop: a worktree opens as a workspace named after it, its
/// server started and every pane there given its ports; its review window
/// lists what changed.
#[cfg(unix)]
#[test]
fn a_worktree_opens_as_a_workspace_with_its_ports() {
    use std::time::Duration;
    const T: Duration = Duration::from_secs(30);
    let env = common::Env::new(&format!("{CONFIG}agent = \"none\"\n"));
    let root = project(&env);
    std::fs::write(
        root.join("termos.toml"),
        "[worktree]\nservers = \"echo serving-on-$PORT\"\n",
    )
    .expect("write");
    git(&root, &["commit", "-qam", "servers"]);
    run(&env, &root, &["worktree", "new", "wt1", "--no-setup"]);
    let port = run(&env, &root, &["worktree", "env", "wt1"])
        .lines()
        .find_map(|l| l.strip_prefix("PORT=").map(str::to_owned))
        .expect("PORT");

    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    // The server is the repository's own command: not before it is trusted
    // (D-131).
    run(&env, &root, &["worktree", "new", "wt0", "--no-setup"]);
    assert!(
        env.run(&["msg", "worktree.open", r#"{"arg": "wt0"}"#])
            .status
            .success()
    );
    t.wait_for("why the server is not there", T, |s| {
        s.contains("servers were not started") && !s.contains("serving-on")
    });
    run(&env, &root, &["trust", "--yes"]);
    assert!(
        env.run(&["msg", "worktree.open", r#"{"arg": "wt1"}"#])
            .status
            .success()
    );
    t.wait_for("its server, with its port", T, |s| {
        s.contains(&format!("serving-on-{port}")) && s.contains("wt1")
    });
    // The shell beside it has the ports too.
    t.send(b"echo shell-port-$TERMOS_PORT_0\r");
    t.wait_for("the shell's port", T, |s| {
        s.contains(&format!("shell-port-{port}"))
    });
    // Opening it again selects it rather than making another.
    assert!(
        env.run(&["msg", "worktree.open", r#"{"arg": "wt1"}"#])
            .status
            .success()
    );
    let tabs = t.screen().lines().last().unwrap_or_default().to_owned();
    assert_eq!(tabs.matches("wt1").count(), 1, "{tabs}");

    // A change, then its review.
    let wt = run(&env, &root, &["worktree", "status", "wt1"])
        .lines()
        .nth(1)
        .expect("its folder")
        .trim()
        .to_owned();
    std::fs::write(PathBuf::from(wt).join("a.txt"), "one\nreviewed\n").expect("write");
    assert!(
        env.run(&["msg", "worktree.review", r#"{"arg": "wt1"}"#])
            .status
            .success()
    );
    t.wait_for("the review window", T, |s| {
        s.contains("Review: wt1") && s.contains("M a.txt") && s.contains("+ reviewed")
    });
}

/// Review comments reach the worktree's agent: typed into its pane while
/// it runs, else its first message when a new one starts there.
#[cfg(unix)]
#[test]
fn review_comments_reach_the_agent() {
    use std::time::Duration;
    const T: Duration = Duration::from_secs(30);
    let bin = tempfile::tempdir().expect("tempdir");
    let heard = bin.path().join("heard");
    let claude = bin.path().join("claude");
    common::write_script(
        &claude,
        &format!(
            "#!/bin/sh\necho \"started: $*\" >> '{h}'\nprintf 'stand-in claude\\033[?2004h\\n'\nwhile IFS= read -r line; do echo \"heard: $line\" >> '{h}'; done\n",
            h = heard.display()
        ),
    );
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let env = common::Env::with_vars(
        &format!("{CONFIG}agent = \"claude\"\n[agents.skills]\ninstall = false\n"),
        vec![("PATH", path.into())],
    );
    let root = project(&env);
    run(&env, &root, &["worktree", "new", "wt2", "--no-setup"]);
    let wt = run(&env, &root, &["worktree", "status", "wt2"])
        .lines()
        .nth(1)
        .expect("its folder")
        .trim()
        .to_owned();
    std::fs::write(PathBuf::from(&wt).join("a.txt"), "one\nchanged\n").expect("write");
    let log = || std::fs::read_to_string(&heard).unwrap_or_default();
    let wait = |what: &str, ok: &dyn Fn(&str) -> bool| {
        let end = std::time::Instant::now() + T;
        while !ok(&log()) {
            assert!(
                std::time::Instant::now() < end,
                "timed out waiting for {what}: {}",
                log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    assert!(
        env.run(&["msg", "worktree.open", r#"{"arg": "wt2"}"#])
            .status
            .success()
    );
    t.wait_for("the agent", T, |s| s.contains("stand-in claude"));
    wait("the agent's start", &|l| l.starts_with("started: "));

    // A comment on the changed file, sent: typed into the running agent.
    let comment = |t: &common::Termos, text: &str| {
        assert!(
            env.run(&["msg", "worktree.review", r#"{"arg": "wt2"}"#])
                .status
                .success()
        );
        t.wait_for("the review", T, |s| {
            s.contains("Review: wt2") && s.contains("M a.txt")
        });
        t.send(b"c");

        t.wait_for("the comment line", T, |s| s.contains("Comment on a.txt"));
        t.send(text.as_bytes());
        t.send(b"\r");
        t.wait_for("the comment", T, |s| s.contains("[Send to agent (1)]"));
        t.send(b"s");
    };
    comment(&t, "please keep it short");
    t.wait_for("the review closed", T, |s| !s.contains("Review: wt2"));
    wait("the comment in the agent", &|l| {
        l.contains("Review comments on your changes in this worktree (branch termos/wt2):")
            && l.contains("heard: - a.txt: please keep it short")
    });

    // No agent running: a new one there starts with them.
    let panes = env.run(&["msg", "pane.list"]);
    let list: serde_json::Value = serde_json::from_slice(&panes.stdout).expect("json");
    let agent = list
        .as_array()
        .into_iter()
        .flatten()
        .chain(
            list.get("panes")
                .and_then(|p| p.as_array())
                .into_iter()
                .flatten(),
        )
        .find(|p| {
            p["title"]
                .as_str()
                .is_some_and(|t| t.starts_with("agent: claude"))
        })
        .and_then(|p| p["id"].as_u64())
        .unwrap_or_else(|| panic!("no agent pane in {list}"));
    assert!(
        env.run(&["msg", "pane.kill", &format!(r#"{{"pane": {agent}}}"#)])
            .status
            .success()
    );
    comment(&t, "and add a test");
    wait("a new agent with them", &|l| {
        l.rsplit("started: ").next().is_some_and(|last| {
            last.starts_with("Review comments") && last.contains("- a.txt: and add a test")
        })
    });
}

/// Credentials stop a commit, a merge and a push unless they are let
/// through (D-131).
#[test]
fn credentials_do_not_leave_a_worktree_unnoticed() {
    let env = common::Env::new(CONFIG);
    let root = project(&env);
    std::fs::write(root.join(".env"), "API_KEY=q8w7e6r5t4y3u2\n").expect("write");
    let out = run(&env, &root, &["worktree", "new", "keys", "--no-setup"]);
    let wt = out
        .lines()
        .find_map(|l| l.split(" in ").nth(1))
        .map(PathBuf::from)
        .expect("the folder");
    std::fs::write(wt.join("a.txt"), "one\nkey = q8w7e6r5t4y3u2\n").expect("write");
    let err = fails(&env, &wt, &["worktree", "commit", "-m", "x"]);
    assert!(err.contains("a.txt:2  API_KEY from .env"), "{err}");
    assert!(!err.contains("q8w7"), "{err}");
    run(
        &env,
        &wt,
        &["worktree", "commit", "-m", "x", "--allow-secrets"],
    );
    let err = fails(&env, &wt, &["worktree", "merge"]);
    assert!(err.contains("API_KEY from .env"), "{err}");
    let err = fails(&env, &wt, &["worktree", "pr"]);
    assert!(err.contains("API_KEY from .env"), "{err}");
    // From the main checkout: Windows does not remove a folder in use.
    run(
        &env,
        &root,
        &["worktree", "merge", "keys", "--allow-secrets"],
    );
}

/// A worktree made from a pane: it asks what for, brings the changes that
/// are not committed when told to, and its agent starts with the task
/// (D-134).
#[cfg(unix)]
#[test]
fn a_new_worktree_knows_its_task_and_brings_changes() {
    use std::time::Duration;
    const T: Duration = Duration::from_secs(30);
    let bin = tempfile::tempdir().expect("tempdir");
    common::write_script(
        &bin.path().join("claude"),
        "#!/bin/sh\necho \"claude got: [$*] in $(basename \"$PWD\")\"\ncat a.txt\nexec sleep 60\n",
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = common::Env::with_vars(
        &format!("{CONFIG}agent = \"claude\"\n[agents.external.claude]\nsandbox = false\n"),
        vec![("PATH", path.into())],
    );
    let root = project(&env);
    std::fs::write(root.join("a.txt"), "not-committed-yet\n").expect("write");
    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    let exe = env!("CARGO_BIN_EXE_termos");
    t.send(
        format!(
            "cd '{}' && '{exe}' worktree new --open --no-setup\r",
            root.display()
        )
        .as_bytes(),
    );
    t.wait_for("what it is for", T, |s| s.contains("What is the task?"));
    t.send(b"fix the login\r");
    t.wait_for("the changes", T, |s| {
        s.contains("Copy them into the worktree?")
    });
    t.send(b"y\r");
    t.wait_for("its agent, with the task and the changes", T, |s| {
        s.contains("claude got: [fix the login] in fix") && s.contains("not-committed-yet")
    });
    // Still here too, and said where nobody can be asked.
    assert!(git(&root, &["status", "--porcelain"]).contains("a.txt"));
    let text = run(&env, &root, &["worktree", "new", "plain", "--no-setup"]);
    assert!(text.contains("--with-changes"), "{text}");
    let text = run(
        &env,
        &root,
        &["worktree", "new", "more", "--no-setup", "--with-changes"],
    );
    assert!(text.contains("1 changed, 0 new"), "{text}");
}

/// Two repositories, each with a worktree of one name: a review and all it
/// does is about the one in its folder.
#[cfg(unix)]
#[test]
fn worktrees_of_one_name_are_told_apart() {
    use std::time::Duration;
    const T: Duration = Duration::from_secs(30);
    let bin = tempfile::tempdir().expect("tempdir");
    let heard = bin.path().join("heard");
    common::write_script(
        &bin.path().join("claude"),
        &format!(
            "#!/bin/sh\necho \"in $PWD: $*\" >> '{}'\nexec sleep 60\n",
            heard.display()
        ),
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = common::Env::with_vars(
        &format!(
            "{CONFIG}agent = \"claude\"\n[agents.external.claude]\nsandbox = false\n[agents.skills]\ninstall = false\n"
        ),
        vec![("PATH", path.into())],
    );
    let mine = project(&env);
    let other = env.path().join("other");
    git(env.path(), &["clone", "-q", "proj", "other"]);
    let made = |root: &Path| {
        let out = run(&env, root, &["worktree", "new", "same", "--no-setup"]);
        let folder = out.lines().find_map(|l| l.split(" in ").nth(1));
        std::fs::canonicalize(folder.expect("its folder")).expect("there")
    };
    let (mine, other) = (made(&mine), made(&other));
    assert_ne!(mine, other);
    for (dir, text) in [(&mine, "one\nmine\n"), (&other, "one\nother\n")] {
        std::fs::write(dir.join("a.txt"), text).expect("write");
    }
    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    // The other one is open as a workspace, with its agent.
    t.send(format!("cd '{}'\r", other.display()).as_bytes());
    t.wait_for("the folder", T, |s| s.matches("$ ").count() > 1);
    let msg = |method: &str, arg: &str| {
        let arg = serde_json::json!({ "arg": arg }).to_string();
        assert!(env.run(&["msg", method, &arg]).status.success());
    };
    msg("worktree.open", "same");
    let log = || std::fs::read_to_string(&heard).unwrap_or_default();
    let wait = |what: &str, ok: &dyn Fn() -> bool| {
        let end = std::time::Instant::now() + T;
        while !ok() {
            assert!(
                std::time::Instant::now() < end,
                "timed out waiting for {what}: {}\n{}",
                log(),
                t.screen()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let in_other = format!("in {}: ", other.display());
    wait("the other's agent", &|| log().contains(&in_other));

    // Comments on mine start an agent in mine, though one of the other's
    // runs in a workspace of that name.
    msg("review.open", &mine.display().to_string());
    t.wait_for("my change", T, |s| {
        s.contains("Review: same") && s.contains("+ mine")
    });
    t.send(b"conly mine\r");
    t.wait_for("the comment", T, |s| s.contains("[Send to agent (1)]"));
    t.send(b"s");
    let in_mine = format!("in {}: Review comments", mine.display());
    wait("an agent in mine", &|| log().contains(&in_mine));
    assert_eq!(log().matches("only mine").count(), 1, "{}", log());

    // Thrown away: this one.
    msg("review.open", &mine.display().to_string());
    t.wait_for("my change again", T, |s| s.contains("+ mine"));
    t.send(b"d");
    t.wait_for("the question", T, |s| s.contains("Discard same"));
    t.send(b"y\r");
    wait("it is gone", &|| !mine.exists());
    assert!(other.join("a.txt").exists());
}
