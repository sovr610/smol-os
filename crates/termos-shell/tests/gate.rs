// SPDX-License-Identifier: GPL-3.0-or-later
//! Gates (D-166), on a real server and a real endpoint of the system: what a
//! program in the sandbox can ask there, that everything else is refused, and
//! that a gate goes with whom it was opened for.
//!
//! The programs are connections of the test here. That a sandboxed one
//! reaches nothing but its gate is tested with the binary (`termos-cli`).

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_core::agents::{Agents, Answer};
use termos_core::app::{App, LaunchContext, LaunchKind, Launcher};
use termos_core::config::Config;
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, PROTOCOL_VERSION};
use termos_core::transport::{
    ClientEnd, ConnectError, Control, connect_frontend, control_call, handshake,
};
use termos_core::wire::{ConnKind, Hello, codes};
use termos_render::caps::Caps;
use termos_shell::server::{Server, ServerOptions};
use tokio::task::JoinHandle;

/// As long as anything may take on a slow machine.
const LONG: Duration = Duration::from_secs(30);

fn paths_in(dir: &Path) -> Paths {
    Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    }
}

/// Keeps which records were to be compared.
#[derive(Default)]
struct Boxes(Mutex<Vec<Option<String>>>);

impl Launcher for Boxes {
    fn open(&self, _: LaunchKind, _: &str, _: &LaunchContext<'_>) -> Result<Box<dyn App>, String> {
        Err("no windows here".into())
    }

    fn note_answer(&self, _: &termos_core::agents::Row, _: Answer) -> Result<(), String> {
        Ok(())
    }

    fn boxes_ended(&self, record: Option<&str>) -> Vec<String> {
        let mut all = self.0.lock().expect("lock");
        all.push(record.map(str::to_owned));
        record.map(|r| format!("{r} changed")).into_iter().collect()
    }
}

struct Test {
    socket: PathBuf,
    config: PathBuf,
    config_text: String,
    agents: Agents,
    boxes: Arc<Boxes>,
    client: ClientEnd,
    server: JoinHandle<String>,
    dir: Arc<tempfile::TempDir>,
}

impl Test {
    /// A server with one client, whose session `main` has one pane.
    async fn start(more: &str) -> Self {
        Self::start_in(Arc::new(tempfile::tempdir().expect("tempdir")), more).await
    }

    async fn start_in(dir: Arc<tempfile::TempDir>, more: &str) -> Self {
        let paths = paths_in(dir.path());
        let config = paths.config_file();
        std::fs::create_dir_all(&paths.config_dir).expect("mkdir");
        let config_text = format!(
            "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\n",
            common::shell_config()
        );
        let text = format!("{config_text}{more}");
        std::fs::write(&config, &text).expect("config");
        let mut opts = ServerOptions::new("test", paths, config.clone());
        opts.env_shell = None;
        opts.pane_env = common::pane_env();
        opts.exit_when_empty = false;
        let agents = opts.agents.clone();
        let boxes = Arc::new(Boxes::default());
        opts.launcher = Some(Arc::clone(&boxes) as Arc<dyn Launcher>);
        let server = Server::new(opts, Config::parse(&text, &config).expect("config"));
        let socket = server.options().socket_path.clone();
        let listener = server.bind().expect("bind");
        let server = tokio::spawn(server.run(Some(listener)));
        let mut hello = Hello::new(ConnKind::Frontend);
        (hello.session, hello.create) = (Some("main".into()), true);
        let (_, client) = connect_frontend(&socket, &hello).await.expect("attach");
        let hello = ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            caps: Caps::default(),
            cols: 100,
            rows: 30,
        };
        client.tx.send(hello).expect("server alive");
        Self {
            socket,
            config,
            config_text,
            agents,
            boxes,
            client,
            server,
            dir,
        }
    }

    async fn call(&self, method: &str, params: Value) -> Value {
        ask(&self.socket, method, params)
            .await
            .unwrap_or_else(|e| panic!("{method} failed: {e}"))
    }

    async fn panes(&self) -> Vec<Value> {
        let all = self.call("pane.list", json!({})).await;
        all.as_array().cloned().unwrap_or_default()
    }

    async fn pane(&self) -> u64 {
        self.panes().await[0]["id"].as_u64().expect("an id")
    }

    /// A gate for `pane`, as `termos agent external` asks for it, and the
    /// connection that holds it.
    async fn gate(&self, pane: u64, record: Option<&str>) -> (PathBuf, Control) {
        let mut holder = Control::open(&self.socket).await.expect("connect");
        let folder = self.dir.path().join("proj");
        let said = holder
            .call(
                "gate.open",
                Some(json!({
                    "pane": pane, "preset": "held", "cli": "claude", "account": "work", "folder": folder,
                    "record": record,
                })),
            )
            .await
            .expect("a gate");
        let socket = said["socket"].as_str().expect("its endpoint");
        (socket.into(), holder)
    }
}

async fn ask(socket: &Path, method: &str, params: Value) -> Result<Value, ConnectError> {
    let call = control_call(socket, method, Some(params));
    tokio::time::timeout(LONG, call).await.expect("an answer")
}

fn refused<T: std::fmt::Debug>(r: Result<T, ConnectError>) -> String {
    match r {
        Err(ConnectError::Rpc(e)) => {
            assert_eq!(e.code, codes::FORBIDDEN, "{e:?}");
            e.message
        }
        other => panic!("not refused: {other:?}"),
    }
}

/// Waits until `there` gives something.
async fn until<T>(what: &str, mut there: impl AsyncFnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(t) = there().await {
            return t;
        }
        assert!(start.elapsed() < LONG, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Every `"name.name"` the server knows of, and commands of every kind.
fn methods() -> Vec<String> {
    let source = include_str!("../src/server.rs");
    let word = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c == '-');
    let is_name = |s: &&str| s.split_once('.').is_some_and(|(a, b)| word(a) && word(b));
    let mut all: Vec<String> = source.split('"').filter(is_name).map(Into::into).collect();
    let commands = ["pane.split-right", "paste", "send-prefix", "center.open"];
    all.extend(commands.map(str::to_owned));
    all.push("hello".into());
    all.sort_unstable();
    all.dedup();
    for known in ["agent.ask", "gate.open", "pane.open", "server.kill"] {
        assert!(all.iter().any(|m| m == known), "{known} in {all:?}");
    }
    all
}

#[tokio::test]
async fn every_method_from_a_window() {
    let t = Test::start("").await;
    let own = t.pane().await;
    let open = json!({ "argv": ["hostname"], "keep": true, "focus": false });
    let other = t.call("pane.open", open).await["pane"].clone();
    t.call("clipboard.copy", json!({ "text": "the user's own" }))
        .await;
    let (gate, _holder) = t.gate(own, None).await;
    let before = |v: &[Value]| -> Vec<Value> { v.iter().map(|p| p["id"].clone()).collect() };
    let panes = before(&t.panes().await);
    let mut answered = Vec::new();
    for method in methods() {
        let params = json!({
            "pane": other, "for": "exit", "timeout": 0, "argv": ["hostname"], "text": "x",
            "keys": ["x"], "name": "mine", "command": "pane.split-right", "cli": "claude",
            "kind": "working", "why": "", "folder": "/", "what": "permission", "message": "m",
        });
        match ask(&gate, &method, params).await {
            Err(ConnectError::Rpc(e)) if e.code == codes::FORBIDDEN => {
                assert!(e.message.contains("not from a sandboxed window"), "{e:?}");
            }
            // `pane.read` takes another `command`: it was let in all the same.
            _ => answered.push(method),
        }
    }
    let may = [
        "agent.ask",
        "agent.event",
        "agent.not-kept",
        "agent.running",
        "helper.ask",
        "helper.wait",
        "pane.list",
        "pane.read",
        "pane.wait",
        "server.info",
    ];
    assert_eq!(answered, may);

    let after = t.panes().await;
    assert_eq!(before(&after), panes, "none was opened or closed");
    // What it said of the other pane counts for its own.
    let own_pane = after.iter().find(|p| p["id"] == own).expect("there");
    assert_eq!(own_pane["status"]["state"], "working", "{after:?}");
    let other = after.iter().find(|p| p["id"] == other).expect("there");
    assert!(other.get("waiting").is_none_or(Value::is_null), "{other}");
    assert_eq!(t.call("session.list", json!({})).await[0]["name"], "main");
    let copied = t.call("clipboard.get", json!({})).await;
    assert_eq!(copied["text"], "the user's own");
    // Nor does it learn where the session's socket is.
    let info = ask(&gate, "server.info", json!({})).await.expect("info");
    assert_eq!(info["pid"], std::process::id());
    let socket = t.socket.display().to_string();
    let words = serde_json::to_string(&socket).expect("text");
    assert!(
        !info.to_string().contains(words.trim_matches('"')),
        "{info}"
    );
    assert!(info.get("socket").is_none());
    for kind in [ConnKind::Frontend, ConnKind::Plugin] {
        let r = handshake(&gate, &Hello::new(kind)).await.map(|_| ());
        assert!(refused(r).contains("sandboxed window"));
    }
    assert!(!t.server.is_finished());
}

/// What the config denies agents is denied at the gate, not only by the MCP
/// server inside; and it counts from the moment it is written.
#[tokio::test]
async fn what_the_config_denies_is_denied_here() {
    let t = Test::start("").await;
    let pane = t.pane().await;
    let (gate, _holder) = t.gate(pane, None).await;
    let read = json!({ "pane": pane });
    assert!(ask(&gate, "pane.read", read.clone()).await.is_ok());
    let deny = format!(
        "{}[agents.termos-mcp]\ndeny = [\"read_pane\"]\n",
        t.config_text
    );
    std::fs::write(&t.config, deny).expect("config");
    t.call("config.reload", json!({})).await;
    assert!(refused(ask(&gate, "pane.read", read.clone()).await).contains("read_pane"));
    assert!(ask(&gate, "pane.list", json!({})).await.is_ok());
    // The user's own scripts read on.
    t.call("pane.read", read).await;
}

/// A stand-in for a plugin: it writes its endpoint and token down.
fn write_plugin(dir: &Path, name: &str) -> PathBuf {
    let d = paths_in(dir).plugins_dir().join(name);
    std::fs::create_dir_all(&d).expect("mkdir");
    let exec: &[&str] = if cfg!(windows) {
        &[
            "powershell.exe",
            "-NoProfile",
            "-Command",
            "Set-Content -Path out.tmp -Value $env:TERMOS_SOCKET, $env:TERMOS_PLUGIN_TOKEN; Move-Item -Force out.tmp out; Start-Sleep -Seconds 600",
        ]
    } else {
        &[
            "/bin/sh",
            "-c",
            "printf '%s\\n' \"$TERMOS_SOCKET\" \"$TERMOS_PLUGIN_TOKEN\" > out.tmp && mv out.tmp out && exec sleep 600",
        ]
    };
    let exec: Vec<String> = exec.iter().map(|a| format!("{a:?}")).collect();
    let text = format!("name = \"{name}\"\nexec = [{}]\n", exec.join(", "));
    std::fs::write(d.join("plugin.toml"), text).expect("manifest");
    d.join("out")
}

async fn started(out: &Path) -> (PathBuf, String) {
    until("the plugin", async || {
        let text = std::fs::read_to_string(out).ok()?;
        let mut lines = text.lines().map(|l| l.trim().to_owned());
        Some((PathBuf::from(lines.next()?), lines.next()?))
    })
    .await
}

fn as_plugin(token: Option<&str>) -> Hello {
    let mut hello = Hello::new(ConnKind::Plugin);
    hello.token = token.map(str::to_owned);
    hello
}

#[tokio::test]
async fn a_plugins_gate_takes_only_its_plugin() {
    let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
    let (one, two) = (
        write_plugin(dir.path(), "one"),
        write_plugin(dir.path(), "two"),
    );
    let both = "[plugins]\nenabled = [\"one\", \"two\"]\n";
    let t = Test::start_in(Arc::clone(&dir), both).await;
    let (gate, token) = started(&one).await;
    let (others, others_token) = started(&two).await;
    assert!(gate != others && gate != t.socket, "each its own");

    for kind in [ConnKind::Frontend, ConnKind::Control] {
        let mut hello = Hello::new(kind);
        hello.token = Some(token.clone());
        let why = refused(handshake(&gate, &hello).await.map(|_| ()));
        assert!(why.contains("the plugin `one` alone"), "{why}");
    }
    for wrong in [None, Some("x"), Some(others_token.as_str())] {
        let r = handshake(&gate, &as_plugin(wrong)).await.map(|_| ());
        assert!(refused(r).contains("unknown plugin token"));
    }
    let hello = as_plugin(Some(&token));
    let (_, mut reader, _write) = handshake(&gate, &hello).await.expect("its own");
    let list = t.call("plugin.list", json!({})).await;
    assert_eq!(list[0]["connected"], true, "{list}");
    assert_eq!(list[0]["sandbox"], "none", "it was given none");

    // Taken off the list, it has no endpoint and no connection any more.
    let less = format!("{}[plugins]\nenabled = [\"two\"]\n", t.config_text);
    std::fs::write(&t.config, less).expect("config");
    t.call("config.reload", json!({})).await;
    let ends = termos_core::transport::read_line(&mut reader);
    let end = tokio::time::timeout(LONG, ends).await.expect("it ends");
    assert!(matches!(end, Ok(None) | Err(_)), "{end:?}");
    until("the endpoint to go", async || {
        (!termos_core::local::exists(&gate)).then_some(())
    })
    .await;
    assert!(termos_core::local::exists(&others), "the other one stays");
}

#[tokio::test]
async fn a_gate_ends_with_who_asked_for_it() {
    let t = Test::start("").await;
    let pane = t.pane().await;
    let (gate, holder) = t.gate(pane, Some("a-record")).await;
    let mut inside = Control::open(&gate).await.expect("connect");
    inside.call("server.info", None).await.expect("answered");
    let wait = json!({ "pane": pane, "for": "exit" });
    let waits = inside.call("pane.wait", Some(wait));
    let (cut_off, ()) = tokio::join!(waits, async {
        // The window is closed: its program is killed, and says nothing.
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(holder);
    });
    assert!(cut_off.is_err(), "{cut_off:?}");
    until("the endpoint to go", async || {
        (!termos_core::local::exists(&gate)).then_some(())
    })
    .await;
    // The files are looked at then: those of killed servers at the start.
    let looked = until("the comparison", async || {
        let all = t.boxes.0.lock().expect("lock").clone();
        (all.len() == 2).then_some(all)
    })
    .await;
    assert_eq!(looked, [None, Some("a-record".to_owned())]);

    // Only a pane with a program gets one, and only from outside.
    let (gate, _holder) = t.gate(pane, None).await;
    let open = json!({ "pane": pane, "preset": "claude", "cli": "claude", "folder": "/" });
    refused(ask(&gate, "gate.open", open).await);
    let none = json!({ "pane": 999, "preset": "claude", "cli": "claude", "folder": "/" });
    assert!(ask(&t.socket, "gate.open", none).await.is_err());
}

#[tokio::test]
async fn an_ask_from_a_window_is_answered_by_the_user_only() {
    let t = Test::start("").await;
    let pane = t.pane().await;
    let (gate, _holder) = t.gate(pane, None).await;
    let question = |pane: Value| {
        json!({
            "pane": pane, "cli": "codex", "what": "permission", "message": "wants to use Bash",
            "text": "rm -rf build", "hold": "beside", "timeout": 60,
        })
    };
    // Without a pane nobody is asked, here or in the background.
    let said = ask(&gate, "agent.ask", question(Value::Null)).await;
    assert_eq!(said.expect("an answer")["state"], "not-held");
    assert!(t.agents.rows().iter().all(|r| r.question.is_none()));

    let asks = tokio::spawn({
        let (gate, q) = (gate.clone(), question(json!(999)));
        async move { ask(&gate, "agent.ask", q).await }
    });
    let id = until("the question", async || {
        let rows = t.agents.rows();
        let row = rows.iter().find(|r| r.question.is_some())?;
        assert_eq!(
            (row.who.as_str(), row.account.as_deref()),
            ("claude", Some("work"))
        );
        let q = row.question.as_ref()?;
        q.can_answer().then(|| q.id())
    })
    .await;
    // No other word from inside is an answer.
    for method in ["answer", "agents.answer", "pane.send-keys", "command.run"] {
        let params =
            json!({ "id": 1, "answer": "allow", "pane": pane, "keys": ["y"], "command": "paste" });
        refused(ask(&gate, method, params).await);
    }
    assert!(!asks.is_finished());
    assert_eq!(t.agents.answer(id, Answer::Allow), Ok(()));
    let said = asks.await.expect("task").expect("an answer");
    assert_eq!(
        (&said["state"], &said["answer"]),
        (&json!("answered"), &json!("allow"))
    );
}

/// A window's folder is where it was started, whatever it says: what is
/// opened from there, and it itself after a restart, is let write there.
#[tokio::test]
async fn a_window_is_restored_where_it_was_started() {
    let t = Test::start("").await;
    let shell = t.pane().await;
    let runs: &[&str] = if cfg!(windows) {
        &["ping", "-n", "600", "127.0.0.1"]
    } else {
        &["sleep", "600"]
    };
    let opened = t.call("pane.open", json!({ "argv": runs })).await;
    let pane = opened["pane"].as_u64().expect("an id");
    // One in a shell is suspended: the shell is in front, and where it is.
    let (_, _suspended) = t.gate(shell, None).await;
    let folder = t.dir.path().join("proj");
    std::fs::create_dir(&folder).expect("mkdir");
    let (gate, _holder) = t.gate(pane, None).await;
    let home = t.dir.path().display().to_string();
    let event = json!({ "pane": pane, "cli": "claude", "kind": "started", "cwd": home });
    ask(&gate, "agent.event", event).await.expect("reported");
    // It was suspended, and another one ran in the pane meanwhile.
    let mut other = Control::open(&t.socket).await.expect("connect");
    let ask_for = json!({ "pane": pane, "preset": "other", "cli": "codex", "folder": home });
    let second = other.call("gate.open", Some(ask_for)).await.expect("gate");
    drop(other);
    let second = PathBuf::from(second["socket"].as_str().expect("its endpoint"));
    until("the second gate to go", async || {
        (!termos_core::local::exists(&second)).then_some(())
    })
    .await;
    let row = until("the agent", async || t.agents.rows().first().cloned()).await;
    assert_eq!(row.folder.as_deref(), Some(folder.as_path()));
    let snapshots = paths_in(t.dir.path()).sessions_dir("test");
    t.call("server.kill", json!({})).await;
    tokio::time::timeout(LONG, t.server)
        .await
        .expect("it stops")
        .expect("server task");
    let file = std::fs::read_dir(snapshots)
        .expect("saved")
        .flatten()
        .next();
    let text = std::fs::read_to_string(file.expect("a snapshot").path()).expect("read");
    let saved: Value = serde_json::from_str(&text).expect("JSON");
    let of = |id: u64| {
        let mut all = saved["panes"].as_array().into_iter().flatten();
        all.find(|p| p["id"] == id).expect("the pane")
    };
    assert_eq!(of(pane)["cwd"], json!(folder), "{saved}");
    let agent = &of(pane)["agent"];
    // As what it was started: `claude` can be without a sandbox.
    assert_eq!(
        (&agent["cli"], &agent["account"]),
        (&json!("held"), &json!("work"))
    );
    // Elsewhere the system does not say where a shell is.
    if cfg!(target_os = "linux") {
        let here = std::env::current_dir().expect("a folder");
        assert_eq!(of(shell)["cwd"], json!(here), "{saved}");
    }
    drop(t.client);
}

/// A server that was killed leaves its gates' sockets.
#[cfg(unix)]
#[tokio::test]
async fn sockets_of_a_killed_server_are_swept() {
    let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
    let gates = paths_in(dir.path()).gates_dir();
    std::fs::create_dir_all(&gates).expect("mkdir");
    let old = |name: &str| {
        let at = gates.join(name);
        let listener = std::os::unix::net::UnixListener::bind(&at).expect("bind");
        let touched = std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(&at)
            .status();
        assert!(touched.expect("touch").success());
        (at, listener)
    };
    let (dead, gone) = old("1-1.sock");
    drop(gone);
    // A program that another test starts at this moment has it for as long as
    // it takes to start.
    while std::os::unix::net::UnixStream::connect(&dead).is_ok() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (live, _listener) = old("1-2.sock");
    let new = gates.join("1-3.sock");
    drop(std::os::unix::net::UnixListener::bind(&new).expect("bind"));
    let t = Test::start_in(dir, "").await;
    t.pane().await;
    assert!(!dead.exists());
    assert!(live.exists() && new.exists(), "one listens, one is new");
}
