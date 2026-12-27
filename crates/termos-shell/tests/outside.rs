// SPDX-License-Identifier: GPL-3.0-or-later
//! What the server tells the world around TermOS of its agents: a client's
//! terminal (`ServerMsg::Status`) and the image's console
//! (`ServerMsg::KeepAwake`).

mod common;

use std::time::Duration;

use serde_json::{Value, json};
use termos_core::agents::{Agents, Key, Kind, Place, Row, Seat, State};
use termos_core::config::Config;
use termos_core::ids::PaneId;
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use termos_core::status::{self, Status};
use termos_core::transport::ClientEnd;
use termos_core::wire::{ConnKind, Hello};
use termos_render::caps::Caps;
use termos_shell::server::{Connector, Server, ServerOptions};

struct Running {
    connector: Connector,
    agents: Agents,
    _dir: tempfile::TempDir,
}

fn start() -> Running {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths {
        config_dir: dir.path().join("config"),
        state_dir: dir.path().join("state"),
        runtime_dir: dir.path().join("run"),
        data_dir: dir.path().join("data"),
    };
    let text = format!(
        "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\n",
        common::shell_config()
    );
    let config = Config::parse(&text, &paths.config_file()).expect("config");
    let mut opts = ServerOptions::new("test", paths.clone(), paths.config_file());
    opts.env_shell = None;
    opts.pane_env = common::pane_env();
    let agents = opts.agents.clone();
    let server = Server::new(opts, config);
    let connector = server.connector();
    tokio::spawn(server.run(None));
    Running {
        connector,
        agents,
        _dir: dir,
    }
}

/// A terminal that reads reports.
fn reads() -> Caps {
    Caps {
        program_status: true,
        ..Caps::default()
    }
}

fn console() -> Caps {
    Caps {
        term: "termos-kms".into(),
        ..Caps::default()
    }
}

impl Running {
    async fn attach(&self, session: &str, caps: Caps) -> ClientEnd {
        let mut hello = Hello::new(ConnKind::Frontend);
        hello.session = Some(session.into());
        hello.create = true;
        let (_, end) = self.connector.attach(hello).await.expect("attached");
        let first = ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            caps,
            cols: 80,
            rows: 24,
        };
        end.tx.send(first).expect("server alive");
        end
    }

    async fn call(&self, method: &str, params: Value) -> Value {
        let result = self.connector.call(method, params).await;
        result.unwrap_or_else(|e| panic!("{method}: {e:?}"))
    }

    async fn pane(&self, session: &str) -> u64 {
        let panes = self.call("pane.list", json!({ "session": session })).await;
        panes[0]["id"].as_u64().expect("a pane")
    }

    /// The hooks of an agent in `pane` speak.
    async fn hook(&self, pane: u64, kind: &str) {
        let event = json!({
            "pane": pane, "cli": "claude", "kind": kind, "message": "runs a secret thing",
            "conversation": "conv-1",
        });
        self.call("agent.event", event).await;
    }
}

/// The next message of the kind that `pick` takes.
async fn next<T>(end: &mut ClientEnd, what: &str, pick: impl Fn(ServerMsg) -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let msg = tokio::time::timeout_at(deadline, end.rx.recv()).await;
        let msg = msg.unwrap_or_else(|_| panic!("no {what}"));
        if let Some(found) = pick(msg.expect("the server lives")) {
            return found;
        }
    }
}

async fn status(end: &mut ClientEnd) -> Option<Status> {
    let pick = |m| match m {
        ServerMsg::Status(s) => Some(s),
        _ => None,
    };
    next(end, "status", pick).await
}

async fn awake(end: &mut ClientEnd) -> bool {
    let pick = |m| match m {
        ServerMsg::KeepAwake(b) => Some(b),
        _ => None,
    };
    next(end, "word on the agents", pick).await
}

/// Everything sent until the server has answered a request made now.
async fn told(r: &Running, end: &mut ClientEnd) -> Vec<ServerMsg> {
    r.call("notify.send", json!({ "text": "until-here" })).await;
    let mut all = Vec::new();
    loop {
        let m = next(end, "answer", Some).await;
        if let ServerMsg::Frame(f) = &m {
            let text: String = f
                .spans
                .iter()
                .flat_map(|s| &s.cells)
                .map(|c| c.symbol.to_string())
                .collect();
            if text.contains("until-here") {
                return all;
            }
        }
        all.push(m);
    }
}

/// Waits for this state (`None`: nothing to say), and gives the words. The
/// name of a new workspace can still change, which is told again.
async fn until(end: &mut ClientEnd, state: Option<status::State>) -> Option<Status> {
    loop {
        let s = status(end).await;
        if s.as_ref().map(|s| s.state) == state {
            return s;
        }
    }
}

#[tokio::test]
async fn the_terminal_hears_of_the_most_urgent_agent() {
    use status::State::{Blocked, Working};
    let r = start();
    let mut c = r.attach("main", reads()).await;
    // What was left there before is taken back.
    assert_eq!(status(&mut c).await, None);
    let pane = r.pane("main").await;
    r.hook(pane, "working").await;
    let s = until(&mut c, Some(Working)).await.expect("it works");
    assert!(
        s.text.starts_with("claude in 0:") && s.text.ends_with(" is working"),
        "{s:?}"
    );
    r.hook(pane, "needs-you").await;
    let s = until(&mut c, Some(Blocked)).await.expect("it asks");
    assert!(
        s.text.starts_with("claude in 0:") && s.text.ends_with(" needs you"),
        "in TermOS's words, not the agent's: {s:?}"
    );

    // A session nobody shows counts too, one that another client shows not.
    r.call("session.new", json!({ "name": "other" })).await;
    let other = r.pane("other").await;
    r.hook(pane, "idle").await;
    until(&mut c, None).await;
    r.hook(other, "needs-you").await;
    let s = until(&mut c, Some(Blocked)).await.expect("one asks");
    assert!(s.text.contains(" of session other needs you"), "{s:?}");
    let mut d = r.attach("other", reads()).await;
    until(&mut c, None).await;
    let s = until(&mut d, Some(Blocked)).await.expect("one asks");
    assert!(
        s.text.ends_with(" needs you") && !s.text.contains("session"),
        "{s:?}"
    );
    drop(d);
    until(&mut c, Some(Blocked)).await;

    // Every agent that TermOS knows, here one in a window of its own.
    r.hook(other, "ended").await;
    until(&mut c, None).await;
    let seat: Seat = r.agents.seat();
    let mut row = Row::new(
        Key::fresh(),
        Kind::Own,
        "termos",
        State::Working { progress: Some(5) },
        std::time::Instant::now(),
    );
    row.place = Some(Place {
        session: "main".into(),
        pane: PaneId(pane),
    });
    seat.set(vec![row]);
    // The server looks when something happens.
    r.call("notify.send", json!({ "text": "x" })).await;
    let s = until(&mut c, Some(Working)).await.expect("it works");
    assert_eq!(s.progress, Some(5));
    assert!(s.text.starts_with("TermOS's agent in 0:"), "{s:?}");
}

/// A terminal that did not say so gets nothing it may not know.
#[tokio::test]
async fn others_are_told_nothing() {
    let r = start();
    let mut c = r.attach("main", Caps::default()).await;
    let pane = r.pane("main").await;
    r.hook(pane, "working").await;
    r.hook(pane, "needs-you").await;
    let all = told(&r, &mut c).await;
    assert!(all.iter().any(|m| matches!(m, ServerMsg::Notify { .. })));
    assert!(
        !all.iter()
            .any(|m| matches!(m, ServerMsg::Status(_) | ServerMsg::KeepAwake(_)))
    );
}

/// Who follows a pull request tells the user also when they look elsewhere
/// (D-157). A plain notice stays in TermOS.
#[tokio::test]
async fn notify_send_can_go_outside() {
    let r = start();
    let mut c = r.attach("main", Caps::default()).await;
    let key = format!("ghp_{}", "a1B2".repeat(9));
    let text = format!("#12 passed: all 7 checks {key}");
    let send = |outside: bool| json!({ "text": text, "outside": outside });
    r.call("notify.send", send(false)).await;
    let bodies = |all: Vec<ServerMsg>| -> Vec<String> {
        let all = all.into_iter();
        all.filter_map(|m| match m {
            ServerMsg::Notify { body, .. } => Some(body),
            _ => None,
        })
        .collect()
    };
    assert_eq!(bodies(told(&r, &mut c).await), Vec::<String>::new());
    r.call("notify.send", send(true)).await;
    assert_eq!(
        bodies(told(&r, &mut c).await),
        ["#12 passed: all 7 checks [redacted]"]
    );
}

/// An agent at work in any session keeps the image awake; one that waits for
/// the user does not.
#[tokio::test]
async fn the_console_hears_whether_an_agent_works() {
    let r = start();
    let mut c = r.attach("main", console()).await;
    r.call("session.new", json!({ "name": "other" })).await;
    let other = r.pane("other").await;
    r.hook(other, "working").await;
    assert!(awake(&mut c).await);
    // A console that comes later is told, too.
    let mut second = r.attach("main", console()).await;
    assert!(awake(&mut second).await);
    r.hook(other, "needs-you").await;
    assert!(!awake(&mut c).await);
    r.hook(other, "working").await;
    assert!(awake(&mut c).await);
    r.hook(other, "done").await;
    assert!(!awake(&mut c).await);
    // The harness and TermOS's own agent.
    let seat = r.agents.seat();
    let now = std::time::Instant::now();
    let works = Row::new(Key::fresh(), Kind::Plan, "harness", State::WORKING, now);
    seat.set(vec![works]);
    r.call("notify.send", json!({ "text": "x" })).await;
    assert!(awake(&mut c).await);
    drop(seat);
    r.call("notify.send", json!({ "text": "x" })).await;
    assert!(!awake(&mut c).await);
    // No terminal is around a console.
    let all = told(&r, &mut second).await;
    assert!(!all.iter().any(|m| matches!(m, ServerMsg::Status(_))));
}

/// A program can change its word at any rate; the way to a client is slow
/// perhaps. The last word gets there.
#[tokio::test]
async fn a_flood_of_words_is_a_few_messages() {
    let r = start();
    let mut c = r.attach("main", reads()).await;
    assert_eq!(status(&mut c).await, None);
    let pane = r.pane("main").await;
    let begun = std::time::Instant::now();
    for _ in 0..200 {
        r.hook(pane, "working").await;
        r.hook(pane, "needs-you").await;
    }
    r.hook(pane, "failed").await;
    let mut told = 0;
    loop {
        told += 1;
        let s = status(&mut c).await.expect("it is there");
        if s.state == status::State::Error {
            break;
        }
    }
    let most = 2 + begun.elapsed().as_millis() / 250;
    assert!(told <= most, "{told} messages");
}

/// What the user has seen is no news for the terminal either, also when
/// nothing else happens.
#[tokio::test]
async fn what_was_seen_is_taken_back() {
    let r = start();
    let mut c = r.attach("main", reads()).await;
    let pane = r.pane("main").await;
    r.call("command.run", json!({ "command": "workspace.new" }))
        .await;
    r.hook(pane, "done").await;
    until(&mut c, Some(status::State::Done)).await;
    r.call("pane.focus", json!({ "pane": pane })).await;
    until(&mut c, None).await;
}
