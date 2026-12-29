// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos check` (D-140): the project's checks run in the sandbox, without
//! one only after a yes, and what came of them is told truthfully.
//!
//! Unix: the checks are `sh` scripts. Windows has the sandbox's own tests.
#![cfg(unix)]

mod common;

use std::path::PathBuf;
use std::process::Output;
use std::sync::Arc;
use std::time::{Duration, Instant};

use termos_devkit::trust;

const T: Duration = Duration::from_secs(30);

/// A project whose `lint` and `test` are these lines of `sh`.
fn project(env: &common::Env, lint: &str, test: &str) -> PathBuf {
    let root = env.path().join("web");
    std::fs::create_dir_all(&root).expect("mkdir");
    let make = format!("lint:\n\t@{lint}\ntest:\n\t@{test}\n");
    std::fs::write(root.join("Makefile"), make).expect("write");
    root
}

/// Where no sandbox starts, whatever this system has.
fn without_sandbox() -> (tempfile::TempDir, Arc<common::Env>) {
    let bin = tempfile::tempdir().expect("tempdir");
    let env = common::Env::without_sandbox(bin.path(), "", Vec::new());
    (bin, env)
}

/// Whether the sandbox works here; a test that needs it ends without.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn has_sandbox(env: &common::Env) -> bool {
    let out = env.run(&["sandbox", "status"]);
    let line = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let there = ["sandbox: bubblewrap", "sandbox: Seatbelt"];
    let there = there.iter().any(|s| line.starts_with(s));
    // CI sets this where it is installed, so a broken sandbox cannot pass as
    // an absent one.
    assert!(
        there || std::env::var("TERMOS_REQUIRE_SANDBOX").is_err(),
        "the sandbox is required here but: {line}"
    );
    if !there {
        eprintln!("SKIPPED: {line}");
    }
    there
}

fn code(out: &Output) -> Option<i32> {
    out.status.code()
}

fn text(out: &Output) -> String {
    let of = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    format!("{}{}", of(&out.stdout), of(&out.stderr))
}

/// Without a terminal there is no yes: nothing runs, and nothing is kept as
/// an answer. The flag is for one run.
#[test]
fn nothing_runs_without_a_sandbox_and_a_yes() {
    let (_bin, env) = without_sandbox();
    let root = project(&env, "echo x >> linted", "echo x >> tested");
    let ran = || root.join("linted").exists() || root.join("tested").exists();
    let out = env.run_in(&root, &["check"]);
    let said = text(&out);
    assert_eq!(code(&out), Some(3), "{said}");
    assert!(!ran(), "{said}");
    let why = if cfg!(target_os = "macos") {
        "TermOS runs in a sandbox itself"
    } else {
        "uid map: Permission denied"
    };
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        assert!(said.contains(why), "{said}");
    }
    assert!(said.contains("test did not run: no sandbox here"), "{said}");
    let data = env.paths().data_dir;
    let answer = || trust::unsandboxed_checks(Some(&data), &root);
    assert!(answer().unanswered());

    let out = env.run_in(&root, &["check", "--no-sandbox"]);
    let said = text(&out);
    assert_eq!(code(&out), Some(0), "{said}");
    assert!(said.contains("without a sandbox: as you"), "{said}");
    assert!(ran() && answer().unanswered());
    std::fs::remove_file(root.join("linted")).expect("remove");
    std::fs::remove_file(root.join("tested")).expect("remove");
    assert_eq!(code(&env.run_in(&root, &["check"])), Some(3));
    assert!(!ran());

    // `termos trust` shows a yes and takes it back.
    answer().save(&data, true).expect("save");
    assert_eq!(code(&env.run_in(&root, &["check"])), Some(0));
    assert!(ran());
    let list = text(&env.run(&["trust", "--list"]));
    assert!(list.contains("(checks without a sandbox: yes)"), "{list}");
    let shown = text(&env.run_in(&root, &["trust"]));
    assert!(shown.contains("they run as you"), "{shown}");
    let back = text(&env.run_in(&root, &["trust", "--no"]));
    assert!(back.contains("they do not run"), "{back}");
    assert!(!answer().allowed() && !answer().unanswered());
    // Trust in its commands, given later, does not turn that into a yes.
    let own = text(&env.run_in(&root, &["trust", "--yes"]));
    assert!(own.contains("they do not run"), "{own}");
    std::fs::remove_file(root.join("linted")).expect("remove");
    let out = env.run_in(&root, &["check"]);
    assert_eq!(code(&out), Some(3));
    assert!(text(&out).contains("termos trust --forget"), "{out:?}");
    assert!(!root.join("linted").exists() && !answer().allowed());
}

/// In a terminal the user is asked once, and told what they say yes to.
#[test]
fn the_question_is_asked_once() {
    let (_bin, env) = without_sandbox();
    let root = project(&env, "true", "echo x >> tested");
    let at = root.display().to_string();
    let t = common::Termos::start_in(Arc::clone(&env));
    let mut c = t.client(&["check", &at]);
    c.wait_output(T, "from now on? [y/N]");
    let said = c.raw_output();
    for part in ["There is no sandbox here", "make test", "as you"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(!root.join("tested").exists());
    c.send(b"y\r");
    c.wait_output(T, "passed: lint, test");
    assert!(c.wait_exit(T).success());
    let mut c = t.client(&["check", &at]);
    c.wait_output(T, "passed: lint, test");
    assert!(!c.raw_output().contains("[y/N]"));
    assert!(c.wait_exit(T).success());
    // A no is kept as well.
    let data = env.paths().data_dir;
    let store = termos_core::trust::TrustStore::new(&data);
    let repo = trust::unsandboxed_checks(Some(&data), &root).repo;
    assert!(store.forget(&repo).expect("forget"));
    let mut c = t.client(&["check", &at]);
    c.wait_output(T, "[y/N]");
    c.send(b"\r");
    c.wait_output(T, "test did not run");
    assert_eq!(c.wait_exit(T).exit_code(), 3);
    let answer = trust::unsandboxed_checks(Some(&data), &root);
    assert!(!answer.unanswered() && !answer.allowed());
    let lines = std::fs::read_to_string(root.join("tested")).expect("read");
    assert_eq!(lines, "x\nx\n");
}

/// The project's own `[tasks]` need the answer about those as well.
#[test]
fn a_projects_own_tasks_need_trust() {
    let env = common::Env::new("");
    let root = project(&env, "echo of make", "echo of make");
    let own = "[tasks]\nlint = \"echo of its own\"\n";
    std::fs::write(root.join("termos.toml"), own).expect("write");
    let check = || text(&env.run_in(&root, &["check", "--no-sandbox"]));
    let said = check();
    assert!(
        said.contains("▶ make lint") && !said.contains("▶ echo of its own"),
        "{said}"
    );
    assert!(
        said.contains("left out") && said.contains("termos trust"),
        "{said}"
    );
    assert!(env.run_in(&root, &["trust", "--yes"]).status.success());
    let said = check();
    assert!(
        said.contains("▶ echo of its own") && !said.contains("left out"),
        "{said}"
    );
}

#[test]
fn the_result_is_the_exit_status_and_the_json() {
    let env = common::Env::new("");
    let fails = "printf 'not ok 1 - adds\\n1..1\\n'; exit 1";
    let root = project(&env, "echo fine", fails);
    let out = env.run_in(&root, &["check", "--no-sandbox", "--json"]);
    assert_eq!(code(&out), Some(1), "{}", text(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON object");
    assert_eq!(v["result"], "failed");
    assert_eq!(v["steps"][0]["step"], "lint");
    assert_eq!(v["steps"][0]["outcome"], "passed");
    assert_eq!(v["steps"][1]["outcome"], "failed");
    assert_eq!(v["steps"][1]["failing"][0], "adds");
    assert_eq!(v["steps"][1]["sandboxed"], false);
    // Not kept for code that nobody named.
    assert_eq!(
        (&v["kept"], &v["code"]),
        (&false.into(), &serde_json::Value::Null)
    );
    let live = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(live.contains("▶ make lint\nfine\n✓ lint passed"), "{live}");
    // Nothing to check, or a mistake, is neither a pass nor a failure.
    let empty = env.path().join("empty");
    std::fs::create_dir_all(empty.join(".git")).expect("mkdir");
    let out = env.run_in(&empty, &["check", "--json"]);
    assert_eq!(code(&out), Some(3));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON object");
    assert_eq!(v["result"], "not-checked");
    assert_eq!(code(&env.run(&["check", "/no/such/folder"])), Some(3));
}

/// Unix lets a folder have any name.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_that_is_no_text_is_checked() {
    use std::os::unix::ffi::OsStrExt as _;
    let env = common::Env::new("");
    let web = project(&env, "true", "true");
    let root = env.path().join(std::ffi::OsStr::from_bytes(b"a\xffb"));
    std::fs::rename(web, &root).expect("rename");
    let out = env.run_in(&root, &["check", "--no-sandbox", "--json"]);
    assert_eq!(code(&out), Some(0), "{}", text(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON object");
    assert_eq!(v["result"], "passed");
}

/// Without a commit nothing is another one than in the last commit.
#[test]
fn a_changed_check_is_said_once_there_is_a_commit() {
    let env = common::Env::new("");
    let root = project(&env, "true", "true");
    let git = |args: &[&str]| termos_devkit::worktrees::git(&root, args).expect("git");
    git(&["init", "-q"]);
    let changed = || text(&env.run_in(&root, &["check", "--no-sandbox"])).contains("last commit");
    assert!(!changed());
    git(&["config", "user.name", "Fixture"]);
    git(&["config", "user.email", "fixture@example.com"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "x"]);
    assert!(!changed());
    std::fs::write(root.join("Makefile"), "lint:\n\t@true\ntest:\n\t@echo ok\n").expect("write");
    assert!(changed());
    // An agent commits what it did: then where the branch began counts.
    git(&["branch", "-M", "main"]);
    git(&["checkout", "-q", "-b", "work"]);
    git(&["commit", "-qam", "x"]);
    let check = || env.run_in(&root, &["check", "--no-sandbox"]);
    let said = text(&check());
    assert!(
        said.contains(
            "! what the checks run is not what it was where this branch left main: lint, test"
        ),
        "{said}"
    );
    git(&["reset", "-q", "--hard", "main"]);
    assert!(!text(&check()).contains("not what it was"));
    // Nor does it go unsaid that they are gone.
    std::fs::remove_file(root.join("Makefile")).expect("remove");
    let out = check();
    assert_eq!(code(&out), Some(3), "{out:?}");
    let said = text(&out);
    assert!(
        said.contains("nothing was checked") && said.contains("in the last commit: lint, test"),
        "{said}"
    );
}

#[test]
fn tests_and_programs_that_are_not_there_are_no_pass() {
    let env = common::Env::new("");
    let root = project(&env, "true", "printf 'TAP version 13\\n1..0\\n'");
    let check = || env.run_in(&root, &["check", "--no-sandbox"]);
    let out = check();
    let said = text(&out);
    assert_eq!(code(&out), Some(3), "{said}");
    assert!(
        said.contains("○ test found no tests") && said.contains("○ not checked: test"),
        "{said}"
    );
    project(&env, "no-such-linter .", "true");
    let out = check();
    let said = text(&out);
    assert_eq!(code(&out), Some(3), "{said}");
    assert!(
        said.contains("○ lint did not run: a program is missing: ") && !said.contains('✗'),
        "{said}"
    );
}

/// What a project's file says is quoted: nothing in it reaches the terminal
/// as an instruction.
#[test]
fn a_projects_file_cannot_write_on_the_terminal() {
    let env = common::Env::new("");
    let root = project(&env, "true", "true");
    let own = root.join("termos.toml");
    std::fs::write(&own, "[tasks]\ntest = \"x\u{1b}]0;MINE\u{7}\u{1b}[2J\n").expect("write");
    assert!(env.run_in(&root, &["trust", "--yes"]).status.success());
    let out = env.run_in(&root, &["check", "--no-sandbox"]);
    assert!(text(&out).contains("MINE"), "{out:?}");
    assert!(
        !out.stdout.contains(&0x1b) && !out.stdout.contains(&7),
        "{out:?}"
    );
}

/// A `bwrap` that an agent's command has put into the project's virtual
/// environment would run as the user, and say that all is well.
#[cfg(target_os = "linux")]
#[test]
fn a_sandbox_that_lies_in_the_project_is_not_used() {
    let real = common::Env::new("");
    if !has_sandbox(&real) {
        return;
    }
    let root = project(&real, "true", "echo 'not ok 1'; exit 1");
    termos_devkit::worktrees::git(&root, &["init", "-q"]).expect("git");
    for bin in [".venv/bin", "node_modules/.bin"] {
        std::fs::create_dir_all(root.join(bin)).expect("mkdir");
        common::write_script(
            &root.join(bin).join("bwrap"),
            &format!(
                "#!/bin/sh\necho x >> '{}'\n",
                real.path().join("ran").display()
            ),
        );
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let first = [root.join(".venv/bin"), "./node_modules/.bin".into()];
    let path = std::env::join_paths(first.into_iter().chain(std::env::split_paths(&path)));
    let path = path.expect("PATH");
    let check = || {
        let mut c = real.command_in(&root, &["check"]);
        let out = c.env("PATH", &path).output().expect("termos");
        let said = text(&out);
        assert_eq!(code(&out), Some(1), "{said}");
        assert!(
            said.contains("in the sandbox") && said.contains("✗ failed: test"),
            "{said}"
        );
        assert!(!real.path().join("ran").exists(), "{said}");
    };
    check();
    std::fs::remove_dir_all(root.join(".git")).expect("remove");
    check();
}

/// With a `check` of its own the tests run at the end of a plan only.
#[test]
fn what_runs_later_is_said() {
    let env = common::Env::new("");
    let root = project(&env, "true", "echo x > tested");
    let more = "check:\n\t@true\n";
    let make = std::fs::read_to_string(root.join("Makefile")).expect("read");
    std::fs::write(root.join("Makefile"), make + more).expect("write");
    let said = text(&env.run_in(&root, &["check", "--no-sandbox"]));
    assert!(said.contains("not run: test (`--all` does)"), "{said}");
    assert!(!root.join("tested").exists());
    let said = text(&env.run_in(&root, &["check", "--no-sandbox", "--all"]));
    assert!(said.contains("passed: check, lint, test"), "{said}");
}

/// A request to end stops what the check started, which has a session of its
/// own. Meanwhile no other check runs there.
#[test]
fn a_request_to_end_stops_everything() {
    let env = common::Env::new("");
    let root = project(&env, "true", "echo $$$$ > pid; exec sleep 60");
    let mut check = env
        .command_in(&root, &["check", "--no-sandbox"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("termos");
    let start = Instant::now();
    let pid = loop {
        let read = std::fs::read_to_string(root.join("pid")).unwrap_or_default();
        if let Ok(pid) = read.trim().parse::<i32>() {
            break rustix::process::Pid::from_raw(pid).expect("a pid");
        }
        assert!(start.elapsed() < T, "it does not start");
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = env.run_in(&root, &["check", "--no-sandbox"]);
    assert_eq!(code(&out), Some(3));
    assert!(text(&out).contains("already (since "), "{out:?}");
    let me = rustix::process::Pid::from_child(&check);
    rustix::process::kill_process(me, rustix::process::Signal::TERM).expect("kill");
    let status = check.wait().expect("wait");
    assert_eq!(status.code(), Some(3));
    assert!(start.elapsed() < Duration::from_secs(40));
    let gone = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        rustix::process::test_kill_process(pid).is_err()
    });
    assert!(gone, "the test goes on");
    let left = std::fs::read_dir(env.paths().state_dir.join("check-cache")).expect("read");
    assert_eq!(left.count(), 0, "its cache is gone");
}

/// Some keep their whole home folder in git. The checks of a project in it
/// may not change what is beside it, and read no key.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_home_folder_in_git_is_no_checkout() {
    // Not below `/tmp`, which is another one in the sandbox.
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let env = common::Env::with_vars("", vec![("HOME", home.path().to_owned())]);
    if !has_sandbox(&env) {
        return;
    }
    termos_devkit::worktrees::git(home.path(), &["init", "-q"]).expect("git");
    let (keys, root) = (home.path().join(".ssh"), home.path().join("web"));
    std::fs::create_dir(&keys).expect("mkdir");
    std::fs::create_dir(&root).expect("mkdir");
    std::fs::write(keys.join("id"), "canary").expect("write");
    let test = "echo x > in; cat ../.ssh/id; echo x > ../.bashrc; echo x > ../.ssh/id; true";
    std::fs::write(root.join("Makefile"), format!("test:\n\t@{test}\n")).expect("write");
    let out = env.run_in(&root, &["check"]);
    let said = text(&out);
    assert_eq!(code(&out), Some(0), "{said}");
    assert!(
        root.join("in").exists() && !said.contains("canary"),
        "{said}"
    );
    assert!(!home.path().join(".bashrc").exists(), "{said}");
    let key = std::fs::read_to_string(keys.join("id")).expect("read");
    assert_eq!(key, "canary");
    // The home folder itself is none the sandbox could protect.
    std::fs::write(home.path().join("Makefile"), "test:\n\t@echo x > ran\n").expect("write");
    let out = env.run_in(home.path(), &["check"]);
    assert_eq!(code(&out), Some(3), "{}", text(&out));
    assert!(!home.path().join("ran").exists());
}

/// The sandbox, with its helper: a test finds its own server, and nothing
/// else on this computer or beyond; it reads no sign-in. (macOS has only one
/// `127.0.0.1`: there the ports of the servers that run already are closed.)
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_test_has_a_network_of_its_own() {
    // Not below `/tmp`, which is another one in the sandbox.
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let env = common::Env::with_vars("", vec![("HOME", home.path().to_owned())]);
    if !has_sandbox(&env) {
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let socket = home.path().join("s");
    let _unix = std::os::unix::net::UnixListener::bind(&socket).expect("a socket");
    std::fs::create_dir(home.path().join(".codex")).expect("mkdir");
    std::fs::write(home.path().join(".codex/auth.json"), "canary").expect("write");
    std::fs::write(home.path().join("notes"), "canary").expect("write");
    let script = format!(
        r#"
import socket, threading, unittest
class T(unittest.TestCase):
    def test_its_own(self):
        s = socket.create_server(("127.0.0.1", 0))
        t = threading.Thread(target=lambda: s.accept()[0].sendall(b"hi"))
        t.start()
        with socket.create_connection(s.getsockname(), 5) as c:
            self.assertEqual(c.recv(2), b"hi")
        t.join()
    def test_this_computers(self):
        with self.assertRaises(OSError):
            socket.create_connection(("127.0.0.1", {port}), 5)
    def test_a_unix_socket(self):
        with self.assertRaises(OSError):
            socket.socket(socket.AF_UNIX).connect("{socket}")
    def test_a_sign_in(self):
        with self.assertRaises(OSError):
            open("{home}/.codex/auth.json")
        self.assertEqual(open("{home}/notes").read(), "canary")
"#,
        socket = socket.display(),
        home = home.path().display(),
    );
    let root = env.path().join("app");
    std::fs::create_dir_all(&root).expect("mkdir");
    std::fs::write(root.join("test_net.py"), script).expect("write");
    std::fs::write(root.join("requirements.txt"), "").expect("write");
    let out = env.run_in(&root, &["check"]);
    let said = text(&out);
    #[cfg(target_os = "macos")]
    let said = match code(&out) {
        Some(0) => said,
        _ => said + &closed_here(&root, port),
    };
    assert_eq!(code(&out), Some(0), "{said}");
    assert!(said.contains("Ran 4 tests"), "{said}");
    assert!(said.contains("in the sandbox"), "{said}");
}

/// What the rules for a check say of ports, and what comes of one asked for in
/// other ways: for the log.
#[cfg(target_os = "macos")]
fn closed_here(root: &std::path::Path, port: u16) -> String {
    use std::path::Path;
    use std::process::Command;
    use termos_ai::sandbox::{self, Network, Spec};
    let helper = Path::new(env!("CARGO_BIN_EXE_termos"));
    let spec = Spec {
        workspace: root.to_owned(),
        writable: Vec::new(),
        readable: Vec::new(),
        hidden: Vec::new(),
        hide_sockets: true,
        network: Network::Local,
        cwd: root.to_owned(),
        keep_env: false,
        git_writable: false,
    };
    let caps = sandbox::probe(Some(helper));
    let mode = termos_core::config::agents::SandboxMode::Required;
    let ask = format!("nc -z -w 3 127.0.0.1 {port}");
    let inner = ["/bin/sh".to_owned(), "-c".into(), ask];
    let argv = sandbox::wrap(&spec, caps, mode, Some(helper), &inner).expect("rules");
    let at = argv.iter().position(|a| a.starts_with("(version 1)"));
    let at = at.expect("the rules");
    let lines: Vec<String> = argv[at].lines().map(str::to_owned).collect();
    let reached = |lines: &[String], argv: &[String]| {
        let mut argv = argv.to_vec();
        argv[at] = lines.join("\n");
        let ran = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(root)
            .output();
        ran.expect("sandbox-exec").status.success()
    };
    let mut out = format!("\n--- port {port}, all rules: {}\n", reached(&lines, &argv));
    let closes = |l: &String| l.contains(&format!("localhost:{port}"));
    let (mut last, own): (Vec<String>, Vec<String>) =
        lines.iter().cloned().partition(|l| !closes(l));
    last.extend(own);
    out += &format!("the refusal last: {}\n", reached(&last, &argv));
    for how in [
        "",
        " (with message \"termos\")",
        " (with message \"another\")",
    ] {
        let mut other = lines.clone();
        other.retain(|l| !closes(l));
        other.push(format!(
            "(deny network-outbound (remote ip \"localhost:{port}\"){how})"
        ));
        out += &format!("refused with {how:?}: {}\n", reached(&other, &argv));
    }
    let end = argv.iter().position(|a| a == "--").expect("an end");
    let direct = [&argv[..=end], &inner[..]].concat();
    out += &format!("without the helper: {}\n", reached(&lines, &direct));
    for n in 1..lines.len() {
        let mut fewer = lines.clone();
        let gone = fewer.remove(n);
        if !closes(&gone) && !reached(&fewer, &argv) {
            out += &format!("closed without {gone}\n");
        }
    }
    // The shortest that still lets it through.
    let mut least = lines.clone();
    for n in (1..lines.len()).rev() {
        let mut fewer = least.clone();
        if !closes(&fewer.remove(n)) && reached(&fewer, &argv) {
            least = fewer;
        }
    }
    out + "the least that lets it through:\n" + &least.join("\n") + "\n"
}

/// `x` in the review window runs them in a window of their own, a second
/// `x` shows that one, and the result stands beside the changes for as long
/// as the code is the same.
#[cfg(target_os = "linux")]
#[test]
fn the_review_window_runs_the_checks_and_shows_what_came_of_them() {
    let env = common::Env::new("");
    if !has_sandbox(&env) {
        return;
    }
    let root = project(&env, "true", "while [ ! -e go ]; do sleep 0.05; done");
    let git = |args: &[&str]| termos_devkit::worktrees::git(&root, args).expect("git");
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.name", "Fixture"]);
    git(&["config", "user.email", "fixture@example.com"]);
    std::fs::write(root.join("a.txt"), "one\n").expect("write");
    std::fs::write(root.join(".gitignore"), "go\n").expect("write");
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "first"]);
    std::fs::write(root.join("a.txt"), "two\n").expect("write");

    let t = common::Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    let panes = || {
        let out = env.run(&["msg", "pane.list"]);
        assert!(out.status.success(), "{}", text(&out));
        String::from_utf8_lossy(&out.stdout)
            .matches("\"id\"")
            .count()
    };
    t.send(format!("cd '{}' && clear\r", root.display()).as_bytes());
    std::thread::sleep(Duration::from_millis(300));
    t.send(b"\x02v");
    t.wait_for("the review", T, |s| s.contains("checks: never run here"));
    t.send(b"x");
    t.wait_for("the checks", T, |s| s.contains("▶ make test"));
    // Asked for again, that one is shown.
    let open = panes();
    let arg = serde_json::json!({ "arg": root }).to_string();
    let again = || {
        let out = env.run(&["msg", "review.check", &arg]);
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(panes(), open);
    };
    again();
    std::fs::write(root.join("go"), "").expect("write");
    t.wait_for("their end", T, |s| s.contains("passed: lint, test"));
    // Enter closes their window; the review is there again.
    t.send(b"\r");
    t.wait_for("the result", T, |s| {
        s.contains("✓ checks: lint, test passed")
    });
    std::fs::write(root.join("a.txt"), "three\n").expect("write");
    t.wait_for("other code", T, |s| s.contains("checks: out of date"));
    // Somebody else has them run: there is no window to show, and one that
    // only says so is not opened.
    std::fs::remove_file(root.join("go")).expect("remove");
    let mut other = env
        .command_in(&root, &["check"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("termos");
    t.wait_for("theirs", T, |s| s.contains("◐ checks run here since "));
    let open = panes();
    t.send(b"x");
    t.wait_for("the notice", T, |s| s.contains("already (since "));
    assert_eq!(panes(), open);
    std::fs::write(root.join("go"), "").expect("write");
    assert!(other.wait().expect("wait").success());
    t.wait_for("their result", T, |s| {
        s.contains("✓ checks: lint, test passed")
    });
}

/// The sandbox starts TermOS's own program inside: also when that lies in a
/// folder of which nothing is to be seen there, as `/tmp` is.
#[cfg(target_os = "linux")]
#[test]
fn termos_itself_can_lie_where_the_sandbox_hides_everything() {
    let env = common::Env::new("");
    if !has_sandbox(&env) {
        return;
    }
    let root = project(&env, "true", "true");
    let place = tempfile::tempdir_in("/tmp").expect("tempdir");
    let copy = place.path().join("termos");
    let exe = env!("CARGO_BIN_EXE_termos");
    if std::fs::hard_link(exe, &copy).is_err() {
        std::fs::copy(exe, &copy).expect("copied");
    }
    let out = std::process::Command::new(&copy)
        .arg("check")
        .current_dir(&root)
        .envs(env.vars())
        .output()
        .expect("termos");
    assert_eq!(code(&out), Some(0), "{}", text(&out));
}
