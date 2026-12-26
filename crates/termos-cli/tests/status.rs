// SPDX-License-Identifier: GPL-3.0-or-later
//! `tos status` end to end: from a script in a pane, through the server, to
//! the terminal around TermOS, which said that it reads this (OSC 7501).
//! Whether Windows' ConPTY lets the sequence through is not known, so this is
//! for Unix.
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::Termos;
use serde_json::Value;

const T: Duration = Duration::from_secs(20);

fn panes(t: &Termos) -> Vec<Value> {
    let out = t.run(&["msg", "pane.list"]);
    let panes = serde_json::from_slice::<Value>(&out.stdout).ok();
    panes
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn wait(what: &str, mut ok: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + T;
    while !ok() {
        assert!(std::time::Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn what_a_script_says_reaches_the_terminal_around() {
    let mut t = Termos::start("");
    t.wait_ready();
    // The terminal's answer is nobody's input.
    let screen = t.wait_for("a prompt", T, |s| s.contains('$'));
    assert!(!screen.contains("7501"), "{screen}");
    let link = t.env.paths().data_dir.join("bin").join("tos");
    wait("the tos link", || link.exists());

    t.send(b"tos status working --progress 42 --title Sync; sleep 300\r");
    t.wait_for("its mark", T, |s| s.contains("\u{22ef}42%"));
    t.wait_output(T, "\x1b]7501;state=working:app=termos:progress=42:msg=");

    // Another script asks, in a second pane.
    t.send(b"\x02%");
    wait("a second pane", || panes(&t).len() == 2);
    t.send(b"tos status blocked --kind auth --title Deploy --msg 'Who are you?'; sleep 300\r");
    // The line is too short for all of it.
    t.wait_for("its question", T, |s| s.contains("needs you: Deploy: "));
    t.wait_output(T, "\x1b]7501;state=blocked:app=termos:kind=auth:msg=");
    let all = panes(&t);
    let state = |p: &Value| p["status"]["state"].as_str().map(str::to_owned);
    let mut states: Vec<_> = all.iter().filter_map(state).collect();
    states.sort();
    assert_eq!(states, ["asking", "working"], "{all:?}");
    let asks = all.iter().find(|p| p["status"]["state"] == "asking");
    let asks = asks.expect("it asks");
    assert_eq!(asks["status"]["asks"], "sign-in");
    assert_eq!(asks["waiting"], "needs-you");
    assert!(!asks["status"].to_string().contains("Who"), "no text of it");

    // And who lists the panes sees both.
    t.send(b"\x02\"");
    wait("a third pane", || panes(&t).len() == 3);
    let file = t.env.path().join("panes.txt");
    t.send(format!("tos panes > '{}'\r", file.display()).as_bytes());
    let mut listed = String::new();
    wait("the list", || {
        listed = std::fs::read_to_string(&file).unwrap_or_default();
        listed.lines().count() == 3
    });
    assert!(
        listed.contains(" working 42% ") && listed.contains(" asking "),
        "{listed}"
    );

    // Detached, TermOS has nothing to say there any more.
    t.send(b"\x02d");
    t.wait_exit(T);
    let raw = t.wait_output(T, "[detached (from session main)]");
    let last = raw.rfind("\x1b]7501;").expect("said");
    assert!(raw[last..].starts_with("\x1b]7501;state=clear\x1b\\"));
    let alternate = raw.rfind("\x1b[?1049l").expect("left");
    assert!(last < alternate, "before the terminal is given back");
}

/// TermOS in one of its own panes (`--force`) says nothing there: the pane
/// would say so too, and the state would hold itself up for ever.
#[test]
fn what_it_says_does_not_go_round_in_a_circle() {
    let t = Termos::start("");
    t.wait_ready();
    t.wait_for("a prompt", T, |s| s.contains('$'));
    let pane = panes(&t)[0]["id"].clone();
    let hook = |t: &Termos, kind: &str| {
        let event = serde_json::json!({ "pane": pane, "cli": "claude", "kind": kind });
        let out = t.run(&["msg", "agent.event", &event.to_string()]);
        assert!(out.status.success(), "{out:?}");
    };
    t.send(b"\x02%");
    wait("a second pane", || panes(&t).len() == 2);
    let inner = format!("'{}' --force attach\r", env!("CARGO_BIN_EXE_termos"));
    t.send(inner.as_bytes());
    let clients = |t: &Termos| {
        let out = t.run(&["msg", "client.list"]);
        let all = serde_json::from_slice::<Value>(&out.stdout).ok();
        all.and_then(|v| v.as_array().map(Vec::len))
    };
    wait("it shows itself", || clients(&t) == Some(2));
    hook(&t, "working");
    t.wait_output(T, "\x1b]7501;state=working:");
    // Time to be told, and to say it.
    std::thread::sleep(Duration::from_secs(1));
    hook(&t, "idle");
    wait("the end of it", || {
        let all = panes(&t);
        all.iter().all(|p| p["status"]["state"] != "working")
    });
}

/// Without TermOS around it, too; and with a fault it says so.
#[test]
fn it_needs_no_server_but_a_terminal() {
    let env = common::Env::new("");
    let bin = env.path().join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    let tos = bin.join("tos");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_termos"), &tos).expect("a link");
    let bad = std::process::Command::new(&tos)
        .args(["status", "clear", "--id", "a@b"])
        .output()
        .expect("runs");
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("is no id"));
    assert!(bad.stdout.is_empty());
}
