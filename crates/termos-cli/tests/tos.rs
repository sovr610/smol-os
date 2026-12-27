// SPDX-License-Identifier: GPL-3.0-or-later
//! `tos` end to end (D-085): typed into a real pane's shell (`/bin/sh`, or
//! `cmd.exe` on Windows), found on the pane's `PATH`, acting on that pane
//! through the real server.

mod common;

use std::time::{Duration, Instant};

use serde_json::Value;

const T: Duration = Duration::from_secs(20);

fn panes(env: &common::Env) -> Vec<Value> {
    let out = env.run(&["msg", "pane.list"]);
    serde_json::from_slice::<Value>(&out.stdout)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

/// Types `line` and Enter into the first pane of the session.
fn type_line(env: &common::Env, pane: u64, line: &str) {
    let params = serde_json::json!({ "pane": pane, "text": format!("{line}\r") }).to_string();
    let out = env.run(&["msg", "pane.send-text", &params]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn wait(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + T;
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn tos_in_a_pane_acts_on_it() {
    let env = common::Env::new("");
    let out = env.run(&["new", "-d"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    wait("the first pane", || !panes(&env).is_empty());
    let first = panes(&env)[0]["id"].as_u64().expect("an id");
    // The server put `tos` next to its data.
    let link = env
        .paths()
        .data_dir
        .join("bin")
        .join(if cfg!(windows) { "tos.exe" } else { "tos" });
    wait("the tos link", || link.exists());

    // A name for this pane.
    type_line(&env, first, "tos title build-box");
    wait("the pane's name", || {
        panes(&env)
            .iter()
            .any(|p| p["id"] == first && p["name"] == "build-box")
    });
    // Copy what is piped in, paste it into a file.
    let out_file = env.path().join("pasted.txt");
    type_line(
        &env,
        first,
        if cfg!(windows) {
            "echo copied-by-tos| tos copy"
        } else {
            "echo copied-by-tos | tos copy"
        },
    );
    type_line(
        &env,
        first,
        &format!("tos paste > \"{}\"", out_file.display()),
    );
    wait("the paste", || {
        std::fs::read_to_string(&out_file).is_ok_and(|t| t.trim() == "copied-by-tos")
    });
    // Any termos command: `tos ls` lists this server's sessions.
    let ls_file = env.path().join("ls.txt");
    type_line(&env, first, &format!("tos ls > \"{}\"", ls_file.display()));
    wait("tos ls", || {
        std::fs::read_to_string(&ls_file).is_ok_and(|t| t.contains("main:"))
    });
    // A split beside this pane, with a program in it.
    type_line(&env, first, "tos split right");
    wait("a second pane", || panes(&env).len() == 2);
    let pause = if cfg!(windows) {
        "ping -n 30 127.0.0.1"
    } else {
        "sleep 30"
    };
    type_line(&env, first, &format!("tos run --float {pause}"));
    wait("a floating pane", || {
        panes(&env).iter().any(|p| p["floating"] == true)
    });
    // A program in a pane of its own, its id printed, its text read back
    // with the key it shows masked (what the agent skills do, D-098), even
    // where the pane wrapped it.
    let id_file = env.path().join("id.txt");
    let says = if cfg!(windows) {
        "cmd /k echo pane-says-hi sk-ant-fixture0123456789abcdefghijklmnopqrstuvwxyz0123456789TAILEND"
    } else {
        "sh -c 'echo pane-says-hi sk-ant-fixture0123456789abcdefghijklmnopqrstuvwxyz0123456789TAILEND; sleep 30'"
    };
    type_line(
        &env,
        first,
        &format!("tos run -p {says} > \"{}\"", id_file.display()),
    );
    wait("the new pane's id", || {
        std::fs::read_to_string(&id_file).is_ok_and(|t| t.trim().parse::<u64>().is_ok())
    });
    let id: u64 = std::fs::read_to_string(&id_file)
        .expect("id")
        .trim()
        .parse()
        .expect("a number");
    assert!(
        panes(&env).iter().any(|p| p["id"] == id),
        "a pane with that id"
    );
    let read_file = env.path().join("read.txt");
    let mut read = String::new();
    wait("tos read", || {
        type_line(
            &env,
            first,
            &format!("tos read {id} -n 20 > \"{}\"", read_file.display()),
        );
        std::thread::sleep(Duration::from_millis(300));
        read = std::fs::read_to_string(&read_file).unwrap_or_default();
        read.contains("pane-says-hi [redacted]")
    });
    assert!(
        !read.contains("sk-ant-fixture") && !read.contains("TAILEND"),
        "{read}"
    );
    let list_file = env.path().join("panes.txt");
    type_line(
        &env,
        first,
        &format!("tos panes > \"{}\"", list_file.display()),
    );
    wait("tos panes", || {
        std::fs::read_to_string(&list_file).is_ok_and(|t| {
            t.lines().any(|l| l.starts_with(&format!("*{first} "))) && t.lines().count() >= 4
        })
    });

    // The harness window, in this pane's folder (D-100).
    type_line(&env, first, "tos harness");
    wait("the harness window", || {
        panes(&env)
            .iter()
            .any(|p| p["kind"] == "app" && p["name"] == "Harness")
    });

    // Outside a pane it says what it needs.
    let out = std::process::Command::new(&link)
        .arg("notify")
        .arg("hello")
        .env_remove("TERMOS")
        .output()
        .expect("runs");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("works in a TermOS pane"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // And its help lists the verbs.
    let out = std::process::Command::new(&link)
        .arg("--help")
        .output()
        .expect("runs");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("split") && help.contains("notify"), "{help}");
}

/// A project's own layout, opened with `tos layout open`: the question comes
/// first, in a window with its commands (D-135). The saved command beside it
/// is refused where nobody can answer.
#[cfg(unix)]
#[test]
fn a_projects_layout_asks_in_a_window_and_then_opens() {
    let t = common::Termos::start("");
    t.wait_ready();
    let project = t.env.path().join("proj");
    std::fs::create_dir_all(project.join(".git")).expect("mkdir");
    std::fs::write(
        project.join("termos.toml"),
        "[layout.dev]\nworkspace = \"theirs\"\n[[layout.dev.pane]]\ncommand = \"echo layout-'r'an\"\n[[snippets]]\nname = \"tests\"\ncommand = \"make test\"\nrun = true\n",
    )
    .expect("write");
    let run = |args: &[&str]| {
        let out = t.env.run_in(&project, args);
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    assert!(run(&["layout", "list"]).contains("dev\t(this project)"));
    assert!(run(&["snippet", "run", "tests"]).contains("not trusted"));
    // Nothing the harness would ask about.
    let all = run(&["trust"]);
    assert!(
        all.contains("layout dev, when you open it") && all.contains("saved command tests"),
        "{all}"
    );

    t.send(format!("cd '{}' && tos layout open dev\r", project.display()).as_bytes());
    let screen = t.wait_for("the question", T, |s| s.contains("Let it run here"));
    assert!(
        screen.contains("layout dev, when you open it: echo"),
        "{screen}"
    );
    // A key that was meant for what was there before is no answer.
    std::thread::sleep(termos_core::agents::Calm::TIME * 2);
    t.send(b"y\r");
    let screen = t.wait_for("the layout", T, |s| s.contains("layout-ran"));
    assert!(screen.contains("theirs"), "{screen}");
    // Answered for the layout, not for the saved command.
    assert!(run(&["trust"]).contains("saved command tests"));
    assert!(run(&["snippet", "run", "tests"]).contains("not trusted"));
}

/// `tos ARGS` as the shell of `pane` would start it.
fn tos(env: &common::Env, pane: u64, args: &[&str]) -> std::process::Command {
    let name = if cfg!(windows) { "tos.exe" } else { "tos" };
    let mut cmd = std::process::Command::new(env.paths().data_dir.join("bin").join(name));
    let session = env.run(&["msg", "session.list"]).stdout;
    let session: Value = serde_json::from_slice(&session).expect("sessions");
    let session = session[0]["id"].as_str().expect("an id").to_owned();
    cmd.args(args)
        .env("TERMOS", format!("{},1,{session}", env.socket().display()))
        .env("TERMOS_PANE", format!("%{pane}"))
        .stdin(std::process::Stdio::null());
    cmd
}

/// A session with one pane, and that pane.
fn with_a_pane() -> (std::sync::Arc<common::Env>, u64) {
    let env = common::Env::new("");
    let out = env.run(&["new", "-d"]);
    assert!(out.status.success(), "{out:?}");
    wait("the first pane", || !panes(&env).is_empty());
    let first = panes(&env)[0]["id"].as_u64().expect("an id");
    (env, first)
}

/// The end of a process within the time.
fn end_of(what: &str, mut child: std::process::Child) -> std::process::Output {
    wait(what, || child.try_wait().expect("status").is_some());
    child.wait_with_output().expect("its output")
}

fn piped(cmd: &mut std::process::Command) -> std::process::Child {
    let pipe = std::process::Stdio::piped;
    cmd.stdout(pipe()).stderr(pipe()).spawn().expect("starts")
}

#[test]
fn tos_run_ends_as_the_command_did() {
    let (env, pane) = with_a_pane();
    let run = |args: &[&str]| {
        let out = end_of("tos run", piped(&mut tos(&env, pane, args)));
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code(), said)
    };
    let shell = |line| {
        if cfg!(windows) {
            ["run", "--wait", "cmd.exe", "/C", line]
        } else {
            ["run", "--wait", "/bin/sh", "-c", line]
        }
    };
    assert_eq!(run(&shell("exit 0")), (Some(0), String::new()));
    assert_eq!(run(&shell("exit 3")), (Some(3), String::new()));
    assert_eq!(panes(&env).len(), 1, "they close, as without --wait");
    let (code, said) = run(&["run", "--wait", "no-such-program-here"]);
    assert_eq!(code, Some(1));
    assert!(said.contains("cannot start it"), "{said}");
    // It stays when that is asked for.
    let mut keep = shell("exit 3").to_vec();
    keep.insert(1, "--keep");
    assert_eq!(run(&keep).0, Some(3));
    assert!(panes(&env).iter().any(|p| p["exit"] == 3));
    let list = tos(&env, pane, &["panes"]).output().expect("runs");
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    assert!(list.contains(" exit 3 "), "{list}");
    // With the number that its workspace has on its tab.
    assert!(list.starts_with(&format!("*{pane:<4} 0 ")), "{list}");
}

#[cfg(unix)]
#[test]
fn ending_tos_run_ends_only_the_waiting() {
    use rustix::process::{Pid, Signal, kill_process};
    let (env, pane) = with_a_pane();
    let start = |args: &[&str]| piped(&mut tos(&env, pane, args));
    // By a signal, and with something left running that has the terminal.
    let out = end_of(
        "a signal",
        start(&["run", "-w", "sh", "-c", "kill -TERM $$"]),
    );
    assert_eq!(out.status.code(), Some(143));
    let file = env.path().join("left");
    let left = format!(
        "trap '' HUP; sleep 600 & echo $! > '{}'; exit 4",
        file.display()
    );
    let out = end_of(
        "the program's end",
        start(&["run", "-w", "sh", "-c", &left]),
    );
    let left = std::fs::read_to_string(&file).expect("its id");
    let left = Pid::from_raw(left.trim().parse().expect("a number")).expect("an id");
    assert_eq!(kill_process(left, Signal::KILL), Ok(()));
    assert_eq!(out.status.code(), Some(4));

    // Ctrl+C, once it has said which pane it waits for.
    let mut child = start(&["run", "-p", "--wait", "sleep", "600"]);
    let mut said = String::new();
    let mut stdout = std::io::BufReader::new(child.stdout.take().expect("piped"));
    std::io::BufRead::read_line(&mut stdout, &mut said).expect("a line");
    let id = panes(&env)[1]["id"].as_u64().expect("an id");
    assert_eq!(said.trim(), id.to_string());
    kill_process(Pid::from_child(&child), Signal::INT).expect("sent");
    let out = end_of("the waiting", child);
    assert_eq!(out.status.code(), None, "{out:?}");
    assert!(panes(&env).iter().any(|p| p["id"] == id), "it goes on");

    // Closed while somebody waits, and before.
    let id = id.to_string();
    let child = start(&["wait", &id]);
    std::thread::sleep(Duration::from_millis(300));
    env.run(&["msg", "pane.kill", &format!("{{\"pane\": {id}}}")]);
    for child in [child, start(&["wait", &id])] {
        let out = end_of("the pane's end", child);
        assert_eq!(out.status.code(), Some(125), "{out:?}");
    }
}

#[cfg(unix)]
#[test]
fn tos_waits_for_a_text_an_agent_and_no_longer_than_told() {
    let (env, pane) = with_a_pane();
    let run = |args: &[&str]| {
        let out = end_of("tos wait", piped(&mut tos(&env, pane, args)));
        let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_owned();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    };
    let own = pane.to_string();
    let (code, _, said) = run(&["wait", &own]);
    assert!(
        code == Some(1) && said.contains("wait for itself"),
        "{said}"
    );

    let script = "echo; echo Listening on 4000; read -r x; exit 2";
    let (_, id, _) = run(&["run", "-p", "sh", "-c", script]);
    let on = run(&["wait", &id, "--text", r"on \d+"]);
    assert_eq!(on.0, Some(0));
    assert_eq!(on.1, "Listening on 4000");
    let (code, _, said) = run(&["wait", &id, "--timeout", "0.3"]);
    assert!(code == Some(124) && said.contains("time is up"), "{said}");
    let never = piped(&mut tos(&env, pane, &["wait", &id, "--text", "never"]));
    let ended = piped(&mut tos(&env, pane, &["wait", &id]));
    std::thread::sleep(Duration::from_millis(500));
    type_line(&env, id.parse().expect("an id"), "");
    assert_eq!(end_of("its end", ended).status.code(), Some(2));
    assert_eq!(end_of("its end", never).status.code(), Some(1));

    // The first pane's agent, seen from another pane.
    let (_, other, _) = run(&["run", "-p", "sh", "-c", "read -r x"]);
    let other: u64 = other.parse().expect("an id");
    let agent = || {
        let out = end_of(
            "tos",
            piped(&mut tos(&env, other, &["wait", &own, "--agent"])),
        );
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (out.status.code(), text)
    };
    assert_eq!(agent().0, Some(1), "there is none");
    for (kind, code, word) in [("done", 0, "finished"), ("needs-you", 1, "asking")] {
        let event = serde_json::json!({ "pane": pane, "cli": "codex", "kind": kind });
        env.run(&["msg", "agent.event", &event.to_string()]);
        assert_eq!(agent(), (Some(code), word.to_owned()));
    }
}
