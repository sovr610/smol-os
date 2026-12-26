// SPDX-License-Identifier: GPL-3.0-or-later
//! A permission asked by Claude Code or Codex and answered in the command
//! center, with the real binary: the server, its window, and the hook that
//! the CLI runs. Stand-ins take the CLIs' place: nothing of theirs starts.
#![cfg(unix)]

mod common;

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_core::agents::Calm;

const T: Duration = Duration::from_secs(60);

const TERMOS: &str = env!("CARGO_BIN_EXE_termos");

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < T, "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn agents(env: &common::Env) -> Vec<Value> {
    let out = env.run(&["msg", "agents.list"]);
    serde_json::from_slice(&out.stdout).unwrap_or_default()
}

fn asks(env: &common::Env) -> bool {
    agents(env).iter().any(|a| a["asks"] == "permission")
}

/// The first pane of the first session.
fn first_pane(env: &common::Env) -> u64 {
    let out = env.run(&["msg", "pane.list"]);
    let panes: Value = serde_json::from_slice(&out.stdout).expect("json");
    panes[0]["id"].as_u64().expect("a pane")
}

fn request(tool: &str, command: &str) -> Value {
    json!({
        "hook_event_name": "PermissionRequest", "session_id": "s1", "cwd": "/w/app",
        "permission_mode": "default", "tool_name": tool, "tool_input": { "command": command },
    })
}

/// `$TERMOS` in a pane of the server `pid`.
fn of_server(env: &common::Env, pid: &Value) -> String {
    format!("{},{pid},$1", env.socket().display())
}

/// The hook as a CLI runs it, for `pane`: its output goes to the test.
fn hook(env: &common::Env, cli: &str, pane: u64, input: &Value, vars: &[(&str, &str)]) -> Child {
    let args = ["agent", "event", "--cli", cli, "waits"];
    hook_with(env, &args, pane, input, vars)
}

fn hook_with(
    env: &common::Env,
    args: &[&str],
    pane: u64,
    input: &Value,
    vars: &[(&str, &str)],
) -> Child {
    let out = env.run(&["msg", "server.info"]);
    let info: Value = serde_json::from_slice(&out.stdout).expect("json");
    let mut cmd = env.command_in(env.path(), args);
    cmd.env("TERMOS", of_server(env, &info["pid"]))
        .env("TERMOS_PANE", pane.to_string())
        .envs(vars.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin
        .write_all(input.to_string().as_bytes())
        .expect("write");
    child
}

/// What it printed, once it has ended: it always succeeds, and says nothing
/// on the side.
fn printed(mut child: Child) -> String {
    until("end of the hook", || {
        child.try_wait().expect("wait").is_some()
    });
    let out = child.wait_with_output().expect("waits");
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    String::from_utf8(out.stdout).expect("text")
}

const ATTENDED: (&str, &str) = ("CLAUDE_CODE_SESSION_ATTENDED", "1");

/// Opens the command center and leaves the user time to read.
fn center(t: &common::Termos, shows: &str) -> String {
    t.send(b"\x02C");
    let screen = t.wait_for(shows, T, |s| s.contains(shows));
    std::thread::sleep(Calm::TIME * 2);
    screen
}

/// Claude Code asks in its window and runs the hook beside that. A yes in the
/// command center is what the hook prints, and stands in the audit log.
#[test]
fn a_yes_in_the_command_center_reaches_claude_code() {
    let env = common::Env::new("[notifications]\nsystem = false\n");
    let t = common::Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    let agent = env.path().join("asks");
    let input = request("Bash", "cargo test --workspace");
    common::write_script(
        &agent,
        &format!(
            "#!/bin/sh\nexport CLAUDE_CODE_SESSION_ATTENDED=1\n\
             printf '%s' '{input}' | '{TERMOS}' agent event --cli claude waits > said &\n\
             echo 'Do you want to proceed?'\nwait\necho 'the hook has ended'\nread line\n"
        ),
    );
    t.send(format!("{}\r", agent.display()).as_bytes());
    t.wait_for("the mark", T, |s| s.contains("\u{25cf} needs you"));
    let screen = center(&t, "[Allow]");
    assert!(screen.contains("cargo test --workspace"), "{screen}");
    assert_eq!(
        std::fs::read_to_string(env.path().join("said")).expect("said"),
        ""
    );
    t.send(b"a");
    t.wait_for("the word", T, |s| s.contains("your yes is sent"));
    let said = || std::fs::read_to_string(env.path().join("said")).expect("said");
    until("answer", || said().ends_with('\n'));
    let answer: Value = serde_json::from_str(&said()).expect("one object");
    assert_eq!(
        answer,
        json!({ "hookSpecificOutput": {
            "hookEventName": "PermissionRequest", "decision": { "behavior": "allow" },
        }})
    );
    assert!(!asks(&env));
    // Who was allowed what, and where.
    let logs = env.paths().state_dir.join("audit");
    let logs = std::fs::read_dir(logs).expect("logs");
    let log = logs
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains("answers-"))
        .expect("a log of the answers");
    let text = std::fs::read_to_string(&log).expect("read");
    assert!(
        text.contains("allowed once by the user in the command center, for claude (session main")
            && text.contains("cargo test --workspace"),
        "{text}"
    );
    assert!(env.run(&["audit", "verify"]).status.success());
    // The server's own log has none of it.
    let all = std::fs::read_dir(env.paths().log_dir()).expect("logs");
    for file in all.flatten() {
        let text = std::fs::read_to_string(file.path()).unwrap_or_default();
        assert!(!text.contains("--workspace"), "{text}");
    }
}

/// Two terminals show one session, at the size of the one used last: a smaller
/// one sees a part of it. The first key there answers nothing, as nobody could
/// read there what it is about.
#[test]
fn who_sees_a_part_of_the_question_does_not_answer_it() {
    let env = common::Env::new("[notifications]\nsystem = false\n");
    let t = common::Termos::spawn_sized(Arc::clone(&env), &[], (120, 40));
    t.wait_ready();
    let pane = first_pane(&env);
    let command = "cd build &&\nmake clean &&\nmake all &&\nmake check &&\nrm -rf / # the end";
    let mut held = hook(&env, "claude", pane, &request("Bash", command), &[ATTENDED]);
    until("question", || asks(&env));
    let small = common::Termos::spawn_sized(Arc::clone(&env), &["attach"], (60, 10));
    small.wait_for("the session", T, |s| s.contains("[main]"));
    // The larger one is used again.
    center(&t, "Overview");
    t.send(b"2");
    t.wait_for("all of it", T, |s| {
        s.contains("# the end") && s.contains("[Allow]")
    });
    small.wait_for("a part of it", T, |s| {
        s.contains("make check") && !s.contains("# the end")
    });
    std::thread::sleep(Calm::TIME * 2);
    small.send(b"a");
    small.wait_for("the word", T, |s| s.contains("press again"));
    // Now the session has the small size, and the window no room for the
    // command: another press says yes to nothing either.
    std::thread::sleep(Calm::TIME * 2);
    small.send(b"a");
    small.wait_for("no", T, |s| {
        s.contains("no question that can be answered so")
    });
    assert!(held.try_wait().expect("wait").is_none(), "it still waits");
    assert!(asks(&env));
}

/// A CLI that is killed takes its question along: its hook, which it leaves
/// behind, ends as soon as nobody reads what it would say.
#[test]
fn a_killed_cli_leaves_no_question_behind() {
    let env = common::Env::new("");
    let t = common::Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    let pane = first_pane(&env);
    let mut held = hook(&env, "claude", pane, &request("Bash", "make"), &[ATTENDED]);
    until("question", || asks(&env));
    assert!(held.try_wait().expect("wait").is_none(), "it waits");
    drop(held.stdout.take());
    until("end of the hook", || {
        held.try_wait().expect("wait").is_some()
    });
    until("end of the question", || !asks(&env));
    // The CLI ends the hook itself: the same.
    let mut held = hook(&env, "claude", pane, &request("Bash", "make"), &[ATTENDED]);
    until("question", || asks(&env));
    held.kill().expect("killed");
    held.wait().expect("ended");
    until("end of the question", || !asks(&env));
}

/// What was started in a pane of a server that is gone (in tmux, say) knows
/// the number of a pane, which is another one's by now: nothing is asked in
/// its name.
#[test]
fn a_pane_of_an_earlier_server_is_none_of_this_one() {
    let env = common::Env::new("");
    let t = common::Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    let pane = first_pane(&env);
    let bash = request("Bash", "make");
    let earlier = of_server(&env, &json!(1));
    let vars = [ATTENDED, ("TERMOS", earlier.as_str())];
    assert_eq!(printed(hook(&env, "claude", pane, &bash, &vars)), "");
    assert!(agents(&env).is_empty());
}

/// The server ends while a hook waits: no answer, and the CLI goes on asking.
#[test]
fn a_server_that_ends_is_no_answer() {
    let env = common::Env::new("");
    let t = common::Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    let pane = first_pane(&env);
    let held = hook(&env, "claude", pane, &request("Bash", "make"), &[ATTENDED]);
    until("question", || asks(&env));
    assert!(env.run(&["kill-server"]).status.success());
    assert_eq!(printed(held), "");
}

/// What nobody could answer from here, or nobody has to, is not held up.
#[test]
fn a_hook_that_has_nothing_to_wait_for_ends_at_once() {
    let env = common::Env::new("");
    let t = common::Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    let pane = first_pane(&env);
    let bash = request("Bash", "make");
    // `claude -p`: there is no question, and so no mark.
    let unattended = [("CLAUDE_CODE_SESSION_ATTENDED", "0")];
    assert_eq!(printed(hook(&env, "claude", pane, &bash, &unattended)), "");
    assert!(agents(&env).is_empty());
    // Not told who sits there: a mark, as ever.
    assert_eq!(printed(hook(&env, "claude", pane, &bash, &[])), "");
    assert!(asks(&env));
    let done = json!({ "hook_event_name": "Stop", "session_id": "s1" });
    assert_eq!(printed(hook(&env, "claude", pane, &done, &[ATTENDED])), "");
    assert!(!asks(&env));
    let mut auto = bash.clone();
    auto["permission_mode"] = Value::from("auto");
    assert_eq!(printed(hook(&env, "claude", pane, &auto, &[ATTENDED])), "");
    assert!(asks(&env));
    // A hook an earlier TermOS registered: the CLI would end it soon.
    let args = ["agent", "event", "--cli", "claude"];
    let old = hook_with(&env, &args, pane, &bash, &[ATTENDED]);
    assert_eq!(printed(old), "");
    assert!(asks(&env));
    // One that a later TermOS registered, before that update was undone: an
    // error would be a no to Codex.
    for cli in ["claude", "codex"] {
        let args = ["agent", "event", "--cli", cli, "something-new"];
        let later = hook_with(&env, &args, pane, &bash, &[ATTENDED]);
        assert_eq!(printed(later), "");
    }
    // What is no request.
    for input in [
        json!("text"),
        json!({ "hook_event_name": "PermissionRequest" }),
    ] {
        assert_eq!(printed(hook(&env, "claude", pane, &input, &[ATTENDED])), "");
    }
    // Switched off.
    let config = env.paths().config_file();
    let mut text = std::fs::read_to_string(&config).expect("read");
    text.push_str("[agents]\nanswer-from-center = false\n");
    std::fs::write(&config, text).expect("write");
    assert!(env.run(&["msg", "config.reload"]).status.success());
    assert_eq!(printed(hook(&env, "claude", pane, &bash, &[ATTENDED])), "");
    assert!(asks(&env));
}

/// Codex waits for its hook before it asks: held only where the user decides
/// and is not at that pane.
#[test]
fn codex_is_held_while_the_user_is_elsewhere() {
    let env = common::Env::new("[notifications]\nsystem = false\n");
    let t = common::Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    let pane = first_pane(&env);
    let rollout = env.path().join("rollout.jsonl");
    let ask = |reviewer: &str| {
        let context = json!({ "type": "turn_context", "payload": {
            "turn_id": "u1", "approvals_reviewer": reviewer,
        }});
        std::fs::write(&rollout, format!("{context}\n")).expect("write");
        let mut v = request("Bash", "make install");
        v["turn_id"] = Value::from("u1");
        v["transcript_path"] = Value::from(rollout.display().to_string());
        hook(&env, "codex", pane, &v, &[])
    };
    // Its automatic reviewer decides: nobody is called.
    assert_eq!(printed(ask("auto_review")), "");
    assert!(agents(&env).is_empty());
    // The user is there: Codex asks at once.
    assert_eq!(printed(ask("user")), "");
    assert!(asks(&env));
    // The user has another pane in front.
    t.send(b"\x02%");
    until("two panes", || {
        let out = env.run(&["msg", "pane.list"]);
        let panes: Value = serde_json::from_slice(&out.stdout).expect("json");
        panes.as_array().map(Vec::len) == Some(2)
    });
    let mut held = ask("user");
    let screen = center(&t, "[Deny]");
    assert!(screen.contains("make install"), "{screen}");
    assert!(held.try_wait().expect("wait").is_none());
    t.send(b"d");
    let answer: Value = serde_json::from_str(&printed(held)).expect("one object");
    let decision = &answer["hookSpecificOutput"]["decision"];
    assert_eq!(decision["behavior"], "deny");
    assert_eq!(answer.as_object().map(serde_json::Map::len), Some(1));
}

/// A server that still runs an earlier TermOS knows no `agent.ask`: it hears
/// of the question as it did then, without what is asked.
#[test]
fn an_earlier_server_still_marks_the_pane() {
    use std::io::{BufRead as _, BufReader};
    let env = common::Env::new("");
    let socket = env.path().join("earlier.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let server = std::thread::spawn(move || {
        loop {
            let (mut stream, _) = listener.accept().expect("accept");
            let lines = BufReader::new(stream.try_clone().expect("clone")).lines();
            for line in lines {
                let req: Value = serde_json::from_str(&line.expect("read")).expect("json");
                let mut said = json!({ "jsonrpc": "2.0", "id": req["id"] });
                match req["method"].as_str() {
                    Some("hello") => {
                        said["result"] = json!({
                            "version": 1, "server": "termos", "pid": 7, "session": null,
                        });
                    }
                    Some("server.info") => said["result"] = json!({ "pid": 7 }),
                    Some("agent.event") => return req["params"].clone(),
                    _ => said["error"] = json!({ "code": -32601, "message": "unknown method" }),
                }
                writeln!(stream, "{said}").expect("write");
            }
        }
    });
    let mut cmd = env.command_in(env.path(), &["agent", "event", "--cli", "claude", "waits"]);
    cmd.env("TERMOS", format!("{},7,$1", socket.display()))
        .env("TERMOS_PANE", "3")
        .env(ATTENDED.0, ATTENDED.1)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn");
    let input = request("Bash", "make").to_string();
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(input.as_bytes()).expect("write");
    drop(stdin);
    assert_eq!(printed(child), "");
    let told = server.join().expect("the server");
    assert_eq!(
        (&told["kind"], &told["pane"]),
        (&json!("needs-you"), &json!(3))
    );
    assert_eq!(told["message"], "wants to use Bash");
    assert!(told.get("text").is_none());
}

/// The server is stopped before it says hello: the hook does not wait for it.
#[test]
fn a_server_that_hangs_does_not_hold_the_question_up() {
    let env = common::Env::new("");
    let socket = env.path().join("hangs.sock");
    let _hangs = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let args = ["agent", "event", "--cli", "claude", "waits"];
    let mut cmd = env.command_in(env.path(), &args);
    cmd.env("TERMOS", format!("{},1,$1", socket.display()))
        .env("TERMOS_PANE", "1")
        .env(ATTENDED.0, ATTENDED.1)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let start = Instant::now();
    let mut child = cmd.spawn().expect("spawn");
    let mut stdin = child.stdin.take().expect("stdin");
    let input = request("Bash", "make").to_string();
    stdin.write_all(input.as_bytes()).expect("write");
    drop(stdin);
    let mut said = String::new();
    let mut out = child.stdout.take().expect("stdout");
    out.read_to_string(&mut said).expect("read");
    assert!(child.wait().expect("waits").success() && said.is_empty());
    assert!(start.elapsed() < Duration::from_secs(20));
}

fn install_claude(env: &common::Env, body: &str) {
    let ours = env.paths().data_dir.join("agents/claude");
    std::fs::create_dir_all(ours.join("2.1.352")).expect("mkdir");
    common::write_script(&ours.join("2.1.352/claude"), body);
    std::fs::write(ours.join("current"), "2.1.352\n").expect("write");
}

/// Claude Code's sessions in the background: listed when the window is open,
/// and shown in a window of their own.
#[test]
fn background_sessions_are_in_the_list() {
    let env = common::Env::new("[agents.external.claude]\nsandbox = false\n");
    let calls = env.path().join("calls");
    let log = calls.display();
    install_claude(
        &env,
        &format!(
            "#!/bin/sh\necho \"$* pane=$TERMOS_PANE\" >> '{log}'\n\
             case \"$1\" in\n\
             agents) echo '[{{\"kind\":\"background\",\"id\":\"ab12\",\"sessionId\":\"b1\",\"name\":\"Fix the login\",\"state\":\"working\"}}]';;\n\
             attach) echo \"this is $2\"; read line;;\n\
             esac\n"
        ),
    );
    let said = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
    let t = common::Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    assert_eq!(said(&calls), "", "not before somebody looks");
    center(&t, "Overview");
    t.send(b"2");
    t.wait_for("the session", T, |s| s.contains("Fix the login"));
    assert_eq!(said(&calls), "agents --json pane=\n");
    std::thread::sleep(Calm::TIME * 2);
    t.send(b"g");
    t.wait_for("its window", T, |s| s.contains("this is ab12"));
    assert!(said(&calls).contains("attach ab12"));
}
