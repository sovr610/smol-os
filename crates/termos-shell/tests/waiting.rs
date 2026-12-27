// SPDX-License-Identifier: GPL-3.0-or-later
//! `pane.wait` and the panes that stay after their program has ended, over
//! the control socket of a real server.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_core::agents::{Agents, Key, Kind, Place, Row, State};
use termos_core::config::Config;
use termos_core::ids::PaneId;
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use termos_core::transport::{ClientEnd, ConnectError, connect_frontend, control_call};
use termos_core::wire::{ConnKind, Hello, codes};
use termos_render::caps::Caps;
use termos_render::diff::apply;
use termos_render::grid::Grid;
use termos_shell::server::{Server, ServerOptions};
use tokio::task::JoinHandle;

/// Long enough for a slow machine; nothing waits for it to pass.
const T: Duration = Duration::from_secs(30);

struct TestServer {
    socket: PathBuf,
    handle: JoinHandle<String>,
}

/// A server whose state is in `dir`, with `config` after the usual one.
fn start(dir: &Path, config: &str, env: Vec<(String, String)>) -> TestServer {
    start_with(dir, config, env, Agents::default())
}

fn start_with(dir: &Path, config: &str, env: Vec<(String, String)>, agents: Agents) -> TestServer {
    let paths = Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    };
    let config_path = paths.config_file();
    let shell = if config.contains("shell =") {
        String::new()
    } else {
        common::shell_config()
    };
    let config = format!(
        "{shell}{config}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\n"
    );
    let config = Config::parse(&config, &config_path).expect("config");
    let mut opts = ServerOptions::new("test", paths, config_path);
    opts.env_shell = None;
    opts.agents = agents;
    opts.pane_env = common::pane_env().into_iter().chain(env).collect();
    let server = Server::new(opts, config);
    let socket = server.options().socket_path.clone();
    let listener = server.bind().expect("bind");
    let handle = tokio::spawn(server.run(Some(listener)));
    TestServer { socket, handle }
}

impl TestServer {
    async fn try_call(&self, method: &str, params: Value) -> Result<Value, ConnectError> {
        let call = control_call(&self.socket, method, Some(params));
        tokio::time::timeout(T, call).await.expect("an answer")
    }

    async fn call(&self, method: &str, params: Value) -> Value {
        let got = self.try_call(method, params.clone()).await;
        got.unwrap_or_else(|e| panic!("{method} {params}: {e}"))
    }

    /// Why the server says no.
    async fn refused(&self, method: &str, params: Value) -> (i64, String) {
        match self.try_call(method, params.clone()).await {
            Err(ConnectError::Rpc(e)) => (e.code, e.message),
            other => panic!("{method} {params}: {other:?}"),
        }
    }

    /// A request that is answered later.
    fn wait(&self, params: Value) -> JoinHandle<Value> {
        let socket = self.socket.clone();
        tokio::spawn(async move {
            let call = control_call(&socket, "pane.wait", Some(params.clone()));
            let got = tokio::time::timeout(T, call).await;
            got.unwrap_or_else(|_| panic!("no answer to {params}"))
                .unwrap_or_else(|e| panic!("{params}: {e}"))
        })
    }

    async fn open(&self, mut params: Value, argv: &[&str]) -> u64 {
        params["argv"] = json!(argv);
        let id = self.call("pane.open", params).await["pane"].as_u64();
        id.expect("a pane")
    }

    /// Types a line, and gives the block it belongs to.
    async fn type_line(&self, pane: u64, line: &str) -> Value {
        let params = json!({ "pane": pane, "text": format!("{line}\r") });
        self.call("pane.send-text", params).await["block"].clone()
    }

    async fn panes(&self) -> Vec<Value> {
        let panes = self.call("pane.list", json!({})).await;
        panes.as_array().cloned().unwrap_or_default()
    }

    async fn pane(&self, id: u64) -> Option<Value> {
        self.panes().await.into_iter().find(|p| p["id"] == id)
    }

    async fn first_pane(&self) -> u64 {
        self.panes().await[0]["id"].as_u64().expect("an id")
    }

    /// Asks again until `ok` says it is so.
    async fn until(&self, what: &str, ok: impl AsyncFn() -> bool) {
        let start = Instant::now();
        while !ok().await {
            assert!(start.elapsed() < T, "{what}: {:?}", self.panes().await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Without `pane.read`, which would count as reading.
    async fn until_ended(&self, id: u64) {
        let ended = async || self.pane(id).await.is_none_or(|p| p["ended"] == true);
        self.until("the program's end", ended).await;
    }

    #[cfg(unix)]
    async fn until_shows(&self, id: u64, text: &str) {
        let shows = async || {
            let got = self.call("pane.read", json!({ "pane": id })).await;
            got["lines"].to_string().contains(text)
        };
        self.until(text, shows).await;
    }

    async fn stop(self) {
        self.call("server.kill", json!({})).await;
        let end = tokio::time::timeout(T, self.handle).await;
        end.expect("it stops").expect("the server's task");
    }
}

/// Somebody at a terminal.
struct Screen {
    client: ClientEnd,
    grid: Grid,
}

impl Screen {
    async fn attach(srv: &TestServer, cols: u16, rows: u16) -> Self {
        let mut hello = Hello::new(ConnKind::Frontend);
        hello.create = true;
        let (_, client) = connect_frontend(&srv.socket, &hello).await.expect("attach");
        let msg = ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            caps: Caps::default(),
            cols,
            rows,
        };
        client.tx.send(msg).expect("server alive");
        let mut s = Self {
            client,
            grid: Grid::new(cols, rows),
        };
        s.until("a prompt", common::has_prompt).await;
        s
    }

    async fn until(&mut self, what: &str, ok: impl Fn(&str) -> bool) {
        let end = tokio::time::Instant::now() + T;
        while !ok(&self.grid.to_text()) {
            let msg = tokio::time::timeout_at(end, self.client.rx.recv()).await;
            let msg = msg.unwrap_or_else(|_| panic!("{what}:\n{}", self.grid.to_text()));
            if let ServerMsg::Frame(f) = msg.expect("the server is there") {
                if f.clear {
                    self.grid.resize(f.cols, f.rows);
                }
                apply(&mut self.grid, &f.spans);
            }
        }
    }
}

/// A shell that marks its commands (OSC 133) and is the same everywhere.
#[cfg(unix)]
const MARKING: &str = r#"while :; do
    printf '\033]133;A\007$ \033]133;B\007'
    read -r line || exit 0
    if [ -z "$line" ]; then printf '\033]133;D;0\007'; continue; fi
    printf '\033]133;C\007'
    eval "$line"; s=$?
    printf '\033]133;D;%s\007' $s
done"#;

#[cfg(unix)]
async fn marking(srv: &TestServer) -> u64 {
    let pane = srv.open(json!({}), &["/bin/sh", "-c", MARKING]).await;
    srv.until_shows(pane, "$").await;
    pane
}

fn state(v: &Value) -> &str {
    v["state"].as_str().unwrap_or_default()
}

#[cfg(unix)]
#[tokio::test]
async fn a_command_is_waited_for_by_its_block() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    // Nothing to see where the shell says nothing.
    let plain = srv.first_pane().await;
    let (_, why) = srv
        .refused("pane.wait", json!({ "pane": plain, "for": "command" }))
        .await;
    assert!(why.contains("does not mark its commands"), "{why}");

    let pane = marking(&srv).await;
    let any = json!({ "pane": pane, "for": "command" });
    let (_, why) = srv.refused("pane.wait", any.clone()).await;
    assert!(why.contains("no command has run"), "{why}");
    let block = srv.type_line(pane, "(exit 3)").await;
    let of = |block: &Value| json!({ "pane": pane, "for": "command", "block": block });
    let end = srv.wait(of(&block)).await.expect("task");
    assert_eq!((state(&end), &end["exit"]), ("finished", &json!(3)));
    assert_eq!(end["block"], block);
    assert!(end["ran"].is_number(), "{end}");
    // Without a block: the last one, which has ended already.
    assert_eq!(srv.wait(any.clone()).await.expect("task")["exit"], 3);

    // An empty line is no command: the next one counts.
    let empty = srv.type_line(pane, "").await;
    let next = srv.wait(of(&empty));
    let prompts = async || {
        let got = srv.call("pane.read", json!({ "pane": pane })).await;
        got["lines"].to_string().matches('$').count()
    };
    srv.until("the next prompt", async || prompts().await == 3)
        .await;
    let block = srv.type_line(pane, "read -r x; (exit 7)").await;
    let mut now = of(&block);
    now["timeout"] = json!(0.2);
    assert_eq!(state(&srv.wait(now).await.expect("task")), "timeout");
    let running = srv.wait(any);
    // What a running command reads belongs to it.
    assert_eq!(srv.type_line(pane, "go on").await, block);
    for w in [next, running] {
        let end = w.await.expect("task");
        assert_eq!((state(&end), &end["exit"]), ("finished", &json!(7)));
        assert_eq!(end["block"], block);
    }

    // The shell itself ends.
    let block = srv.type_line(pane, "exit 4").await;
    let end = srv.wait(of(&block)).await.expect("task");
    assert_eq!((state(&end), &end["exit"]), ("exited", &json!(4)));
}

/// What is typed into a shell that has only just started is its first
/// command.
#[cfg(unix)]
#[tokio::test]
async fn a_shell_that_starts_will_mark_its_commands() {
    let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("bash"))
        .find(|p| p.is_file());
    let Some(bash) = bash else {
        eprintln!("skipped: bash is not installed");
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let home = vec![("HOME".to_owned(), dir.path().display().to_string())];
    let srv = start(dir.path(), &format!("shell = {bash:?}\n"), home);
    srv.call("session.new", json!({})).await;
    let pane = srv.first_pane().await;
    let block = srv.type_line(pane, "true").await;
    assert_eq!(block, 0);
    let end = srv
        .wait(json!({ "pane": pane, "for": "command", "block": block }))
        .await
        .expect("task");
    // Bash before 4.4 does not say how it ended.
    assert_eq!(state(&end), "finished", "{end}");
    assert!([json!(0), Value::Null].contains(&end["exit"]), "{end}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_text_is_waited_for() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    let text =
        |pane: u64, pattern: &str| json!({ "pane": pane, "for": "text", "pattern": pattern });

    // A program's whole output counts, also a line that has not ended.
    let script = "echo early token=q8w7e6r5t4y3u2i1o0p9; read -r x; echo no; read -r x; \
                  printf 'Listening on 4000'; read -r x; printf 'the end'; exit 5";
    let keep = json!({ "keep": true });
    let pane = srv.open(keep, &["/bin/sh", "-c", script]).await;
    srv.until_shows(pane, "early").await;
    let end = srv.wait(text(pane, "^early")).await.expect("task");
    assert_eq!(state(&end), "text");
    assert_eq!(end["line"], "early token=[redacted]");
    let port = srv.wait(text(pane, r"on \d+$"));
    srv.type_line(pane, "").await;
    srv.type_line(pane, "").await;
    assert_eq!(port.await.expect("task")["line"], "Listening on 4000");
    // The last thing it says, and what it never says.
    let last = srv.wait(text(pane, "the end"));
    let never = srv.wait(text(pane, "never"));
    let other = srv.wait(json!({ "pane": pane, "for": "exit" }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    srv.type_line(pane, "").await;
    assert_eq!(state(&last.await.expect("task")), "text");
    for w in [never, other] {
        let end = w.await.expect("task");
        assert_eq!((state(&end), &end["exit"]), ("exited", &json!(5)));
    }

    // In a shell: not the line that was typed, and nothing older.
    let pane = marking(&srv).await;
    // Not what is typed: the next line has to come after this command.
    srv.type_line(pane, &common::echo_split("r", "eady-1"))
        .await;
    srv.until_shows(pane, "ready-1").await;
    let block = srv.type_line(pane, "read -r x; echo ready-$((40+2))").await;
    let of = |pattern: &str| {
        let mut params = text(pane, pattern);
        params["block"] = block.clone();
        params
    };
    let ready = srv.wait(of("ready-"));
    let absent = srv.wait(of("never"));
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!ready.is_finished(), "only typed so far");
    srv.type_line(pane, "").await;
    assert_eq!(ready.await.expect("task")["line"], "ready-42");
    // The command has ended without it.
    let end = absent.await.expect("task");
    assert_eq!((state(&end), &end["exit"]), ("finished", &json!(0)));

    // On a full screen the lines never end.
    let block = srv
        .type_line(
            pane,
            r"printf '\033[?1049h\033[5;3Hsta''tus: up\033[1;1H'; read -r x",
        )
        .await;
    srv.until_shows(pane, "status: up").await;
    let mut up = text(pane, "status: up");
    up["block"] = block;
    assert_eq!(srv.wait(up).await.expect("task")["line"], "  status: up");

    // A shell that marks nothing: what is printed from now on.
    let pane = srv.first_pane().await;
    srv.type_line(pane, &common::echo_split("o", "ld-1")).await;
    srv.until_shows(pane, "old-1").await;
    let old = srv.wait(text(pane, "old-\\d"));
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!old.is_finished());
    srv.type_line(pane, &common::echo_split("o", "ld-2")).await;
    assert_eq!(old.await.expect("task")["line"], "old-2");

    // What it prints of marks means nothing in a pane for one command: it
    // has not ended, and what comes after them counts too, also when it is
    // off the screen at once.
    let marks = r"printf '\033]133;A\007\033]133;C\007one\n\033]133;D;0\007'";
    let script = format!("{marks}; read -r x; echo two; seq 100; read -r x; exit 9");
    let pane = srv
        .open(json!({ "keep": true }), &["/bin/sh", "-c", &script])
        .await;
    srv.until_shows(pane, "one").await;
    let end = srv.wait(json!({ "pane": pane, "for": "command" }));
    let two = srv.wait(text(pane, "^two"));
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!end.is_finished() && !two.is_finished());
    srv.type_line(pane, "").await;
    assert_eq!(two.await.expect("task")["line"], "two");
    srv.type_line(pane, "").await;
    assert_eq!(end.await.expect("task")["exit"], 9);

    let (_, why) = srv
        .refused("pane.wait", text(srv.first_pane().await, "("))
        .await;
    assert!(why.contains("unclosed"), "{why}");
    let none = json!({ "pane": srv.first_pane().await, "for": "text" });
    assert!(srv.refused("pane.wait", none).await.1.contains("`pattern`"));
}

/// Only the user should type a password: who waits hears of the question,
/// once, and the pane calls the user.
#[cfg(unix)]
#[tokio::test]
async fn a_question_for_a_password_is_told_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    // Most programs take a line; some read key by key, and show marks.
    let asks = "stty -echo; printf 'Secret, please '; read -r p; echo; \
                stty -icanon; printf '[sudo] password for ana: **'; read -r p; echo; \
                printf 'any key'; read -r p; exit 0";
    let quiet = json!({ "focus": false, "keep": true });
    let pane = srv.open(quiet, &["/bin/sh", "-c", asks]).await;
    let exit = |limit: f64| json!({ "pane": pane, "for": "exit", "timeout": limit });
    let marked = async || srv.pane(pane).await.expect("there")["waiting"] == "needs-you";

    let end = srv.wait(exit(20.0)).await.expect("task");
    assert_eq!(state(&end), "needs-input", "{end}");
    assert_eq!(end["asks"], "password");
    assert!(marked().await);
    // Known already: the next one waits for what comes then.
    let end = srv.wait(exit(1.5)).await.expect("task");
    assert_eq!(state(&end), "timeout");
    srv.type_line(pane, "x").await;
    assert!(!marked().await, "answered");
    let end = srv.wait(exit(20.0)).await.expect("task");
    assert_eq!(state(&end), "needs-input", "another question");
    // Typed keys are not shown here either, but it does not ask for a
    // password.
    srv.type_line(pane, "x").await;
    srv.until_shows(pane, "any key").await;
    let end = srv.wait(exit(1.5)).await.expect("task");
    assert_eq!(state(&end), "timeout");
    srv.type_line(pane, "").await;
    let end = srv.wait(exit(20.0)).await.expect("task");
    assert_eq!((state(&end), &end["exit"]), ("exited", &json!(0)));
}

#[tokio::test]
async fn an_agent_is_waited_for() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    let pane = srv.first_pane().await;
    let agent = json!({ "pane": pane, "for": "agent" });
    let (_, why) = srv.refused("pane.wait", agent.clone()).await;
    assert!(why.contains("no agent works"), "{why}");
    let event = async |kind: &str| {
        let event =
            json!({ "pane": pane, "cli": "codex", "kind": kind, "message": "secret words" });
        srv.call("agent.event", event).await;
    };
    let ends = async |kind: &str, wanted: &str| {
        event("working").await;
        let w = srv.wait(agent.clone());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!w.is_finished(), "it works");
        event(kind).await;
        let end = w.await.expect("task");
        assert_eq!(state(&end), wanted);
        assert!(!end.to_string().contains("secret"), "{end}");
    };
    ends("done", "finished").await;
    ends("needs-you", "asking").await;
    ends("idle", "idle").await;
    ends("failed", "failed").await;
    ends("ended", "ended").await;

    // It has finished before; what was sent to it since has not begun.
    event("done").await;
    let end = srv.wait(agent.clone()).await.expect("task");
    assert_eq!(state(&end), "finished", "at once");
    srv.type_line(pane, "").await;
    let sent = srv.wait(agent.clone());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!sent.is_finished());
    event("working").await;
    event("done").await;
    assert_eq!(state(&sent.await.expect("task")), "finished");
}

/// One whose hooks are silent, as on another machine: it says itself what it
/// does. A message that was sent to it has not been taken until it works.
#[cfg(unix)]
#[tokio::test]
async fn a_program_that_reports_is_waited_for() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    let script = r"
        say() { printf '\033]7501;state=%s\007' $1; }
        say done
        while read -r line; do sleep 0.3; say working; sleep 0.3; say done; done
        say working
    ";
    let pane = srv
        .open(json!({ "keep": true }), &["sh", "-c", script])
        .await;
    let reports = async || srv.pane(pane).await.expect("it")["status"]["state"] == "finished";
    srv.until("its first word", reports).await;
    let agent = json!({ "pane": pane, "for": "agent" });
    let end = srv.wait(agent.clone()).await.expect("task");
    assert_eq!(state(&end), "finished", "at once");
    let sent = Instant::now();
    srv.type_line(pane, "go on").await;
    let end = srv.wait(agent).await.expect("task");
    assert_eq!(state(&end), "finished");
    let took = sent.elapsed();
    assert!(took >= Duration::from_millis(600), "not before it began");
    // Its last word was that it works; but it has ended.
    let end = json!({ "pane": pane, "keys": ["C-d"] });
    srv.call("pane.send-keys", end).await;
    srv.until_ended(pane).await;
    let left = srv.pane(pane).await.expect("it stays");
    assert_eq!(left.get("status"), None, "{left}");
    assert_eq!(srv.call("agents.list", json!({})).await, json!([]));
}

/// A message that it was sent while it worked can be a part of that turn: when
/// the turn is over, nobody waits for another one.
#[cfg(unix)]
#[tokio::test]
async fn a_message_in_the_middle_of_a_turn_opens_no_other() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    let script = r"
        say() { printf '\033]7501;state=%s\007' $1; }
        say working; read -r line; sleep 0.3; say done; sleep 600
    ";
    let pane = srv.open(json!({}), &["sh", "-c", script]).await;
    let works = async || srv.pane(pane).await.expect("it")["status"]["state"] == "working";
    srv.until("its first word", works).await;
    srv.type_line(pane, "and this").await;
    let agent = json!({ "pane": pane, "for": "agent", "timeout": 5 });
    let end = srv.wait(agent).await.expect("task");
    assert_eq!(state(&end), "finished", "{end}");
}

/// A program that says itself that it works, and asks for a password: the
/// list and the way to who needs the user say so too, not only its tab.
#[cfg(unix)]
#[tokio::test]
async fn a_question_for_a_password_is_in_the_list_too() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let mut screen = Screen::attach(&srv, 100, 30).await;
    let script = r"
        printf '\033]7501;state=working\007'
        stty -echo; printf 'Password: '; read -r p; stty echo; echo; sleep 600
    ";
    let quiet = json!({ "focus": false });
    let pane = srv.open(quiet, &["sh", "-c", script]).await;
    let stands = async || {
        let p = srv.pane(pane).await.expect("it");
        (p["waiting"].clone(), p["status"]["state"].clone())
    };
    // As an agent's window is called: by its command line.
    let name = json!({ "pane": pane, "name": "./deploy --to production --all-regions" });
    srv.call("pane.rename", name).await;
    let end = srv.wait(json!({ "pane": pane, "for": "exit", "timeout": 20 }));
    assert_eq!(state(&end.await.expect("task")), "needs-input");
    let says = |s: &str| s.contains("./deploy") && s.contains("needs you: it asks");
    screen.until("the call", says).await;
    assert_eq!(stands().await, (json!("needs-you"), json!("asking")));
    let go = json!({ "command": "agent.waiting" });
    srv.call("command.run", go).await;
    assert_eq!(srv.pane(pane).await.expect("it")["focused"], true);
    srv.type_line(pane, "x").await;
    assert_eq!(stands().await, (Value::Null, json!("working")));
}

/// The last word of an agent's hook can come when its program has ended. In a
/// pane that stays nobody would take it back.
#[tokio::test]
async fn nobody_speaks_for_a_program_that_has_ended() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    let keep = json!({ "keep": true });
    let pane = srv.open(keep, &script("exit 0", "exit 0")).await;
    srv.until_ended(pane).await;
    let event =
        json!({ "pane": pane, "cli": "claude", "kind": "needs-you", "message": "runs a thing" });
    let _ = srv.try_call("agent.event", event.clone()).await;
    assert_eq!(srv.call("agents.list", json!({})).await, json!([]));
    assert_eq!(srv.pane(pane).await.expect("it")["waiting"], Value::Null);
    assert!(
        srv.refused("agent.event", event)
            .await
            .1
            .contains("has ended")
    );
}

/// Also one that no hook tells of: the list of agents wakes the server.
#[tokio::test]
async fn an_agent_of_termos_is_waited_for() {
    let dir = tempfile::tempdir().expect("tempdir");
    let agents = Agents::default();
    // Saving the session would wake the server too.
    let soon = "[session]\nsnapshot-delay-ms = 20\n";
    let srv = start_with(dir.path(), soon, Vec::new(), agents.clone());
    let _screen = Screen::attach(&srv, 100, 30).await;
    let pane = srv.first_pane().await;
    let seat = agents.seat();
    let key = Key::fresh();
    let is = |state| {
        let mut row = Row::new(key, Kind::Own, "termos", state, Instant::now());
        row.place = Some(Place {
            session: "main".into(),
            pane: PaneId(pane),
        });
        seat.set(vec![row]);
    };
    let agent = json!({ "pane": pane, "for": "agent" });
    is(State::Unknown);
    let (_, why) = srv.refused("pane.wait", agent.clone()).await;
    assert!(why.contains("has not said what it does"), "{why}");
    is(State::WORKING);
    let w = srv.wait(agent);
    // Nothing else happens on the server when it has settled.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!w.is_finished());
    is(State::Asks);
    assert_eq!(state(&w.await.expect("task")), "asking");
}

/// `cmd` on Windows, `sh` elsewhere.
fn script(unix: &'static str, windows: &'static str) -> Vec<&'static str> {
    if cfg!(windows) {
        vec!["cmd.exe", "/D", "/C", windows]
    } else {
        vec!["/bin/sh", "-c", unix]
    }
}

/// The program can end before anybody asks how.
#[tokio::test]
async fn the_status_outlives_the_pane_for_a_while() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    let pane = srv.open(json!({}), &script("exit 3", "exit 3")).await;
    srv.until_ended(pane).await;
    assert!(srv.pane(pane).await.is_none(), "it closed, as always");
    for what in ["exit", "command"] {
        let end = srv.wait(json!({ "pane": pane, "for": what })).await;
        let end = end.expect("task");
        assert_eq!((state(&end), &end["exit"]), ("exited", &json!(3)));
    }
    let (code, _) = srv
        .refused("pane.wait", json!({ "pane": pane + 1, "for": "exit" }))
        .await;
    assert_eq!(code, codes::NOT_FOUND);
}

#[tokio::test]
async fn a_kept_pane_stays_with_its_status() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "[session]\nrestore = \"always\"\n", Vec::new());
    let mut screen = Screen::attach(&srv, 120, 40).await;
    let own = srv.first_pane().await;
    // It gets the caller's variables, and TermOS's own.
    let says = script(
        "echo says $WORD in $TERMOS_PANE; exit 3",
        "echo says %WORD% in %TERMOS_PANE%& exit 3",
    );
    let params = json!({
        "pane": own, "keep": true, "focus": false,
        "env": { "WORD": "hello", "TERMOS_PANE": "%999" },
    });
    let pane = srv.open(params, &says).await;
    let end = srv.wait(json!({ "pane": pane, "for": "command" })).await;
    let end = end.expect("task");
    assert_eq!((state(&end), &end["exit"]), ("exited", &json!(3)));
    assert!(end["ran"].is_number(), "{end}");
    screen
        .until("how it ended", |s| s.contains("\u{2717} ended (3)"))
        .await;
    let listed = srv.pane(pane).await.expect("it stays");
    assert_eq!(
        (&listed["ended"], &listed["exit"]),
        (&json!(true), &json!(3))
    );
    assert_eq!(listed["focused"], false);
    let got = srv.call("pane.read", json!({ "pane": pane })).await;
    let line = got["lines"][0].as_str().unwrap_or_default();
    assert_eq!(line, format!("says hello in %{pane}"));
    // Nobody is there to type to.
    let text = json!({ "pane": pane, "text": "x\r" });
    let (_, why) = srv.refused("pane.send-text", text).await;
    assert!(why.contains("has ended"), "{why}");
    srv.call("pane.focus", json!({ "pane": pane })).await;
    let keys = json!({ "keys": ["x"] });
    assert!(
        srv.refused("pane.send-keys", keys)
            .await
            .1
            .contains("has ended")
    );

    let bad = json!({ "argv": ["x"], "env": { "A=B": "" } });
    assert!(srv.refused("pane.open", bad).await.1.contains("\"A=B\""));

    // Nothing is there that could come back with the session. (A client that is
    // still there keeps the name of a Windows pipe taken.)
    drop(screen);
    srv.stop().await;
    let srv = start(dir.path(), "[session]\nrestore = \"always\"\n", Vec::new());
    let screen = Screen::attach(&srv, 120, 40).await;
    let panes = srv.panes().await;
    assert_eq!(panes.len(), 1, "{panes:?}");
    assert!(!screen.grid.to_text().contains("ended"));

    // Nor is a session of nothing else.
    let shell = srv.first_pane().await;
    let keep = json!({ "keep": true });
    let ended = srv.open(keep, &script("exit 0", "exit 0")).await;
    srv.until_ended(ended).await;
    srv.call("pane.kill", json!({ "pane": shell })).await;
    assert_eq!(srv.panes().await.len(), 1);
    srv.stop().await;
    let sessions = dir.path().join("state").join("sessions").join("test");
    let saved: Vec<_> = std::fs::read_dir(sessions)
        .into_iter()
        .flatten()
        .flatten()
        .map(|f| f.file_name())
        .collect();
    assert!(saved.is_empty(), "{saved:?}");
}

/// A new one takes the place of one that was read; what failed and nobody
/// has read stays.
#[cfg(unix)]
#[tokio::test]
async fn kept_panes_have_a_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 200, 60).await;
    let own = srv.first_pane().await;
    let keep = json!({ "pane": own, "keep": true, "focus": false });
    let run = async |script: &str| {
        let pane = srv.open(keep.clone(), &["/bin/sh", "-c", script]).await;
        if !script.starts_with("read") {
            srv.until_ended(pane).await;
        }
        pane
    };
    let read = async |pane: u64| {
        srv.call("pane.read", json!({ "pane": pane })).await;
    };
    let count = async || srv.panes().await.len();

    let failed = run("exit 1").await;
    let place = srv.pane(failed).await.expect("there");
    // Read while it still ran does not count.
    let going = run("read -r x; echo late; exit 0").await;
    read(going).await;
    srv.type_line(going, "").await;
    srv.until_ended(going).await;
    let third = run("exit 0").await;
    assert_eq!(count().await, 4);
    assert!(srv.pane(going).await.is_some());
    // Read, it goes, and the new one has its place.
    read(failed).await;
    let next = run("exit 1").await;
    assert!(srv.pane(failed).await.is_none());
    let there = srv.pane(next).await.expect("there");
    for of in ["cols", "rows", "workspace", "floating"] {
        assert_eq!(there[of], place[of], "{of}");
    }

    // Not one that the user left the focus in: they would type into the new
    // one when they come back.
    let close = async |pane: u64| {
        srv.call("pane.kill", json!({ "pane": pane })).await;
    };
    srv.call("pane.focus", json!({ "pane": next })).await;
    let elsewhere = async || {
        srv.call("command.run", json!({ "command": "workspace.new" }))
            .await;
        let mut panes = srv.panes().await.into_iter();
        let shell = panes.find(|p| p["workspace"] == 1).expect("a shell");
        shell["id"].as_u64().expect("an id")
    };
    let shell = elsewhere().await;
    read(next).await;
    close(run("exit 0").await).await;
    assert!(srv.pane(next).await.is_some());
    close(shell).await;
    srv.call("pane.focus", json!({ "pane": own })).await;
    let next = run("exit 1").await;

    // Full: one that worked goes unread, the oldest first.
    for _ in 0..5 {
        run("exit 1").await;
    }
    assert_eq!(count().await, 9);
    run("exit 1").await;
    assert!(srv.pane(going).await.is_none());
    run("read -r x").await;
    assert!(srv.pane(third).await.is_none());
    assert_eq!(count().await, 9);
    let mut full = keep.clone();
    full["argv"] = json!(["true"]);
    let (_, why) = srv.refused("pane.open", full.clone()).await;
    assert!(why.contains("8 panes"), "{why}");
    assert_eq!(count().await, 9);
    // Of another pane there are none yet.
    full["pane"] = json!(next);
    srv.call("pane.open", full.clone()).await;
    // Of a pane that is closed: what was read goes with the next one from
    // anywhere, which does not take its place in another workspace. What
    // failed unread stays.
    let other = elsewhere().await;
    let mut of_it = Vec::new();
    for _ in 0..2 {
        let from = json!({ "pane": other, "keep": true, "focus": false });
        let pane = srv.open(from, &["/bin/sh", "-c", "exit 1"]).await;
        srv.until_ended(pane).await;
        of_it.push(pane);
    }
    for pane in [of_it[1], own] {
        srv.call("pane.focus", json!({ "pane": pane })).await;
    }
    read(of_it[0]).await;
    close(other).await;
    let opened = srv.call("pane.open", full.clone()).await["pane"].as_u64();
    let opened = srv.pane(opened.expect("an id")).await.expect("there");
    assert_eq!(opened["workspace"], 0);
    assert!(srv.pane(of_it[0]).await.is_none());
    assert!(srv.pane(of_it[1]).await.is_some());
    // The user closes one as any other, without a question: it has ended.
    srv.call("pane.focus", json!({ "pane": next })).await;
    srv.call("command.run", json!({ "command": "pane.kill" }))
        .await;
    assert!(srv.pane(next).await.is_none());
    run("exit 0").await;
}

/// What an agent opens leaves the user where they are.
#[tokio::test]
async fn a_quiet_pane_takes_nothing_from_the_user() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let mut screen = Screen::attach(&srv, 100, 30).await;
    let agents = srv.first_pane().await;
    // The user is in another workspace, zoomed into one of two panes.
    for command in ["workspace.new", "pane.split-right", "pane.zoom"] {
        srv.call("command.run", json!({ "command": command })).await;
    }
    let focused = async || {
        let panes = srv.panes().await;
        let of = panes.iter().find(|p| p["focused"] == true);
        of.and_then(|p| p["id"].as_u64()).expect("a focused pane")
    };
    let user = focused().await;
    let wait = script("read -r x", "set /p x=");
    let quiet = |pane: u64| json!({ "pane": pane, "focus": false });
    let there = srv.open(quiet(agents), &wait).await;
    let beside = srv.open(quiet(user), &wait).await;
    assert_eq!(focused().await, user);
    let place = async |id: u64| {
        let p = srv.pane(id).await.expect("there");
        (p["workspace"].clone(), p["floating"].clone())
    };
    assert_eq!(place(there).await, (json!(0), json!(false)));
    assert_eq!(place(beside).await.0, 1);
    screen.until("still zoomed", |s| s.contains('Z')).await;
    // No room beside it: it floats, still without the focus.
    let mut last = beside;
    for _ in 0..4 {
        last = srv.open(quiet(user), &wait).await;
    }
    assert_eq!(place(last).await, (json!(1), json!(true)));
    assert_eq!(focused().await, user);
    // By default the user is taken there, as ever.
    let new = srv.open(json!({ "pane": agents }), &wait).await;
    assert_eq!(focused().await, new);
    let (code, _) = srv
        .refused(
            "pane.open",
            json!({ "argv": ["x"], "pane": 999, "focus": false }),
        )
        .await;
    assert_eq!(code, codes::NOT_FOUND);
}

/// All that a program prints is kept as a run, however little of it the pane
/// still has, and is there when the wait for its end is answered.
#[tokio::test]
async fn what_a_program_prints_is_kept_as_a_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "scrollback = 20\n", Vec::new());
    let _screen = Screen::attach(&srv, 120, 40).await;
    let logs = termos_core::runs::RunLogs::new(&dir.path().join("state"));
    let all = termos_core::runs::Query {
        from: Some(1),
        lines: 1000,
        search: None,
    };
    let says = script(
        "echo token=q8w7e6r5t4y3u2i1o0p9; i=0; while [ $i -lt 200 ]; do i=$((i+1)); echo line $i; done; read -r x; exit 3",
        "echo token=q8w7e6r5t4y3u2i1o0p9& (for /l %i in (1,1,200) do @echo line %i)& set /p x=& exit 3",
    );
    let open = json!({ "keep": true, "focus": false, "log": "PASSWORD=hunter2hunter2 make", "argv": says });
    let opened = srv.call("pane.open", open).await;
    let (pane, run) = (&opened["pane"], opened["run"].as_str().expect("a run"));
    let why = logs.read(run, &all).expect_err("not yet");
    assert!(why.contains("goes on"), "{why}");
    srv.type_line(pane.as_u64().expect("an id"), "").await;
    let end = srv.wait(json!({ "pane": pane, "for": "exit" })).await;
    let end = end.expect("task");
    assert_eq!((state(&end), &end["exit"]), ("exited", &json!(3)));
    assert_eq!(end["run"], run);
    let text = logs.read(run, &all).expect("all of it");
    for shown in [
        "$ PASSWORD=[redacted] make",
        "token=[redacted]",
        "line 1\n",
        "line 200",
        "[exit status 3]",
    ] {
        assert!(text.contains(shown), "{shown}: {text}");
    }
    assert!(
        !text.contains("hunter2") && !text.contains("q8w7"),
        "{text}"
    );

    // Without being asked, nothing is written down.
    let quick = script("echo hello", "echo hello");
    let pane = srv.open(json!({ "keep": true }), &quick).await;
    let end = srv.wait(json!({ "pane": pane, "for": "exit" })).await;
    assert!(end.expect("task").get("run").is_none());
    assert_eq!(
        std::fs::read_dir(dir.path().join("state/runs"))
            .expect("runs")
            .count(),
        1
    );
}

/// A program that prints without a pause, faster than TermOS reads it, holds
/// up nobody else.
#[cfg(unix)]
#[tokio::test]
async fn a_flood_leaves_the_others_their_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let srv = start(dir.path(), "", Vec::new());
    let _screen = Screen::attach(&srv, 100, 30).await;
    // One word: the `yes` of macOS prints no more than that. The end is only
    // for when this fails.
    let flood = "yes flooding & sleep 20; kill $!";
    let keep = json!({ "keep": true, "focus": false });
    let pane = srv.open(keep, &["/bin/sh", "-c", flood]).await;
    srv.until_shows(pane, "flooding").await;
    let never = json!({ "pane": pane, "for": "text", "pattern": "never", "timeout": 0.5 });
    let end = srv.wait(never).await.expect("task");
    assert_eq!(state(&end), "timeout");
    let still = srv.pane(pane).await.expect("there");
    assert!(still.get("ended").is_none(), "answered while it goes on");
    srv.call("pane.kill", json!({ "pane": pane })).await;
}
