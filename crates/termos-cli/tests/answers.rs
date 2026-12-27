// SPDX-License-Identifier: GPL-3.0-or-later
//! Only the user answers what a `termos` command asks in a pane (D-162): not
//! what was typed before the question was there, and also while something else
//! goes on in the pane.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Env, Termos};

const T: Duration = Duration::from_secs(30);
const TERMOS: &str = env!("CARGO_BIN_EXE_termos");

/// A desktop with a shell in a project that brings commands of its own.
fn desktop() -> (Arc<Env>, Termos, PathBuf) {
    let env = Env::new("[secrets]\nstore = \"file\"\n");
    let project = env.path().join("proj");
    std::fs::create_dir(&project).expect("mkdir");
    std::fs::write(project.join("termos.toml"), "[tasks]\nbuild = \"make\"\n").expect("write");
    let git = |args: &[&str]| {
        let mut git = std::process::Command::new("git");
        let done = git.arg("-C").arg(&project).args(args).status();
        assert!(done.expect("git").success());
    };
    git(&["init", "-q"]);
    // macOS has long names for its temporary folders.
    let t = Termos::spawn_sized(Arc::clone(&env), &[], (160, 24));
    t.wait_ready();
    t.send(format!("cd '{}'\r", project.display()).as_bytes());
    (env, t, project)
}

/// What an agent or a script types into the pane: whether it got there, and
/// what they were told.
fn types(t: &Termos, text: &str) -> (bool, String) {
    let args = serde_json::json!({ "text": text }).to_string();
    let out = t.run(&["msg", "pane.send-text", &args]);
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    (out.status.success(), said.into_owned())
}

fn is_kept_away(t: &Termos, what: &str) {
    let (there, said) = types(t, "y\r");
    assert!(!there, "{what}: {}", t.screen());
    assert!(said.contains("only the user answers"), "{what}: {said}");
}

/// Until the desktop lets them type again.
fn is_let_in(t: &Termos, what: &str) {
    let end = Instant::now() + T;
    while !types(t, " ").0 {
        assert!(Instant::now() < end, "{what}: {}", t.screen());
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn answer(env: &Env, project: &Path) -> Option<bool> {
    let answer = termos_devkit::trust::check(Some(&env.paths().data_dir), project);
    (!answer.unanswered()).then(|| answer.allowed())
}

fn forget(env: &Env, project: &Path) {
    assert_eq!(answer(env, project), Some(false));
    let out = env.run_in(project, &["trust", "--forget"]);
    assert!(out.status.success());
    assert_eq!(answer(env, project), None);
}

/// Nobody has seen the question yet: it is no answer to it.
#[test]
fn an_answer_that_comes_before_the_question_is_none() {
    let (env, t, project) = desktop();
    let asks = "Trust it? [y/N]";
    for (command, later) in [
        // In one go, and while the command has not got so far.
        (format!("clear; '{TERMOS}' trust\ry\r"), None),
        (
            format!("clear; sleep 1; '{TERMOS}' trust\r"),
            Some("y\ry\r"),
        ),
    ] {
        assert!(types(&t, &command).0);
        if let Some(later) = later {
            assert!(types(&t, later).0);
        }
        t.wait_for(asks, T, |s| s.contains(asks));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(answer(&env, &project), None, "{command}: {}", t.screen());
        is_kept_away(&t, &command);
        t.send(b"n\r");
        t.wait_for("the answer", T, |s| s.contains("is not trusted"));
        forget(&env, &project);
    }
    // Lines that are not shown, one after the other.
    let ahead = "value\rscript-knows-1\rscript-knows-1\r";
    let command = format!("clear; '{TERMOS}' secret set k\r{ahead}");
    assert!(types(&t, &command).0);
    let file = env.paths().data_dir.join("secrets.age");
    t.wait_for("the first", T, |s| s.contains("Value for k:"));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!file.exists() && !t.screen().contains("New passphrase"));
    // The user does not wait between the lines.
    t.send(b"value\r");
    t.wait_for("the second", T, |s| s.contains("New passphrase:"));
    t.send(b"user-knows-1\ruser-knows-1\r");
    t.wait_for("the end", T, |s| s.contains("stored k in"));
    assert!(file.exists());
}

/// Other programs speak in the pane too, and the command can be stopped or
/// killed.
#[test]
fn a_question_is_asked_as_long_as_its_command_has_the_terminal() {
    let (env, t, project) = desktop();
    let asks = |n: usize| {
        t.wait_for("the question", T, |s| s.matches("[y/N]").count() == n);
        // The desktop hears more of the pane a little later.
        std::thread::sleep(Duration::from_millis(300));
    };
    for word in ["clear", "working"] {
        // A build in the background, which says that it is done.
        let says = format!("(sleep 1; printf '\\033]7501;state={word}\\033\\\\'; echo sa''id) &");
        t.send(format!("clear; {says} '{TERMOS}' trust\r").as_bytes());
        t.wait_for("the other one", T, |s| s.contains("said"));
        asks(1);
        is_kept_away(&t, word);
        t.send(b"\x03");
        is_let_in(&t, word);
    }

    t.send(format!("clear; '{TERMOS}' trust\r").as_bytes());
    asks(1);
    is_kept_away(&t, "it asks");
    // Stopped for a moment: the shell has the terminal, and then it again.
    t.send(b"\x1a");
    is_let_in(&t, "the shell");
    t.send(b"\x15fg\r");
    t.wait_for("it goes on", T, |s| {
        s.lines().any(|l| l.trim_end().ends_with("fg"))
    });
    std::thread::sleep(Duration::from_millis(300));
    is_kept_away(&t, "it goes on");
    t.send(b"n\r");
    t.wait_for("the answer", T, |s| s.contains("is not trusted"));
    forget(&env, &project);

    let id = env.path().join("id");
    let command = format!(
        "clear; sh -c 'echo $$ > {}; exec {TERMOS} trust'; cat\r",
        id.display()
    );
    t.send(command.as_bytes());
    asks(1);
    let id = std::fs::read_to_string(&id).expect("its id");
    let mut kill = std::process::Command::new("kill");
    assert!(
        kill.args(["-9", id.trim()])
            .status()
            .expect("kill")
            .success()
    );
    // Without a prompt in between.
    is_let_in(&t, "the next program");
    assert_eq!(answer(&env, &project), None);
}

/// The lock screen's password, which is the user's on the system. Only a
/// TermOS image has the command: here a sandbox looks like one.
#[cfg(target_os = "linux")]
#[test]
fn nobody_else_types_the_new_password() {
    let image = |program: &str| {
        let mut c = std::process::Command::new("bwrap");
        c.args(["--dev-bind", "/", "/", "--tmpfs", "/etc"]);
        c.args(["--dir", "/etc/termos/board", program]);
        c
    };
    if !image("/bin/true").status().is_ok_and(|s| s.success()) {
        let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
        assert!(!must, "bubblewrap does not work here");
        eprintln!("skipped: bubblewrap does not work here");
        return;
    }
    let (_env, t, _) = desktop();
    let words = image(TERMOS);
    let words = words.get_args().map(|a| a.to_string_lossy());
    let words: Vec<_> = words.collect();
    let ahead = "of-the-script\r";
    let command = format!("clear; bwrap {} password\r{ahead}{ahead}", words.join(" "));
    assert!(types(&t, &command).0);
    for asks in ["New password:", "Again:"] {
        t.wait_for(asks, T, |s| s.contains(asks));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(t.screen().contains("Again:"), asks == "Again:");
        is_kept_away(&t, asks);
        t.send(b"of the user\r");
    }
    // There is no such user, and no `sudo` that would help.
    is_let_in(&t, "the end");
}
