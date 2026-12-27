// SPDX-License-Identifier: GPL-3.0-or-later
//! Reviewing the project you have open (M14c, D-139), with real git: an
//! agent typed into a shell gets the comments, the editor opens at the
//! line, and a commit shows what it has and asks first.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
const T: Duration = Duration::from_secs(30);

fn git(dir: &Path, args: &[&str]) -> String {
    let mut git = Command::new("git");
    // Asked while `termos commit` works, a `git status` must not have the
    // index's lock when that needs it.
    git.env("GIT_OPTIONAL_LOCKS", "0");
    let out = git.arg("-C").arg(dir).args(args).output();
    let out = out.expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(root: &Path, name: &str, text: &str) {
    std::fs::write(root.join(name), text).expect("write");
}

/// A project with a commit on `main`, changed since: a file staged and
/// changed again, one only changed, one new.
fn project(env: &common::Env) -> PathBuf {
    let root = env.path().join("api");
    std::fs::create_dir_all(root.join("src")).expect("mkdir");
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.com"]);
    git(&root, &["config", "commit.gpgsign", "false"]);
    write(&root, "a.txt", "one\n");
    write(&root, "src/login.rs", "fn login() {\n    check(user)\n}\n");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "first"]);
    write(&root, "a.txt", "one\ntwo\n");
    git(&root, &["add", "a.txt"]);
    write(&root, "a.txt", "one\ntwo\nthree\n");
    write(
        &root,
        "src/login.rs",
        "fn login() {\n    check(user, password)\n}\n",
    );
    write(&root, "notes.md", "new\n");
    root
}

fn termos(env: &common::Env, dir: &Path, args: &[&str]) -> (bool, String) {
    let out = env.run_in(dir, args);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// From a script the answer is given; without one nothing happens. What
/// was staged is committed as it was staged.
#[test]
fn a_commit_is_asked_for() {
    let env = common::Env::new("");
    let root = project(&env);
    let before = git(&root, &["status", "--porcelain"]);
    let (ok, said) = termos(&env, &root, &["commit", "-m", "x"]);
    assert!(!ok && said.contains("--all or --staged"), "{said}");
    for shown in [
        "api, on main: changed since the last commit",
        "M a.txt  +2 -0  staged as +1 -0, changed since",
        "M src/login.rs  +1 -1",
        "? notes.md  +1 -0",
    ] {
        assert!(said.contains(shown), "{shown}: {said}");
    }
    assert_eq!(git(&root, &["status", "--porcelain"]), before);

    let (ok, said) = termos(&env, &root, &["commit", "--staged", "-m", "two"]);
    assert!(ok && said.contains("termos: committed "), "{said}");
    assert_eq!(git(&root, &["show", "HEAD:a.txt"]), "one\ntwo\n");
    assert_eq!(
        git(&root, &["status", "--porcelain"]),
        " M a.txt\n M src/login.rs\n?? notes.md\n"
    );
    // Everything, from a folder inside.
    let (ok, said) = termos(&env, &root.join("src"), &["commit", "--all", "-m", "all"]);
    assert!(ok, "{said}");
    assert_eq!(git(&root, &["status", "--porcelain"]), "");
    assert_eq!(git(&root, &["show", "HEAD:notes.md"]), "new\n");
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(ok && said.contains("nothing to commit"), "{said}");
}

/// The user's hooks run, also over what TermOS staged; when one says no,
/// nothing has changed.
#[cfg(unix)]
#[test]
fn a_refused_commit_leaves_no_trace() {
    let env = common::Env::new("");
    let root = project(&env);
    let hook = root.join(".git/hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().expect("a folder")).expect("mkdir");
    common::write_script(&hook, "#!/bin/sh\necho 'the hook says no'\nexit 1\n");
    let before = git(&root, &["status", "--porcelain"]);
    let staged = git(&root, &["diff", "--cached"]);
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(!ok, "{said}");
    assert!(said.contains("the hook says no"), "{said}");
    assert!(said.contains("nothing was committed"), "{said}");
    assert_eq!(git(&root, &["status", "--porcelain"]), before);
    assert_eq!(git(&root, &["diff", "--cached"]), staged);
    // One that formats and stages what it formatted.
    common::write_script(
        &hook,
        "#!/bin/sh\necho formatted > notes.md\ngit add notes.md\n",
    );
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(ok, "{said}");
    assert_eq!(git(&root, &["show", "HEAD:notes.md"]), "formatted\n");
    assert_eq!(git(&root, &["status", "--porcelain"]), "");
}

/// The commit is the user's, whatever hooks or an agent do around it: git's
/// own index is the one in use, as with `git commit` by hand.
#[cfg(unix)]
#[test]
fn a_commit_survives_what_happens_around_it() {
    let env = common::Env::new("");
    let root = project(&env);
    let hooks = root.join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("mkdir");
    // A test suite in a hook makes a repository of its own.
    common::write_script(
        &hooks.join("pre-commit"),
        "#!/bin/sh\nT=$(mktemp -d) && cd \"$T\" && git init -q && touch fixture.txt && git add fixture.txt && rm -rf \"$T\"\n",
    );
    // Right after the commit an agent makes one.
    common::write_script(
        &hooks.join("post-commit"),
        "#!/bin/sh\n[ -e agent.py ] && exit 0\necho x > agent.py\ngit add agent.py\ngit commit -q -m 'agent work'\n",
    );
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "mine"]);
    assert!(ok, "{said}");
    assert!(said.contains(" mine\n"), "the user's is named: {said}");
    assert_eq!(git(&root, &["status", "--porcelain"]), "");
    assert_eq!(
        git(&root, &["log", "--format=%s", "--name-status", "-2"]),
        "agent work\n\nA\tagent.py\nmine\n\nM\ta.txt\nA\tnotes.md\nM\tsrc/login.rs\n"
    );
}

/// A tool cloned into the project keeps its own history: everything else is
/// committed.
#[test]
fn a_repository_inside_stays_out() {
    let env = common::Env::new("");
    let root = project(&env);
    git(env.path(), &["clone", "-q", "api", "api/tool"]);
    // Git itself stops at one without a commit.
    std::fs::create_dir(root.join("begun")).expect("mkdir");
    git(&root.join("begun"), &["init", "-q"]);
    write(&root.join("begun"), "f", "x\n");
    let (_, said) = termos(&env, &root, &["commit", "-m", "x"]);
    assert!(
        said.contains("? tool/  a repository of its own  not in the commit"),
        "{said}"
    );
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(ok, "{said}");
    assert_eq!(
        git(&root, &["status", "--porcelain"]),
        "?? begun/\n?? tool/\n"
    );
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(ok && said.contains("nothing to commit"), "{said}");
    assert!(root.join("tool/.git").is_dir());
    // Staged as a link by somebody's `git add -A`.
    git(&root, &["add", "tool"]);
    write(&root, "a.txt", "again\n");
    let (_, said) = termos(&env, &root, &["commit", "-m", "x"]);
    assert!(said.contains("only a link to it"), "{said}");
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(ok && said.contains("tool stays out"), "{said}");
}

/// What a hook, or an agent while it runs, stages goes into the commit, as
/// with git by hand: it is said, credentials above all.
#[cfg(unix)]
#[test]
fn what_is_staged_during_the_hook_is_named() {
    let env = common::Env::new("");
    let root = project(&env);
    let hooks = root.join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("mkdir");
    let key = format!("AKIA{}", "Q3EGTX5M7PLKJW2N");
    common::write_script(
        &hooks.join("pre-commit"),
        &format!("#!/bin/sh\necho 'id = {key}' > theirs.txt\ngit add theirs.txt\n"),
    );
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(ok, "{said}");
    assert!(said.contains("staged meanwhile: theirs.txt"), "{said}");
    assert!(
        said.contains("credentials: theirs.txt:1 (an AWS access key)"),
        "{said}"
    );
    assert!(!said.contains(&key), "{said}");
}

/// In a worktree the user made, hooks find what git by hand gives them: with
/// a folder named for git, one that works in another repository would write
/// this one's files there.
#[cfg(unix)]
#[test]
fn hooks_in_a_linked_worktree_see_what_git_gives_them() {
    let env = common::Env::new("");
    let root = project(&env);
    git(&root, &["worktree", "add", "-q", "../linked"]);
    let linked = env.path().join("linked");
    let hooks = root.join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("mkdir");
    common::write_script(
        &hooks.join("pre-commit"),
        &format!(
            "#!/bin/sh\nenv | grep -E '^GIT_(DIR|WORK_TREE|INDEX_FILE|PREFIX)=' | sed 's/=.*//' | sort > '{}'\n",
            env.path().join("seen").display()
        ),
    );
    let seen = || std::fs::read_to_string(env.path().join("seen")).expect("the hook ran");
    write(&linked, "a.txt", "by hand\n");
    git(&linked, &["commit", "-qam", "by hand"]);
    let by_hand = seen();
    write(&linked, "a.txt", "by termos\n");
    let (ok, said) = termos(&env, &linked, &["commit", "--all", "-m", "x"]);
    assert!(ok, "{said}");
    assert_eq!(seen(), by_hand);
}

/// In a worktree TermOS made, its own command commits.
#[test]
fn a_worktree_has_its_own_commit() {
    let env = common::Env::new("");
    let root = project(&env);
    let (ok, said) = termos(&env, &root, &["worktree", "new", "fix", "--no-setup"]);
    assert!(ok, "{said}");
    let (_, status) = termos(&env, &root, &["worktree", "status", "fix"]);
    let folder = status.lines().nth(1).expect("its folder").trim().to_owned();
    write(Path::new(&folder), "a.txt", "x\n");
    let (ok, said) = termos(&env, Path::new(&folder), &["commit", "--all", "-m", "x"]);
    assert!(!ok && said.contains("termos worktree commit fix"), "{said}");
}

/// While the question is open or the editor is, an agent works on in the
/// folder: what was shown is committed, or it is asked again.
#[cfg(unix)]
#[test]
fn the_question_is_about_what_is_committed() {
    let place = tempfile::tempdir().expect("tempdir");
    let editor = place.path().join("editor");
    let env = common::Env::with_vars(
        "",
        vec![(
            "GIT_EDITOR",
            format!("sh -c 'echo $$ > {}; exec sleep 60'", editor.display()).into(),
        )],
    );
    let root = project(&env);
    // A program that the folder's own settings name.
    let ran = env.path().join("ran");
    std::fs::write(root.join(".git/info/attributes"), "*.md filter=x\n").expect("write");
    let program = format!("sh -c 'echo x >> {}; cat'", ran.display());
    git(&root, &["config", "filter.x.clean", &program]);
    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    let command = format!(
        "cd '{}' && '{}' commit",
        root.display(),
        env!("CARGO_BIN_EXE_termos")
    );
    let asks = "or [n]othing?";
    // What is typed before the question is there is no answer to it.
    let then_asks = |s: &str, after| s.rsplit_once(after).is_some_and(|(_, s)| s.contains(asks));
    t.send(format!("{command} -m mine\r").as_bytes());
    t.wait_for("the question", T, |s| s.contains(asks));
    assert!(
        t.screen().contains("settings name programs"),
        "{}",
        t.screen()
    );
    assert!(!ran.exists(), "nothing of the folder's runs before a yes");
    write(&root, "agent.py", "x\n");
    t.send(b"a\r");
    t.wait_for("asked again", T, |s| {
        s.contains("not as it was shown any more") && then_asks(s, "? agent.py  +1 -0")
    });
    // A file somebody writes to all the time is told once.
    write(&root, "notes.md", "new\nand more\n");
    t.send(b"a\r");
    t.wait_for("told", T, |s| {
        let s = s.replace('\n', "");
        s.contains("notes.md  +2 -0  still changing") && then_asks(&s, "still changing")
    });
    write(&root, "notes.md", "new\nand more\nand more\n");
    // It commits on its own meanwhile.
    git(
        &root,
        &["commit", "-q", "-m", "agent", "--", "src/login.rs"],
    );
    t.send(b"a\r");
    t.wait_for("and again", T, |s| then_asks(s, "notes.md  +3 -0"));
    write(&root, "notes.md", "as it is then\n");
    t.send(b"a\r");
    t.wait_for("the commit", T, |s| s.contains("termos: committed "));
    assert!(ran.exists());
    git(&root, &["config", "--unset", "filter.x.clean"]);
    assert_eq!(
        git(&root, &["log", "--format=%s", "--name-status", "-2"]),
        "mine\n\nM\ta.txt\nA\tagent.py\nA\tnotes.md\nagent\n\nM\tsrc/login.rs\n"
    );
    assert_eq!(git(&root, &["show", "HEAD:notes.md"]), "as it is then\n");

    // Ctrl-C in the editor: as before.
    write(&root, "a.txt", "half\n");
    git(&root, &["add", "a.txt"]);
    write(&root, "a.txt", "half\nand more\n");
    write(&root, "b.txt", "new\n");
    let before = git(&root, &["status", "--porcelain"]);
    t.send(format!("clear; {command} --all\r").as_bytes());
    let status = || git(&root, &["status", "--porcelain"]);
    let until = |what: &str, ok: &dyn Fn() -> bool| {
        let end = std::time::Instant::now() + T;
        while !ok() {
            assert!(
                std::time::Instant::now() < end,
                "{what}: {}\n{}",
                status(),
                t.screen()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    until("the editor", &|| editor.exists());
    // A held key: the later ones do not stop what puts it back.
    t.send(b"\x03\x03\x03");
    std::thread::sleep(Duration::from_millis(30));
    t.send(b"\x03\x03");
    // (Not what it says: a Ctrl-C also drops what is on its way to the
    // screen.)
    until("what was staged before", &|| status() == before);
    // The shell can still have one of them before it, and then it drops
    // what is typed.
    let end = std::time::Instant::now() + T;
    while !t.screen().contains("listens again") {
        assert!(std::time::Instant::now() < end, "{}", t.screen());
        t.send(b"echo listens' 'again\r");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(status(), before);

    // At the question about credentials.
    write(&root, "b.txt", "-----BEGIN PRIVATE KEY-----\n");
    t.send(format!("clear; {command} --all\r").as_bytes());
    t.wait_for("the question", T, |s| s.contains("Commit them anyway?"));
    t.send(b"\x03");
    t.wait_for("the end", T, |s| {
        s.replace(['\n', ' '], "").contains("nothingwascommitted")
    });
    assert_eq!(status(), before);
    write(&root, "b.txt", "new\n");
    std::fs::remove_file(&editor).expect("remove");

    // The window closed with the editor open.
    let arg = serde_json::json!({ "arg": root.display().to_string() }).to_string();
    assert!(env.run(&["msg", "review.commit", &arg]).status.success());
    t.wait_for("the question", T, |s| {
        s.contains("Commit [s]taged (1 file)")
    });
    // A key that was meant for what was there before is no answer.
    std::thread::sleep(termos_core::agents::Calm::TIME * 2);
    t.send(b"a\r");
    until("it is staged", &|| status() != before);
    until("the editor", &|| {
        std::fs::read_to_string(&editor).is_ok_and(|p| p.ends_with('\n'))
    });
    let panes = env.run(&["msg", "pane.list"]);
    let list: serde_json::Value = serde_json::from_slice(&panes.stdout).expect("json");
    let window = list["panes"]
        .as_array()
        .or(list.as_array())
        .and_then(|l| l.iter().find(|p| p["title"] == "commit"))
        .and_then(|p| p["id"].as_u64())
        .unwrap_or_else(|| panic!("no window in {list}"));
    let window = format!(r#"{{"pane": {window}}}"#);
    assert!(env.run(&["msg", "pane.kill", &window]).status.success());
    until("it is put back", &|| status() == before);
    let pid = std::fs::read_to_string(&editor).expect("its number");
    until("the editor is gone", &|| {
        let alive = Command::new("sh")
            .args(["-c", &format!("kill -0 {} 2>/dev/null", pid.trim())])
            .status();
        !alive.expect("sh").success()
    });
    // Nor does TermOS wait there for an Enter.
    #[cfg(target_os = "linux")]
    until("nothing is left of it", &|| {
        let of_it = |p: PathBuf| {
            let line = std::fs::read(p.join("cmdline")).unwrap_or_default();
            let line = String::from_utf8_lossy(&line).replace('\0', " ");
            line.contains("commit --wait") && line.contains(&root.display().to_string())
        };
        !std::fs::read_dir("/proc")
            .expect("/proc")
            .flatten()
            .any(|e| of_it(e.path()))
    });
    assert!(!root.join(".git/index.lock").exists());
}

#[test]
fn credentials_conflicts_and_merges_stop_a_commit() {
    let env = common::Env::new("");
    let root = project(&env);
    write(&root, ".gitignore", ".env\n");
    write(&root, ".env", "API_KEY=q8w7e6r5t4y3u2\n");
    write(&root, "notes.md", "key = q8w7e6r5t4y3u2\n");
    let before = git(&root, &["status", "--porcelain"]);
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(
        !ok && said.contains("notes.md:1  API_KEY from .env"),
        "{said}"
    );
    assert!(!said.contains("q8w7"), "{said}");
    assert_eq!(git(&root, &["status", "--porcelain"]), before);
    let (ok, said) = termos(
        &env,
        &root,
        &["commit", "--all", "-m", "x", "--allow-secrets"],
    );
    assert!(ok, "{said}");

    git(&root, &["switch", "-q", "-c", "side"]);
    write(&root, "a.txt", "side\n");
    git(&root, &["commit", "-qam", "side"]);
    git(&root, &["switch", "-q", "main"]);
    write(&root, "a.txt", "main\n");
    git(&root, &["commit", "-qam", "main"]);
    let merge = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["merge", "side"])
        .output();
    assert!(!merge.expect("git").status.success());
    let (ok, said) = termos(&env, &root, &["commit", "--all", "-m", "x"]);
    assert!(!ok && said.contains("in the middle of a merge"), "{said}");
}

/// The whole way round in the project's own folder: an agent typed into a
/// shell, its last words, a comment, the editor, the commit. (On macOS a
/// script goes by the name of its shell, and is no agent.)
#[cfg(target_os = "linux")]
#[test]
fn the_open_project_is_reviewed_with_the_agent_in_its_shell() {
    let bin = tempfile::tempdir().expect("tempdir");
    let heard = bin.path().join("heard");
    // It takes pastes and prints nothing of them. Asked to, it says that it
    // finished, as Claude Code's hook does.
    common::write_script(
        &bin.path().join("claude"),
        &format!(
            r#"#!/bin/sh
printf 'stand-in claude\033[?2004h\n'
while IFS= read -r line; do
  echo "$line" >> '{heard}'
  case "$line" in
    *finish*) printf '%s' '{{"hook_event_name":"Stop","session_id":"s1","last_assistant_message":"I changed src/login.rs."}}' | '{exe}' agent event --cli claude; echo reported ;;
  esac
done
"#,
            heard = heard.display(),
            exe = env!("CARGO_BIN_EXE_termos"),
        ),
    );
    let edited = bin.path().join("edited");
    common::write_script(
        &bin.path().join("nvim"),
        &format!("#!/bin/sh\necho \"$*\" > '{}'\n", edited.display()),
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = common::Env::with_vars(
        "[agents.external.claude]\nsandbox = false\n",
        vec![("PATH", path.into()), ("VISUAL", bin.path().join("nvim"))],
    );
    let root = project(&env);
    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    t.send(
        format!(
            "cd '{}' && '{}'\r",
            root.display(),
            bin.path().join("claude").display()
        )
        .as_bytes(),
    );
    t.wait_for("the agent", T, |s| {
        s.contains("stand-in claude\n") || s.contains("stand-in claude ")
    });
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

    // The key opens the review of the folder the pane is in.
    t.send(b"\x02v");
    t.wait_for("the review", T, |s| {
        s.contains("Review: api")
            && s.contains("api  main, since the last commit")
            && s.contains("+ three")
    });
    // The agent finishes while it is open: a file it does not name shows.
    let panes = env.run(&["msg", "pane.list"]);
    let list: serde_json::Value = serde_json::from_slice(&panes.stdout).expect("json");
    let shell = list["panes"]
        .as_array()
        .or(list.as_array())
        .and_then(|l| l.iter().find(|p| p["title"] != "Review: api"))
        .and_then(|p| p["id"].as_u64())
        .unwrap_or_else(|| panic!("no shell in {list}"));
    let typed = format!(r#"{{"pane": {shell}, "text": "finish\r"}}"#);
    assert!(env.run(&["msg", "pane.send-text", &typed]).status.success());
    t.wait_for("what it left out", T, |s| {
        s.contains("claude's last message does not name 2 files (!)")
    });

    // The editor opens at the line of the change.
    t.send(b"j");
    t.wait_for("the other file", T, |s| s.contains("check(user, password)"));
    t.send(b"e");
    wait("the editor", &|| edited.exists());
    let args = std::fs::read_to_string(&edited).expect("read");
    let file = std::fs::canonicalize(root.join("src/login.rs")).expect("the file");
    assert_eq!(args.trim(), format!("+2 {}", file.display()));

    // Read, and a comment on the next file; sent to the agent in the shell,
    // and no second one starts.
    t.send(b"\x02v");
    t.wait_for("the same review", T, |s| s.contains("Review: api"));
    t.send(b"v");
    t.wait_for("the mark", T, |s| s.contains("1 of 3 read"));
    t.send(b"cwhy three?\r");
    t.wait_for("the comment", T, |s| s.contains("[Send to agent (1)]"));
    t.send(b"s");
    t.wait_for("the review closed", T, |s| !s.contains("Review: api"));
    wait("the comment in the agent", &|| {
        log().contains("Review comments on your changes in this folder (branch main):")
            && log().contains("- notes.md: why three?")
    });
    assert!(!t.screen().contains("No agent"));

    // The commit asks, with what is staged as a choice of its own.
    t.send(b"\x02v");
    t.wait_for("the review again", T, |s| s.contains("1 of 3 read"));
    t.send(b"C");
    t.wait_for("the question", T, |s| {
        s.contains("Commit [s]taged (1 file), [a]ll (3 files) or")
    });
    t.send(b"n\r");
    t.wait_for("no", T, |s| s.contains("nothing was committed"));
    assert_eq!(git(&root, &["log", "--format=%s"]), "first\n");
}

/// What the agents did, from a Claude Code log as it writes them: the title
/// and the folder, nothing else of it, and nothing is written.
#[test]
fn the_days_come_from_the_agents_own_logs() {
    let own = tempfile::tempdir().expect("tempdir");
    let home = own.path().to_owned();
    let env = common::Env::with_vars(
        "",
        vec![("HOME", home.clone()), ("USERPROFILE", home.clone())],
    );
    let log = home.join(".claude/projects/-w-api/0b8f6f0a-1111-4222-8333-444455556666.jsonl");
    std::fs::create_dir_all(log.parent().expect("a folder")).expect("mkdir");
    let row = |time: &str, kind: &str, text: &str| {
        serde_json::json!({"type": kind, "timestamp": time, "cwd": "/w/api", "sessionId": "s",
            "message": {"role": kind, "content": [{"type": "text", "text": text}]}})
        .to_string()
    };
    let lines = [
        row("2026-12-20T12:00:00Z", "user", "Fix the login form"),
        row("2026-12-20T12:20:00Z", "assistant", "I changed the parser."),
        serde_json::json!({"type": "ai-title", "aiTitle": "Repair the login"}).to_string(),
    ];
    std::fs::write(&log, lines.join("\n") + "\n").expect("write");
    let files = || {
        let mut all = Vec::new();
        let mut dirs = vec![env.path().to_owned(), home.clone()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => dirs.push(e.path()),
                    _ if e.path().extension().is_some_and(|x| x == "log") => {}
                    _ => all.push(e.path()),
                }
            }
        }
        all.sort();
        all
    };
    // TermOS's own first start makes its folders.
    termos(&env, env.path(), &["agent", "days", "2026-12-01"]);
    let before = files();
    // The day is the one of this machine's time zone.
    let (ok, said) = termos(
        &env,
        env.path(),
        &["agent", "days", "2026-12-21", "--days", "3"],
    );
    assert!(ok, "{said}");
    assert!(said.contains("Claude Code: Repair the login"), "{said}");
    assert!(said.contains("/w/api"), "{said}");
    assert!(
        !said.contains("Fix the login") && !said.contains("parser"),
        "{said}"
    );
    let (_, json) = termos(
        &env,
        env.path(),
        &["agent", "days", "2026-12-21", "--days", "3", "--json"],
    );
    let list: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(list["entries"][0]["title"], "Repair the login", "{json}");
    let from = list["entries"][0]["from"].as_str().unwrap_or_default();
    let from: jiff::Timestamp = from.parse().expect("a time with its offset");
    assert_eq!(from.to_string(), "2026-12-20T12:00:00Z");
    assert_eq!(list["automatic_left_out"], 0, "{json}");
    assert_eq!(list["cli_logs_read"], true, "{json}");
    assert_eq!(files(), before);
    let (ok, said) = termos(&env, env.path(), &["agent", "days", "someday"]);
    assert!(!ok && said.contains("not a day"), "{said}");
}
