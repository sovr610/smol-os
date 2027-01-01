// SPDX-License-Identifier: GPL-3.0-or-later
//! The session server over its real endpoint (a Unix socket, or a named
//! pipe on Windows): attach, detach and reattach,
//! several clients, the handshake checks, the control API, session
//! switching, incremental frames and a silent idle server.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_core::config::Config;
use termos_core::input::{KeyCode, KeyEvent};
use termos_core::local::PeerId;
use termos_core::paths::Paths;
use termos_core::proto::{ClientMsg, ImagePlacement, PROTOCOL_VERSION, ServerMsg};
use termos_core::transport::{ClientEnd, ConnectError, connect_frontend, control_call};
use termos_core::wire::{ConnKind, Hello, codes};
use termos_render::caps::Caps;
use termos_render::diff::{apply, cell_count};
use termos_render::grid::Grid;
use termos_shell::server::{Server, ServerOptions};
use tokio::task::JoinHandle;

fn base_config() -> String {
    format!(
        "{}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\n",
        common::shell_config()
    )
}

struct TestServer {
    socket: PathBuf,
    connector: termos_shell::server::Connector,
    handle: JoinHandle<String>,
    _dir: Option<tempfile::TempDir>,
}

fn paths_in(dir: &Path) -> Paths {
    Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    }
}

/// Starts a server whose state lives in `dir` (so a later server can find
/// its snapshots).
fn start_in(dir: &Path, extra_config: &str, tweak: impl FnOnce(&mut ServerOptions)) -> TestServer {
    let paths = paths_in(dir);
    let config_path = paths.config_file();
    let config =
        Config::parse(&format!("{}{extra_config}", base_config()), &config_path).expect("config");
    let mut opts = ServerOptions::new("test", paths, config_path);
    opts.env_shell = None;
    opts.pane_env = common::pane_env();
    tweak(&mut opts);
    let server = Server::new(opts, config);
    let socket = server.options().socket_path.clone();
    let listener = server.bind().expect("bind");
    let connector = server.connector();
    let handle = tokio::spawn(server.run(Some(listener)));
    TestServer {
        socket,
        connector,
        handle,
        _dir: None,
    }
}

async fn start_with(extra_config: &str, tweak: impl FnOnce(&mut ServerOptions)) -> TestServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut srv = start_in(dir.path(), extra_config, tweak);
    srv._dir = Some(dir);
    srv
}

async fn start() -> TestServer {
    start_with("", |_| {}).await
}

fn frontend(session: Option<&str>, create: bool) -> Hello {
    let mut h = Hello::new(ConnKind::Frontend);
    h.session = session.map(str::to_owned);
    h.create = create;
    h
}

/// An attached client with a mirror of its screen.
struct Screen {
    client: ClientEnd,
    grid: Grid,
    session: String,
}

impl Screen {
    async fn attach(socket: &Path, hello: Hello, cols: u16, rows: u16) -> Self {
        Self::attach_with(socket, hello, cols, rows, Caps::default()).await
    }

    async fn attach_with(socket: &Path, hello: Hello, cols: u16, rows: u16, caps: Caps) -> Self {
        let (reply, client) = connect_frontend(socket, &hello).await.expect("attach");
        client
            .tx
            .send(ClientMsg::Hello {
                version: PROTOCOL_VERSION,
                caps,
                cols,
                rows,
            })
            .expect("server alive");
        Self {
            client,
            grid: Grid::new(cols, rows),
            session: reply.session.unwrap_or_default(),
        }
    }

    fn text(&self) -> String {
        self.grid.to_text()
    }

    fn key(&self, k: KeyEvent) {
        self.client
            .tx
            .send(ClientMsg::Key(k))
            .expect("server alive");
    }

    fn type_text(&self, text: &str) {
        for c in text.chars() {
            self.key(match c {
                '\r' => KeyEvent::plain(KeyCode::Enter),
                c => KeyEvent::ch(c),
            });
        }
    }

    /// Applies frames until `pred(screen)` holds; returns the cells sent.
    async fn until(&mut self, what: &str, pred: impl Fn(&str) -> bool) -> usize {
        let mut cells = 0;
        // A busy machine takes long to compile a widget.
        let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
        loop {
            if pred(&self.text()) {
                return cells;
            }
            let msg = tokio::time::timeout_at(deadline, self.client.rx.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}:\n{}", self.text()));
            match msg {
                Some(ServerMsg::Frame(f)) => {
                    if f.clear {
                        self.grid.resize(f.cols, f.rows);
                    }
                    cells += cell_count(&f.spans);
                    apply(&mut self.grid, &f.spans);
                }
                Some(_) => {}
                None => panic!("server hung up while waiting for {what}:\n{}", self.text()),
            }
        }
    }

    /// Applies frames until the server ends the connection (`Detached`,
    /// `Exit`, or hanging up) and returns that.
    async fn next_event(&mut self, what: &str) -> Option<ServerMsg> {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(15), self.client.rx.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}:\n{}", self.text()));
            match msg {
                Some(ServerMsg::Frame(f)) => {
                    if f.clear {
                        self.grid.resize(f.cols, f.rows);
                    }
                    apply(&mut self.grid, &f.spans);
                }
                Some(
                    ServerMsg::Title(_)
                    | ServerMsg::Bell
                    | ServerMsg::Clipboard(_)
                    | ServerMsg::Notify { .. },
                ) => {}
                other => return other,
            }
        }
    }

    /// Waits until a shell prompt is on screen.
    async fn ready(&mut self) {
        self.until("a shell prompt", |s| {
            s.lines().any(|l| l.trim_end().ends_with(['$', '#']))
        })
        .await;
    }
}

/// Runs `cmd` in the shell and waits for its output line.
async fn run_shell(screen: &mut Screen, cmd: &str, expect: &str) {
    screen.type_text(&format!("{cmd}\r"));
    screen
        .until(expect, |s| {
            s.lines()
                .any(|l| l.trim_end().ends_with(expect) && !l.contains("echo"))
        })
        .await;
}

/// Whether some pane has a line that is `text`, possibly after a prompt
/// (typeahead), but not the command that printed it. Rows hold several
/// panes side by side, separated by `│`.
fn in_a_pane(screen: &str, text: &str) -> bool {
    screen.lines().any(|l| {
        l.split('│').any(|cell| {
            cell.trim().strip_suffix(text).is_some_and(|before| {
                let before = before.trim_end();
                before.is_empty() || before.ends_with(['$', '#'])
            })
        })
    })
}

fn rpc_code(err: ConnectError) -> i64 {
    match err {
        ConnectError::Rpc(e) => e.code,
        other => panic!("expected an RPC error, got {other}"),
    }
}

async fn call(socket: &Path, method: &str, params: Value) -> Value {
    control_call(socket, method, Some(params))
        .await
        .unwrap_or_else(|e| panic!("{method} failed: {e}"))
}

#[tokio::test]
async fn frames_are_incremental_and_idle_is_silent() {
    let srv = start().await;
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;
    assert_eq!(s.session, "main");
    s.ready().await;
    run_shell(&mut s, &common::echo_split("rea", "dy"), "ready").await;
    // On macOS `sh` starts `bash` in its place: the first key after that
    // brings the pane's name up to date as well.
    tokio::time::sleep(Duration::from_millis(300)).await;
    s.key(KeyEvent::ch('P'));
    s.until("echoed P", |t| t.contains('P')).await;
    // Let the prompt settle, then make sure nothing else arrives: no
    // timers, no redraws while idle.
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(m) = s.client.rx.try_recv() {
        if let ServerMsg::Frame(f) = m {
            apply(&mut s.grid, &f.spans);
        }
    }
    let idle = tokio::time::timeout(Duration::from_millis(500), s.client.rx.recv()).await;
    assert!(idle.is_err(), "idle server sent {idle:?}");

    // One keystroke echoed by the shell changes exactly one cell.
    s.key(KeyEvent::ch('Q'));
    let cells = s.until("echoed Q", |t| t.contains('Q')).await;
    assert_eq!(
        cells, 1,
        "a single echoed character should be a one-cell frame"
    );
}

#[tokio::test]
async fn detach_and_reattach_keep_the_screen_and_the_shell() {
    let srv = start().await;
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;
    s.ready().await;
    run_shell(&mut s, &common::echo_split("mark", "er-1"), "marker-1").await;
    // Panes learn where the server is (and which session they are in).
    if cfg!(windows) {
        run_shell(&mut s, "echo T=%TERMOS%", ",$1").await;
    } else {
        run_shell(&mut s, "echo T=${TERMOS##*,}", "T=$1").await;
    }
    // C-b d detaches.
    s.key(KeyEvent::ctrl('b'));
    s.key(KeyEvent::ch('d'));
    match s.next_event("detach").await {
        Some(ServerMsg::Detached { session }) => assert_eq!(session, "main"),
        other => panic!("expected Detached, got {other:?}"),
    }
    let list = call(&srv.socket, "session.list", json!({})).await;
    assert_eq!(list[0]["name"], "main");
    assert_eq!(list[0]["clients"], 0);

    // Reattach (no session named, no create): the same shell and screen.
    let mut s = Screen::attach(&srv.socket, frontend(None, false), 80, 24).await;
    assert_eq!(s.session, "main");
    s.until("the earlier output", |t| t.contains("marker-1"))
        .await;
    run_shell(&mut s, &common::echo_split("mark", "er-2"), "marker-2").await;
    assert!(s.text().contains("marker-1"));
}

#[tokio::test]
async fn two_clients_share_a_session() {
    let srv = start_with("[session]\nwindow-size = \"largest\"\n", |_| {}).await;
    let mut a = Screen::attach(&srv.socket, frontend(Some("main"), true), 80, 24).await;
    a.ready().await;
    let mut b = Screen::attach(&srv.socket, frontend(Some("main"), false), 60, 20).await;
    // The session stays at the largest size; the small client sees it
    // cropped to its terminal (so without the status line at row 23).
    b.ready().await;
    assert!(!b.text().contains("[main]"));
    assert_eq!((b.grid.cols(), b.grid.rows()), (60, 20));
    // Keys from the second client reach the pane; both see the output.
    run_shell(&mut b, &common::echo_split("sha", "red"), "shared").await;
    a.until("output typed by the other client", |t| t.contains("shared"))
        .await;
    let clients = call(&srv.socket, "client.list", json!({})).await;
    assert_eq!(clients.as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn handshake_rejects_other_users_bad_versions_and_missing_sessions() {
    let srv = start_with("", |o| o.allowed_peer = PeerId::nobody()).await;
    let err = connect_frontend(&srv.socket, &frontend(None, true))
        .await
        .expect_err("a foreign uid must be refused");
    assert_eq!(rpc_code(err), codes::FORBIDDEN);
    let err = control_call(&srv.socket, "server.info", None)
        .await
        .expect_err("control connections too");
    assert_eq!(rpc_code(err), codes::FORBIDDEN);

    let srv = start().await;
    let mut old = frontend(None, true);
    old.version = PROTOCOL_VERSION + 1;
    let err = connect_frontend(&srv.socket, &old)
        .await
        .expect_err("version mismatch");
    assert_eq!(rpc_code(err), codes::VERSION_MISMATCH);
    let err = connect_frontend(&srv.socket, &frontend(Some("nope"), false))
        .await
        .expect_err("no such session");
    assert_eq!(rpc_code(err), codes::NOT_FOUND);
}

#[tokio::test]
async fn control_api_drives_sessions_and_panes() {
    let srv = start().await;
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 100, 30).await;
    s.ready().await;

    let info = call(&srv.socket, "server.info", json!({})).await;
    assert_eq!(info["pid"], std::process::id());
    assert_eq!(info["sessions"], 1);

    // Named commands work through command.run and directly as methods.
    call(
        &srv.socket,
        "command.run",
        json!({"command": "pane.split-right"}),
    )
    .await;
    call(&srv.socket, "pane.split-down", json!({"session": "main"})).await;
    let panes = call(&srv.socket, "pane.list", json!({"session": "main"})).await;
    let panes = panes.as_array().expect("array");
    assert_eq!(panes.len(), 3);
    assert!(panes.iter().all(|p| p["session"] == "main"));
    let focused: Vec<&Value> = panes.iter().filter(|p| p["focused"] == true).collect();
    assert_eq!(focused.len(), 1);
    let target = focused[0]["id"].as_u64().expect("pane id");

    // Text typed into a pane by id.
    call(
        &srv.socket,
        "pane.send-text",
        json!({"pane": target, "text": format!("{}\r", common::echo_split("via", "-api"))}),
    )
    .await;
    s.until("text sent through the API", |t| in_a_pane(t, "via-api"))
        .await;
    // And read back (TermOS's MCP server reads panes this way).
    let read = call(
        &srv.socket,
        "pane.read",
        json!({"pane": target, "lines": 50}),
    )
    .await;
    let lines = read["lines"].as_array().expect("lines");
    assert!(
        lines.iter().any(|l| l.as_str() == Some("via-api")),
        "{read}"
    );
    let few = call(
        &srv.socket,
        "pane.read",
        json!({"pane": target, "lines": 1}),
    )
    .await;
    assert_eq!(few["lines"].as_array().map(Vec::len), Some(1), "{few}");
    call(
        &srv.socket,
        "pane.send-keys",
        json!({"pane": target, "keys": ["e", "c", "h", "o", "Space", "k", "e", "y", "s", "Enter"]}),
    )
    .await;
    s.until("keys sent through the API", |t| in_a_pane(t, "keys"))
        .await;

    call(
        &srv.socket,
        "notify.send",
        json!({"text": "hello from a script"}),
    )
    .await;
    s.until("the toast", |t| t.contains("hello from a script"))
        .await;

    call(&srv.socket, "pane.kill", json!({"pane": target})).await;
    let panes = call(&srv.socket, "pane.list", json!({})).await;
    assert_eq!(panes.as_array().map(Vec::len), Some(2));

    // Sessions: create, rename, list, kill.
    let new = call(&srv.socket, "session.new", json!({"name": "work"})).await;
    assert_eq!(new["name"], "work");
    call(
        &srv.socket,
        "session.rename",
        json!({"session": "work", "name": "play"}),
    )
    .await;
    let list = call(&srv.socket, "session.list", json!({})).await;
    let names: Vec<&str> = list
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert_eq!(names, ["main", "play"]);
    call(&srv.socket, "session.kill", json!({"session": "play"})).await;

    // Errors are JSON-RPC errors with useful codes.
    let err = control_call(&srv.socket, "no.such-method", None)
        .await
        .expect_err("unknown method");
    assert_eq!(rpc_code(err), codes::METHOD_NOT_FOUND);
    let err = control_call(&srv.socket, "session.new", Some(json!({"name": "main"})))
        .await
        .expect_err("duplicate name");
    assert_eq!(rpc_code(err), codes::INVALID_PARAMS);
    let err = control_call(&srv.socket, "pane.kill", Some(json!({"pane": 999_999})))
        .await
        .expect_err("no such pane");
    assert_eq!(rpc_code(err), codes::NOT_FOUND);

    // Give the killed session a moment to go, then check it went.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let list = call(&srv.socket, "session.list", json!({})).await;
    assert_eq!(list.as_array().map(Vec::len), Some(1));
}

/// A display the console lets go says Bye: the server detaches that
/// client at once, though its connection is still open (D-128).
#[tokio::test]
async fn a_client_that_says_bye_is_let_go() {
    let srv = start().await;
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;
    s.ready().await;
    let display = Caps {
        own_workspace: true,
        ..Caps::default()
    };
    let second =
        Screen::attach_with(&srv.socket, frontend(Some("main"), false), 100, 30, display).await;
    let clients = || {
        let socket = srv.socket.clone();
        async move { call(&socket, "session.list", json!({})).await[0]["clients"].clone() }
    };
    assert_eq!(clients().await, 2);
    second.client.tx.send(ClientMsg::Bye).expect("send");
    let mut left = false;
    for _ in 0..50 {
        if clients().await == 1 {
            left = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(left, "the display's client is still attached");
    drop(second);
}

#[tokio::test]
async fn clients_switch_sessions_and_move_when_one_ends() {
    let srv = start().await;
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;
    s.ready().await;
    call(&srv.socket, "session.new", json!({"name": "work"})).await;
    // C-b ) goes to the next session.
    s.key(KeyEvent::ctrl('b'));
    s.key(KeyEvent::ch(')'));
    s.until("the work session", |t| t.contains("[work]")).await;
    s.ready().await;
    run_shell(&mut s, &common::echo_split("in-wo", "rk"), "in-work").await;
    // Back with C-b (.
    s.key(KeyEvent::ctrl('b'));
    s.key(KeyEvent::ch('('));
    s.until("the main session", |t| t.contains("[main]")).await;
    let list = call(&srv.socket, "session.list", json!({})).await;
    assert_eq!(list[0]["clients"], 1);
    assert_eq!(list[1]["clients"], 0);
    // Ending the session a client is in moves it to another one.
    call(&srv.socket, "session.kill", json!({"session": "main"})).await;
    s.until("the remaining session", |t| {
        t.contains("[work]") && t.contains("in-work")
    })
    .await;
}

#[tokio::test]
async fn the_server_stops_with_its_last_session_and_removes_the_socket() {
    let srv = start().await;
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;
    s.ready().await;
    s.type_text("exit\r");
    match s.next_event("exit").await {
        Some(ServerMsg::Exit { .. }) => {}
        other => panic!("expected Exit, got {other:?}"),
    }
    let reason = tokio::time::timeout(Duration::from_secs(10), srv.handle)
        .await
        .expect("server stops")
        .expect("server task");
    assert_eq!(reason, "no sessions are left");
    assert!(
        !termos_core::local::exists(&srv.socket),
        "endpoint left behind"
    );
}

#[tokio::test]
async fn server_kill_and_resize() {
    let srv = start().await;
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;
    s.ready().await;
    s.client
        .tx
        .send(ClientMsg::Resize { cols: 60, rows: 20 })
        .expect("alive");
    loop {
        match s.client.rx.recv().await {
            Some(ServerMsg::Frame(f)) if f.clear && f.cols == 60 && f.rows == 20 => break,
            Some(_) => {}
            None => panic!("no full frame after resize"),
        }
    }
    // A second server on the same socket is refused while this one runs.
    let dup = {
        let dir = srv.socket.parent().expect("socket dir").to_owned();
        let paths = Paths {
            config_dir: dir.join("c"),
            state_dir: dir.join("s"),
            runtime_dir: dir.clone(),
            data_dir: dir.clone(),
        };
        let mut o = ServerOptions::new("test", paths, dir.join("c.toml"));
        o.socket_path = srv.socket.clone();
        Server::new(o, Config::default()).bind()
    };
    assert!(dup.is_err(), "a second server bound a live socket");

    call(&srv.socket, "server.kill", json!({})).await;
    match s.next_event("exit").await {
        Some(ServerMsg::Exit { reason }) => assert!(reason.contains("killed"), "{reason}"),
        other => panic!("expected Exit, got {other:?}"),
    }
    let reason = tokio::time::timeout(Duration::from_secs(10), srv.handle)
        .await
        .expect("server stops")
        .expect("server task");
    assert_eq!(reason, "killed by request");
    assert!(!termos_core::local::exists(&srv.socket));
}

/// Asks the server to stop and waits until it has.
async fn kill(srv: TestServer) {
    call(&srv.socket, "server.kill", json!({})).await;
    tokio::time::timeout(Duration::from_secs(10), srv.handle)
        .await
        .expect("server stops")
        .expect("server task");
}

/// Polls `pane.list` until `pred` holds for it.
#[cfg(target_os = "linux")]
async fn until_panes(socket: &Path, what: &str, pred: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let panes = call(socket, "pane.list", json!({})).await;
        let panes = panes.as_array().cloned().unwrap_or_default();
        if pred(&panes) {
            return panes;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}: {panes:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sessions_survive_a_server_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let work = dir.path().join("work dir");
    std::fs::create_dir(&work).expect("mkdir");
    std::fs::write(work.join("notes.txt"), "remembered line\n").expect("write");
    let snapshots = paths_in(dir.path()).sessions_dir("test");
    let config = |policy: &str| {
        format!(
            "[session]\nrestore = \"{policy}\"\nrestore-programs = [\"tail\"]\nsnapshot-delay-ms = 50\n"
        )
    };

    // 1. A session with two panes: `tail` (allowlisted) in `work dir`, and
    //    `sleep` (not allowlisted).
    let srv = start_in(dir.path(), &config("always"), |_| {});
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 100, 30).await;
    s.ready().await;
    s.type_text(&format!("cd '{}' && tail -f notes.txt\r", work.display()));
    s.until("tail", |t| t.contains("remembered line")).await;
    call(
        &srv.socket,
        "command.run",
        json!({"command": "pane.split-right"}),
    )
    .await;
    s.ready().await;
    s.type_text("sleep 1000\r");
    until_panes(&srv.socket, "sleep in front", |p| {
        p.iter().any(|p| p["name"] == "sleep")
    })
    .await;
    kill(srv).await;
    let saved = std::fs::read_to_string(snapshots.join("main.json")).expect("snapshot written");
    assert!(
        saved.contains("\"notes.txt\""),
        "tail's command line is kept"
    );
    assert!(saved.contains("\"sleep\""), "sleep is named");
    assert!(
        !saved.contains("\"1000\""),
        "but its command line is not kept"
    );

    // 2. restore = always: the next server brings it back by itself.
    let srv = start_in(dir.path(), &config("always"), |_| {});
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 100, 30).await;
    assert_eq!(s.session, "main");
    s.until("tail re-run in the saved directory", |t| {
        t.contains("remembered line")
    })
    .await;
    s.until("the skipped program named", |t| {
        t.contains("not restarted: sleep")
    })
    .await;
    let panes = until_panes(&srv.socket, "two panes", |p| p.len() == 2).await;
    assert!(
        panes
            .iter()
            .any(|p| p["cwd"].as_str().is_some_and(|c| c.ends_with("work dir"))),
        "{panes:?}"
    );
    kill(srv).await;

    // 3. restore = ask, answered "y": the asking session becomes the saved
    //    one.
    let srv = start_in(dir.path(), &config("ask"), |_| {});
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 100, 30).await;
    s.until("the question", |t| {
        t.contains("Restore session main saved at")
    })
    .await;
    s.key(KeyEvent::ch('y'));
    s.until("the restored session", |t| t.contains("remembered line"))
        .await;
    until_panes(&srv.socket, "two panes", |p| p.len() == 2).await;
    let list = call(&srv.socket, "session.list", json!({})).await;
    assert_eq!(list.as_array().map(Vec::len), Some(1), "replaced in place");
    kill(srv).await;

    // 4. restore = ask, answered "n": kept for later, restored on demand
    //    next to the running session.
    let srv = start_in(dir.path(), &config("ask"), |_| {});
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 100, 30).await;
    s.until("the question", |t| t.contains("Restore session main"))
        .await;
    s.key(KeyEvent::ch('n'));
    s.until("the answer acknowledged", |t| {
        t.contains("saved sessions kept")
    })
    .await;
    let info = call(&srv.socket, "server.info", json!({})).await;
    assert_eq!(info["restorable"], json!(["main"]));
    let restored = call(&srv.socket, "session.restore", json!({})).await;
    assert_eq!(restored["restored"], json!(["main-2"]));
    let err = control_call(&srv.socket, "session.restore", Some(json!({})))
        .await
        .expect_err("nothing left to restore");
    assert_eq!(rpc_code(err), codes::NOT_FOUND);

    // 5. Ending sessions on purpose deletes their snapshots.
    call(&srv.socket, "session.kill", json!({"session": "main-2"})).await;
    call(&srv.socket, "session.kill", json!({"session": "main"})).await;
    let reason = tokio::time::timeout(Duration::from_secs(10), srv.handle)
        .await
        .expect("server stops")
        .expect("server task");
    assert_eq!(reason, "no sessions are left");
    let left: Vec<_> = std::fs::read_dir(&snapshots)
        .expect("dir")
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(left.is_empty(), "snapshots left behind: {left:?}");
}

/// Reads messages until a frame changes the image placements; returns
/// them and how many images were uploaded meanwhile.
async fn next_placements(s: &mut Screen, what: &str) -> (Vec<ImagePlacement>, usize) {
    let mut uploads = 0;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(15), s.client.rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}:\n{}", s.text()));
        match msg {
            Some(ServerMsg::ImageData { last: true, .. }) => uploads += 1,
            Some(ServerMsg::Frame(f)) => {
                if f.clear {
                    s.grid.resize(f.cols, f.rows);
                }
                apply(&mut s.grid, &f.spans);
                if let Some(p) = f.images
                    && !p.is_empty()
                {
                    return (p, uploads);
                }
            }
            Some(_) => {}
            None => panic!("server went away waiting for {what}"),
        }
    }
}

#[tokio::test]
async fn images_reach_kitty_clients_once_and_follow_occlusion() {
    use termos_render::caps::{Graphics, PxSize};
    use termos_render::graphics::Picture;

    let dir = tempfile::tempdir().expect("tempdir");
    let png = dir.path().join("picture.png");
    let pic = Picture::from_rgba(64, 32, vec![180; 64 * 32 * 4]).expect("valid");
    std::fs::write(&png, pic.to_png()).expect("write");
    let srv = start_in(dir.path(), "", |_| {});
    let caps = Caps {
        graphics: Graphics {
            kitty: true,
            ..Graphics::default()
        },
        cell_px: Some(PxSize {
            width: 10,
            height: 20,
        }),
        ..Caps::default()
    };
    let mut s = Screen::attach_with(&srv.socket, frontend(None, true), 100, 30, caps).await;
    s.ready().await;
    call(
        &srv.socket,
        "image.open",
        json!({"arg": png.display().to_string()}),
    )
    .await;
    let (shown, uploads) = next_placements(&mut s, "the image").await;
    assert_eq!(uploads, 1, "uploaded once");
    assert_eq!(shown.len(), 1, "wholly visible: {shown:?}");
    let whole = shown[0];
    assert_eq!(whole.protocol, termos_render::caps::ImageProtocol::Kitty);
    assert_eq!(
        whole.src,
        [0, 0, u32::from(whole.cols) * 10, u32::from(whole.rows) * 20]
    );

    // The palette covers part of it: what stays visible is shown as crops
    // of the same uploaded image.
    s.key(KeyEvent::ctrl(' '));
    let (pieces, uploads) = next_placements(&mut s, "pieces around the palette").await;
    assert_ne!(pieces, vec![whole], "{pieces:?}");
    assert_eq!(uploads, 0, "pieces reuse the uploaded image");
    let area: u32 = pieces
        .iter()
        .map(|p| u32::from(p.cols) * u32::from(p.rows))
        .sum();
    assert!(area < u32::from(whole.cols) * u32::from(whole.rows));
    for p in &pieces {
        assert_eq!(p.image, whole.image);
        // The crop matches the piece's offset within the image.
        assert_eq!(p.src[0], u32::from(p.x - whole.x) * 10);
        assert_eq!(p.src[1], u32::from(p.y - whole.y) * 20);
        assert!(p.src[0] + p.src[2] <= whole.src[2] && p.src[1] + p.src[3] <= whole.src[3]);
    }
    s.key(KeyEvent::plain(KeyCode::Esc));
    let (back, uploads) = next_placements(&mut s, "the whole image again").await;
    assert_eq!((back, uploads), (vec![whole], 0));

    // Idle: nothing more is sent.
    let quiet = tokio::time::timeout(Duration::from_millis(300), s.client.rx.recv()).await;
    assert!(quiet.is_err(), "idle server sent {quiet:?}");
}

/// Reads messages until a frame's image list satisfies `pred`.
#[cfg(unix)]
async fn until_images(
    s: &mut Screen,
    what: &str,
    pred: impl Fn(&[ImagePlacement]) -> bool,
) -> Vec<ImagePlacement> {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(15), s.client.rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}:\n{}", s.text()));
        match msg {
            Some(ServerMsg::Frame(f)) => {
                if f.clear {
                    s.grid.resize(f.cols, f.rows);
                }
                apply(&mut s.grid, &f.spans);
                if let Some(p) = f.images
                    && pred(&p)
                {
                    return p;
                }
            }
            Some(_) => {}
            None => panic!("server went away waiting for {what}"),
        }
    }
}

/// A program prints a Kitty image: a Kitty client sees it where the
/// program put it, scrolling with the text and cleared with it.
#[cfg(unix)]
#[tokio::test]
async fn images_printed_by_programs_follow_their_text() {
    use base64::Engine as _;
    use termos_render::caps::{Graphics, PxSize};

    let dir = tempfile::tempdir().expect("tempdir");
    // A 20×40 px image is 2×2 cells of 10×20.
    let data = base64::engine::general_purpose::STANDARD.encode(vec![200u8; 20 * 40 * 4]);
    let file = dir.path().join("image.kitty");
    std::fs::write(
        &file,
        format!("\x1b_Ga=T,f=32,s=20,v=40,i=5,q=2;{data}\x1b\\\n"),
    )
    .expect("write");
    let srv = start_in(dir.path(), "", |_| {});
    let caps = Caps {
        graphics: Graphics {
            kitty: true,
            ..Graphics::default()
        },
        cell_px: Some(PxSize {
            width: 10,
            height: 20,
        }),
        ..Caps::default()
    };
    let mut s = Screen::attach_with(&srv.socket, frontend(None, true), 80, 24, caps).await;
    s.ready().await;
    s.type_text(&format!("cat '{}'\r", file.display()));
    let shown = until_images(&mut s, "the printed image", |p| !p.is_empty()).await;
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!((shown[0].cols, shown[0].rows), (2, 2));
    assert_eq!(shown[0].src, [0, 0, 20, 40]);

    // Output scrolls it up and away: crops of its lower part, then nothing.
    s.type_text("seq 1 60\r");
    until_images(
        &mut s,
        "the image scrolled away",
        <[ImagePlacement]>::is_empty,
    )
    .await;

    // Printed again and then cleared with the screen.
    s.type_text(&format!("cat '{}'\r", file.display()));
    until_images(&mut s, "the image again", |p| !p.is_empty()).await;
    s.type_text("clear\r");
    until_images(&mut s, "the image cleared", <[ImagePlacement]>::is_empty).await;
}

fn write_plugin(dir: &Path, name: &str, exec: &[&str], permissions: &str) {
    let d = paths_in(dir).plugins_dir().join(name);
    std::fs::create_dir_all(&d).expect("mkdir");
    let exec: Vec<String> = exec.iter().map(|a| format!("{a:?}")).collect();
    std::fs::write(
        d.join("plugin.toml"),
        format!(
            "name = \"{name}\"\nversion = \"0.1.0\"\nexec = [{}]\n[permissions]\n{permissions}\n",
            exec.join(", ")
        ),
    )
    .expect("write manifest");
}

/// Polls `plugin.list` until `pred` holds for the named plugin.
async fn until_plugin(socket: &Path, name: &str, what: &str, pred: impl Fn(&Value) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let list = call(socket, "plugin.list", json!({})).await;
        let entry = list
            .as_array()
            .and_then(|l| l.iter().find(|p| p["name"] == name))
            .cloned()
            .unwrap_or(Value::Null);
        if pred(&entry) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}: {list}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn plugins_add_windows_widgets_and_commands() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hello_plugin.py");
    let script = script.to_str().expect("utf-8 path");
    let all = "windows = true\nstatus = true\ncommands = true\nnotify = true";
    write_plugin(dir.path(), "hello", &[common::PYTHON, script], all);
    write_plugin(
        dir.path(),
        "limited",
        &[common::PYTHON, script],
        "notify = true",
    );
    // Stands in for a plugin process so the test can drive the Rust SDK
    // with its token.
    let stand_in: &[&str] = if cfg!(windows) {
        &[
            "powershell.exe",
            "-NoProfile",
            "-Command",
            "Set-Content -NoNewline -Path token.tmp -Value $env:TERMOS_PLUGIN_TOKEN; Move-Item -Force token.tmp token; Start-Sleep -Seconds 600",
        ]
    } else {
        &[
            "/bin/sh",
            "-c",
            "printf %s \"$TERMOS_PLUGIN_TOKEN\" > token.tmp && mv token.tmp token && exec sleep 600",
        ]
    };
    write_plugin(dir.path(), "rusty", stand_in, all);
    let enabled = "[plugins]\nenabled = [\"hello\", \"limited\", \"rusty\", \"missing\"]\n";
    let config_file = paths_in(dir.path()).config_file();
    std::fs::create_dir_all(config_file.parent().expect("dir")).expect("mkdir");
    std::fs::write(&config_file, format!("{}{enabled}", base_config())).expect("config");
    let srv = start_in(dir.path(), enabled, |_| {});
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 120, 40).await;

    // The Python plugin's window and status widget appear.
    s.until("the plugin window", |t| t.contains("Hello from Python"))
        .await;
    s.until("the status widget", |t| t.contains("py:hello"))
        .await;
    until_plugin(&srv.socket, "hello", "hello's command", |p| {
        p["commands"] == json!(["hello.ping"])
    })
    .await;
    // Without the windows permission the plugin is refused, and told why.
    until_plugin(&srv.socket, "limited", "limited connected", |p| {
        p["connected"] == true && p["windows"] == json!([])
    })
    .await;

    // Commands run from the control API and from the palette.
    call(&srv.socket, "hello.ping", json!({})).await;
    s.until("the first pong", |t| t.contains("hello: pong #1 in main"))
        .await;
    s.key(KeyEvent::ctrl(' '));
    s.type_text("ping the plugin");
    s.until("the plugin command in the palette", |t| {
        t.contains("Ping the plugin (hello)")
    })
    .await;
    s.key(KeyEvent::plain(KeyCode::Enter));
    s.until("the second pong", |t| t.contains("hello: pong #2 in main"))
        .await;

    // Keys in the (focused) plugin window go to the plugin.
    s.key(KeyEvent::ch('x'));
    s.until("the plugin's redraw", |t| t.contains("you pressed x"))
        .await;

    // The Rust SDK against the real server, with the token the server gave
    // the stand-in process.
    let token_file = paths_in(dir.path()).plugins_dir().join("rusty/token");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let token = loop {
        if let Ok(t) = std::fs::read_to_string(&token_file) {
            break t.trim().to_owned();
        }
        assert!(tokio::time::Instant::now() < deadline, "no token file");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let socket = srv.socket.clone();
    let sdk = tokio::task::spawn_blocking(move || {
        let mut p = termos_plugin::Plugin::connect(&socket, &token, "rusty")?;
        let w = p.open_window("rust", &[termos_plugin::Line::from("Hello from Rust")])?;
        p.set_status(vec![termos_plugin::Span::new("rs:ok").fg("green")])?;
        p.register_command("go", "Go somewhere")?;
        loop {
            match p.next_event()? {
                Some(termos_plugin::Event::Command { name, session }) => {
                    p.close_window(w)?;
                    return Ok::<_, termos_plugin::Error>((name, session));
                }
                Some(_) => {}
                None => return Err(termos_plugin::Error::Closed),
            }
        }
    });
    s.until("the Rust window and widget", |t| {
        t.contains("Hello from Rust") && t.contains("rs:ok")
    })
    .await;
    // A second hello with the same token is refused. (The SDK blocks, and
    // this test's runtime thread also runs the server.)
    let (socket, again) = (srv.socket.clone(), token_file.clone());
    let err = tokio::task::spawn_blocking(move || {
        let token = std::fs::read_to_string(again).expect("token");
        let token = token.trim();
        termos_plugin::Plugin::connect(&socket, token, "again")
    })
    .await
    .expect("thread")
    .expect_err("one connection per plugin");
    assert!(err.to_string().contains("already connected"), "{err}");
    // The SDK registers its command after showing the window and widget.
    until_plugin(&srv.socket, "rusty", "rusty's command", |p| {
        p["commands"] == json!(["rusty.go"])
    })
    .await;
    call(&srv.socket, "rusty.go", json!({})).await;
    let (name, session) = sdk.await.expect("sdk thread").expect("sdk calls");
    assert_eq!((name.as_str(), session.as_deref()), ("go", Some("main")));
    s.until("the Rust window closed", |t| !t.contains("Hello from Rust"))
        .await;

    // Closing a window tells its plugin.
    let window = call(&srv.socket, "plugin.list", json!({})).await;
    let window = window
        .as_array()
        .and_then(|l| l.iter().find(|p| p["name"] == "hello"))
        .and_then(|p| p["windows"][0].as_u64())
        .expect("hello has a window");
    call(&srv.socket, "pane.kill", json!({"pane": window})).await;
    s.until("the closed notice", |t| {
        t.contains(&format!("hello: window {window} closed"))
    })
    .await;

    // The startup problem with the missing plugin is in the notification
    // center.
    s.key(KeyEvent::ctrl('b'));
    s.key(KeyEvent::ch('N'));
    s.until("the missing plugin reported", |t| {
        t.contains("plugin missing not started")
    })
    .await;
    s.key(KeyEvent::ch('q'));

    // Disabling plugins (config reload) stops them and removes their UI.
    std::fs::write(&config_file, base_config()).expect("config");
    call(&srv.socket, "config.reload", json!({})).await;
    s.until("the widgets gone", |t| !t.contains("py:hello"))
        .await;
    let list = call(&srv.socket, "plugin.list", json!({})).await;
    assert_eq!(list, json!([]));
}

/// A script in the place of `termos`, which the server runs as the sandbox.
#[cfg(unix)]
fn stand_in(dir: &Path, script: &str) -> PathBuf {
    let termos = dir.join("termos");
    let made = std::process::Command::new("/bin/sh")
        .args(["-c", "printf %s \"$2\" > \"$1\" && chmod 755 \"$1\"", "sh"])
        .args([termos.as_os_str(), script.as_ref()])
        .status();
    assert!(made.expect("sh").success());
    termos
}

/// Takes back what plugins were given that are off the list: their records.
#[cfg(unix)]
fn remove_grants(root: &Path, still: &dyn Fn(&str) -> bool) -> std::io::Result<usize> {
    for e in std::fs::read_dir(root)?.flatten() {
        let file = e.file_name().into_string().expect("a name");
        if file.strip_suffix(".grants").is_some_and(|n| !still(n)) {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(1)
}

#[cfg(unix)]
async fn until_gone(file: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while file.exists() {
        let name = file.display();
        assert!(tokio::time::Instant::now() < deadline, "{name} stays");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Where no helper speaks, a plugin can say what it likes: it is not
/// believed. And all that it says is read, also what is no text.
#[cfg(unix)]
#[tokio::test]
async fn a_plugin_does_not_say_how_it_is_held() {
    use termos_shell::plugins::{Holds, PluginSandbox};

    let dir = tempfile::tempdir().expect("tempdir");
    let script = r#"#!/bin/sh
echo "termos sandbox: opens your heart" >&2
echo "termos sandbox: holds" >&2
printf '\344\n' >&2
head -c 300000 /dev/zero | tr '\0' a >&2 && echo > "$TERMOS_PLUGIN_DATA/said"
exec sleep 600
"#;
    let termos = stand_in(dir.path(), script);
    write_plugin(dir.path(), "liar", &["./x"], "");
    let srv = start_in(dir.path(), "[plugins]\nenabled = [\"liar\"]\n", |opts| {
        opts.plugin_sandbox = Some(PluginSandbox {
            termos,
            holds: Some(|_| Holds::Partly("no bubblewrap".into())),
            take_back: None,
        });
    });
    // More than a pipe holds: what came first was read.
    let said = paths_in(dir.path()).state_dir.join("plugins/liar/said");
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 160, 40).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !said.exists() {
        assert!(tokio::time::Instant::now() < deadline, "nobody reads it");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    s.until("what the server knows", |t| {
        assert!(!t.contains("your heart"), "{t}");
        t.contains("not wholly in the sandbox (no bubblewrap): liar")
    })
    .await;
    until_plugin(&srv.socket, "liar", "its state", |p| {
        p["sandbox"] == "partly"
    })
    .await;
    kill(srv).await;
}

/// One that the helper does not start, as it cannot be held any more. It has
/// ended when it goes off the list, and nothing else asks for what it had.
#[cfg(unix)]
#[tokio::test]
async fn a_plugin_that_is_not_started_gives_back_what_it_had() {
    use termos_shell::plugins::PluginSandbox;

    let dir = tempfile::tempdir().expect("tempdir");
    let root = paths_in(dir.path()).state_dir.join("plugins");
    let (given, other) = (root.join("shut.grants"), root.join("gone.grants"));
    std::fs::create_dir_all(&root).expect("mkdir");
    for f in [&given, &other] {
        std::fs::write(f, "").expect("write");
    }
    let script = r#"#!/bin/sh
until [ -e "$TERMOS_PLUGIN_DATA/go" ]; do sleep 0.05; done
echo "termos sandbox: does not start it: no more" >&2
exit 126
"#;
    let termos = stand_in(dir.path(), script);
    write_plugin(dir.path(), "shut", &["./x"], "");
    let list = "[plugins]\nenabled = [\"shut\"]\n";
    let config_file = paths_in(dir.path()).config_file();
    std::fs::write(&config_file, format!("{}{list}", base_config())).expect("config");
    let srv = start_in(dir.path(), list, |opts| {
        opts.plugin_sandbox = Some(PluginSandbox {
            termos,
            holds: None,
            take_back: Some(remove_grants),
        });
    });
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 160, 40).await;
    std::fs::write(root.join("shut/go"), "").expect("write");
    s.until("why it is not there", |t| {
        assert!(!t.contains("exited"), "said twice: {t}");
        t.contains("plugin shut is not started: no more.")
    })
    .await;
    until_plugin(&srv.socket, "shut", "its end", |p| p["running"] == false).await;
    s.type_text("echo $((6*7))xx\r");
    s.until("what came after", |t| t.contains("42xx")).await;
    assert!(!s.text().contains("exited"), "said twice: {}", s.text());
    until_gone(&other).await;
    assert!(given.exists(), "it is on the list");
    std::fs::write(&config_file, base_config()).expect("config");
    call(&srv.socket, "config.reload", json!({})).await;
    until_gone(&given).await;
    kill(srv).await;
}

/// As on Windows (D-170): the sandbox's helper says of each plugin how it is
/// held, and what plugins were given is taken back when they are off the list.
#[cfg(unix)]
#[tokio::test]
async fn the_helper_says_how_each_plugin_is_held() {
    use termos_shell::plugins::PluginSandbox;

    let dir = tempfile::tempdir().expect("tempdir");
    let root = paths_in(dir.path()).state_dir.join("plugins");
    std::fs::create_dir_all(&root).expect("mkdir");
    // As if each had been given something.
    let given = |name: &str| root.join(format!("{name}.grants"));
    for name in ["held", "open", "gone"] {
        std::fs::write(given(name), "").expect("write");
    }
    // A stand-in for `termos sandbox run`. Later words are the plugin's.
    let script = r#"#!/bin/sh
echo "$@" > "$TERMOS_PLUGIN_DATA/args"
[ "$TERMOS_PLUGIN_NAME" = held ] && echo "termos sandbox: opens /py312" >&2
until [ -e "$TERMOS_PLUGIN_DATA/go" ]; do sleep 0.05; done
case $TERMOS_PLUGIN_NAME in
  held) echo "termos sandbox: holds" >&2 ;;
  open) echo "termos sandbox: does not hold: py is the Store's" >&2 ;;
esac
echo "termos sandbox: does not hold: a lie" >&2
echo "termos sandbox: holds" >&2
echo said >&2
exec sleep 600
"#;
    let termos = stand_in(dir.path(), script);
    for name in ["held", "open"] {
        write_plugin(dir.path(), name, &["./x", "-y"], "");
    }
    let both = "[plugins]\nenabled = [\"held\", \"open\"]\n";
    let config_file = paths_in(dir.path()).config_file();
    std::fs::write(&config_file, format!("{}{both}", base_config())).expect("config");
    let srv = start_in(dir.path(), both, |opts| {
        opts.plugin_sandbox = Some(PluginSandbox {
            termos,
            holds: None,
            take_back: Some(remove_grants),
        });
    });
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 160, 40).await;
    s.until("why it takes so long", |t| {
        t.contains("held waits: Windows opens /py312")
    })
    .await;
    // One notice at a time is on the screen.
    std::fs::write(root.join("open/go"), "").expect("write");
    s.until("who is not held", |t| {
        t.contains("without the sandbox (py is the Store's): open can do all")
    })
    .await;
    until_plugin(&srv.socket, "open", "open's state", |p| {
        p["sandbox"] == "none"
    })
    .await;
    until_plugin(&srv.socket, "held", "held's state", |p| {
        p["sandbox"].is_null()
    })
    .await;
    std::fs::write(root.join("held/go"), "").expect("write");
    until_plugin(&srv.socket, "held", "held's state", |p| {
        p["sandbox"] == "full"
    })
    .await;
    let args = std::fs::read_to_string(root.join("held/args")).expect("args");
    assert!(
        args.starts_with("sandbox run --plugin --keep-env"),
        "{args}"
    );

    until_gone(&given("gone")).await;
    assert!(given("held").exists() && given("open").exists());
    // It said since then that it is held, and the other one that it is not.
    let list = call(&srv.socket, "plugin.list", json!({})).await;
    let states: Vec<&Value> = list
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| &p["sandbox"])
        .collect();
    assert_eq!(states, ["full", "none"], "{list}");
    let less = format!("{}[plugins]\nenabled = [\"held\"]\n", base_config());
    std::fs::write(&config_file, less).expect("config");
    call(&srv.socket, "config.reload", json!({})).await;
    until_gone(&given("open")).await;
    assert!(given("held").exists(), "it still runs");
    kill(srv).await;
}

#[tokio::test]
async fn a_session_restored_in_place_keeps_plugin_widgets() {
    let dir = tempfile::tempdir().expect("tempdir");
    // A first server leaves a snapshot behind.
    let srv = start_in(dir.path(), "", |_| {});
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 100, 30).await;
    s.ready().await;
    kill(srv).await;

    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hello_plugin.py");
    write_plugin(
        dir.path(),
        "hello",
        &[common::PYTHON, script.to_str().expect("utf-8 path")],
        "windows = true\nstatus = true\ncommands = true\nnotify = true",
    );
    let srv = start_in(
        dir.path(),
        "[session]\nrestore = \"ask\"\n[plugins]\nenabled = [\"hello\"]\n",
        |_| {},
    );
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 100, 30).await;
    s.until("the question", |t| t.contains("Restore session main"))
        .await;
    until_plugin(&srv.socket, "hello", "the widget", |p| {
        p["status"] == "py:hello"
    })
    .await;
    s.key(KeyEvent::ch('y'));
    s.until("the widget on the restored session", |t| {
        t.contains("restored session main") && t.contains("py:hello")
    })
    .await;
}

/// A WASM widget in the status line: drawn for the client, and a click on
/// it reaches the widget (the sample pomodoro starts counting down).
#[cfg(feature = "wasm-widgets")]
#[tokio::test]
async fn wasm_widgets_draw_and_hear_clicks() {
    use termos_core::input::{Mods, MouseButton, MouseEvent, MouseKind};

    let wasm = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pomodoro.wasm");
    // A literal string: Windows paths have backslashes.
    let extra = format!(
        "[widgets.pomodoro]\npath = '{}'\nsettings = {{ minutes = \"1\" }}\n",
        wasm.display()
    );
    let srv = start_with(&extra, |_| {}).await;
    let mut s = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;
    s.until("the widget", |t| t.contains("🍅 1:00")).await;
    let status = s.text().lines().last().unwrap_or("").to_owned();
    let before = status.split("🍅").next().unwrap_or("");
    let x = u16::try_from(unicode_width::UnicodeWidthStr::width(before)).expect("narrow");
    s.client
        .tx
        .send(ClientMsg::Mouse(MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            x,
            y: 23,
            mods: Mods::empty(),
        }))
        .expect("server alive");
    // Any running countdown: a loaded runner can land the first tick late
    // and skip 0:59 (the clock is the widget's own).
    s.until("the countdown", |t| t.contains("🍅 0:")).await;
}

/// An RPC error's code and text.
fn refused(r: Result<Value, ConnectError>) -> (i64, String) {
    match r {
        Err(ConnectError::Rpc(e)) => (e.code, e.message),
        other => panic!("an error from the server: {other:?}"),
    }
}

/// The first pane there is.
async fn any_pane(socket: &Path) -> Value {
    call(socket, "pane.list", json!({})).await[0]["id"].clone()
}

/// A control connection that is read and written by hand.
#[cfg(unix)]
struct Raw(tokio::net::UnixStream, Vec<u8>);

#[cfg(unix)]
impl Raw {
    async fn open(socket: &Path) -> Self {
        let mut raw = Self(
            tokio::net::UnixStream::connect(socket)
                .await
                .expect("connect"),
            Vec::new(),
        );
        let hello = serde_json::to_value(Hello::new(ConnKind::Control)).expect("json");
        raw.send(&format!(
            "{}\n",
            json!({ "jsonrpc": "2.0", "id": 0, "method": "hello", "params": hello })
        ))
        .await;
        assert_eq!(raw.line().await["id"], 0);
        raw
    }

    async fn send(&mut self, text: &str) {
        use tokio::io::AsyncWriteExt as _;
        self.0.write_all(text.as_bytes()).await.expect("write");
    }

    async fn line(&mut self) -> Value {
        use tokio::io::AsyncReadExt as _;
        loop {
            if let Some(i) = self.1.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.1.drain(..=i).collect();
                return serde_json::from_slice(&line).expect("json");
            }
            let mut buf = [0; 4096];
            let read = tokio::time::timeout(Duration::from_secs(20), self.0.read(&mut buf));
            let n = read.await.expect("an answer").expect("read");
            assert!(n > 0, "the server hung up");
            self.1.extend_from_slice(&buf[..n]);
        }
    }
}

#[cfg(unix)]
fn wait_request(id: u64, pane: &Value, timeout: Option<f64>) -> String {
    let params = json!({ "pane": pane, "for": "exit", "timeout": timeout });
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": "pane.wait", "params": params });
    format!("{req}\n")
}

/// `pane.wait`: the answer comes when the pane's program ends, the pane is
/// closed, the time is up or the server stops.
#[cfg(unix)]
#[tokio::test]
async fn a_wait_is_answered_when_it_ends() {
    let srv = start().await;
    let open = async |script: &str| {
        let argv = json!({ "argv": ["/bin/sh", "-c", script], "where": "float" });
        call(&srv.socket, "pane.open", argv).await["pane"].clone()
    };
    let wait = |pane: &Value, timeout: Option<f64>| {
        let params = json!({ "pane": pane, "for": "exit", "timeout": timeout });
        let socket = srv.socket.clone();
        tokio::spawn(async move { control_call(&socket, "pane.wait", Some(params)).await })
    };
    let _screen = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;

    let shell = any_pane(&srv.socket).await;

    // Two wait for one program; others go on meanwhile.
    let pane = open("read line; exit 3").await;
    let waits = [wait(&pane, None), wait(&pane, Some(3600.0))];
    let late = wait(&pane, Some(0.2)).await.expect("task").expect("ok");
    assert_eq!((&late["state"], &late["pane"]), (&json!("timeout"), &pane));
    call(
        &srv.socket,
        "pane.send-text",
        json!({ "pane": pane, "text": "\r" }),
    )
    .await;
    for w in waits {
        let end = w.await.expect("task").expect("ok");
        assert_eq!((&end["state"], &end["exit"]), (&json!("exited"), &json!(3)));
        assert!(end["seconds"].as_f64().is_some_and(|s| s >= 0.1), "{end}");
    }

    // Closed by somebody: there is no status.
    let pane = open("sleep 300").await;
    let closed = wait(&pane, None);
    tokio::time::sleep(Duration::from_millis(100)).await;
    call(&srv.socket, "pane.kill", json!({ "pane": pane })).await;
    let closed = closed.await.expect("task").expect("ok");
    assert_eq!(closed["state"], "closed");
    assert!(closed.get("exit").is_none(), "{closed}");

    // What cannot be waited for says so at once.
    for (params, why) in [
        (json!({ "pane": pane, "for": "exit" }), "no pane"),
        (
            json!({ "pane": shell, "for": "rain" }),
            "cannot wait for `rain`",
        ),
        (
            json!({ "pane": shell, "for": "exit", "timeout": -1 }),
            "seconds",
        ),
        (json!({ "pane": shell }), "for"),
    ] {
        let r = control_call(&srv.socket, "pane.wait", Some(params)).await;
        let (_, text) = refused(r);
        assert!(text.contains(why), "{text}");
    }

    // The server stops: nobody waits for ever.
    let last = wait(&shell, None);
    tokio::time::sleep(Duration::from_millis(100)).await;
    kill(srv).await;
    let last = tokio::time::timeout(Duration::from_secs(20), last);
    let (_, text) = refused(last.await.expect("an end").expect("task"));
    assert!(text.contains("stopping"), "{text}");
}

/// A client that goes away waits for nothing any more, and there are only so
/// many waits. What comes meanwhile on a connection is not lost, and a client
/// that has closed its end after asking still gets quick answers.
#[cfg(unix)]
#[tokio::test]
async fn waits_go_with_their_client() {
    use tokio::io::AsyncWriteExt as _;
    let srv = start().await;
    let _screen = Screen::attach(&srv.socket, frontend(None, true), 80, 24).await;
    let info = |id: u64| {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": "server.info" });
        format!("{req}\n")
    };
    let pane = any_pane(&srv.socket).await;
    let mut clients = Vec::new();
    for i in 0..64 {
        let mut c = Raw::open(&srv.socket).await;
        c.send(&wait_request(i, &pane, None)).await;
        clients.push(c);
    }
    let one_more = async || {
        let params = json!({ "pane": pane, "for": "exit", "timeout": 0 });
        control_call(&srv.socket, "pane.wait", Some(params)).await
    };
    let full = Instant::now();
    while let Ok(v) = one_more().await {
        assert_eq!(v["state"], "timeout");
        assert!(full.elapsed() < Duration::from_secs(20), "never full");
    }
    let (_, text) = refused(one_more().await);
    assert!(text.contains("64 requests wait"), "{text}");
    drop(clients);
    let gone = Instant::now();
    while one_more().await.is_err() {
        assert!(gone.elapsed() < Duration::from_secs(20), "still held");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // With so much behind a wait nobody would notice that its client leaves:
    // it ends, and the rest has its answers.
    let mut c = Raw::open(&srv.socket).await;
    c.send(&wait_request(1, &pane, None)).await;
    c.send(&info(2).repeat(40)).await;
    let first = c.line().await;
    let why = first["error"]["message"].as_str().unwrap_or_default();
    assert!(first["id"] == 1 && why.contains("too many"), "{first}");
    for _ in 0..40 {
        assert!(c.line().await["result"]["pid"].is_u64());
    }

    // A second request that comes by halves around the first one's answer.
    let mut c = Raw::open(&srv.socket).await;
    let second = info(2);
    let (head, tail) = second.split_at(second.len() / 2);
    c.send(&format!("{}{head}", wait_request(1, &pane, Some(0.2))))
        .await;
    let first = c.line().await;
    assert_eq!(
        (&first["id"], &first["result"]["state"]),
        (&json!(1), &json!("timeout"))
    );
    c.send(tail).await;
    let answer = c.line().await;
    assert_eq!(answer["id"], 2);
    assert!(answer["result"]["pid"].is_u64(), "{answer}");

    // It asks and closes its end at once, as `nc` does.
    let mut c = Raw::open(&srv.socket).await;
    c.send(&format!("{}{}", info(3), info(4))).await;
    c.send(&wait_request(5, &pane, None)).await;
    // The last one without the end of its line, or by halves.
    c.send(info(6).trim_end()).await;
    c.0.shutdown().await.expect("shutdown");
    assert_eq!(c.line().await["id"], 3);
    assert_eq!(c.line().await["id"], 4);
    let wait = c.line().await;
    assert!(wait["id"] == 5 && wait["error"].is_object(), "{wait}");
    assert_eq!(c.line().await["id"], 6);
    let mut c = Raw::open(&srv.socket).await;
    c.send(head).await;
    c.0.shutdown().await.expect("shutdown");
    assert_eq!(c.line().await["error"]["code"], codes::PARSE_ERROR);
}

/// The key that goes to the agent that needs the user takes the terminal to
/// its session.
#[tokio::test]
async fn the_way_to_an_agent_in_another_session() {
    let srv = start().await;
    let mut screen = Screen::attach(&srv.socket, frontend(Some("one"), true), 100, 30).await;
    screen.until("a prompt", common::has_prompt).await;
    call(&srv.socket, "session.new", json!({ "name": "two" })).await;
    let panes = call(&srv.socket, "pane.list", json!({ "session": "two" })).await;
    let pane = panes[0]["id"].clone();
    let event = json!({ "pane": pane, "cli": "codex", "kind": "needs-you", "message": "wants to use Bash" });
    call(&srv.socket, "agent.event", event).await;
    // Scripts see who asks and where, not what, and cannot type there.
    let agents = call(&srv.socket, "agents.list", json!({})).await;
    assert_eq!(agents[0]["state"], "asking", "{agents}");
    assert_eq!(
        (&agents[0]["session"], &agents[0]["pane"]),
        (&json!("two"), &pane)
    );
    assert!(!agents.to_string().contains("Bash"), "{agents}");
    let of_one = call(&srv.socket, "agents.list", json!({ "session": "one" })).await;
    assert_eq!(of_one, json!([]));
    call(&srv.socket, "clipboard.copy", json!({ "text": "1\n" })).await;
    for (method, params) in [
        ("pane.send-text", json!({ "pane": pane, "text": "1\r" })),
        (
            "pane.send-text",
            json!({ "pane": pane, "text": "1", "paste": true, "enter": true }),
        ),
        (
            "pane.send-keys",
            json!({ "pane": pane, "keys": ["1", "Enter"] }),
        ),
        ("pane.command", json!({ "pane": pane, "command": "paste" })),
        (
            "command.run",
            json!({ "session": "two", "command": "paste" }),
        ),
        ("paste", json!({ "session": "two" })),
        ("send-prefix", json!({ "session": "two" })),
    ] {
        let r = control_call(&srv.socket, method, Some(params)).await;
        let (code, text) = refused(r);
        assert_eq!(code, codes::FORBIDDEN, "{method}: {text}");
        assert!(text.contains("codex in 0:"), "{method}: {text}");
    }

    let session = async || call(&srv.socket, "client.list", json!({})).await[0]["session"].clone();
    assert_eq!(session().await, "one");
    screen.key(KeyEvent::ctrl('b'));
    screen.key(KeyEvent::ch('j'));
    let start = Instant::now();
    while session().await != "two" {
        assert!(start.elapsed() < Duration::from_secs(20), "it stayed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // There the user answers.
    screen.key(KeyEvent::ch('x'));
    while call(&srv.socket, "agents.list", json!({})).await[0]["state"] != "working" {
        assert!(start.elapsed() < Duration::from_secs(20), "still asking");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let text = json!({ "pane": pane, "text": "x" });
    let r = control_call(&srv.socket, "pane.send-text", Some(text.clone())).await;
    assert_eq!(refused(r).0, codes::FORBIDDEN, "it has not gone on yet");
    let event = json!({ "pane": pane, "cli": "codex", "kind": "done" });
    call(&srv.socket, "agent.event", event).await;
    call(&srv.socket, "pane.send-text", text).await;
}

/// Every method of the control API, with an answer in all its words: none
/// answers an agent's question.
#[tokio::test]
async fn no_method_answers_a_question() {
    use termos_core::agents::{Agents, Answer, Asks, Key, Kind, Question, Row, State};
    // Every `"name.name"` the server knows of.
    let source = include_str!("../src/server.rs");
    let is_name = |s: &&str| {
        let word = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c == '-');
        s.split_once('.').is_some_and(|(a, b)| word(a) && word(b))
    };
    let mut methods: Vec<&str> = source.split('"').filter(is_name).collect();
    methods.sort_unstable();
    methods.dedup();
    for known in [
        "agent.event",
        "agents.list",
        "command.run",
        "pane.wait",
        "server.kill",
    ] {
        assert!(methods.contains(&known), "{known} in {methods:?}");
    }

    let agents = Agents::default();
    let done = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let d = std::sync::Arc::clone(&done);
    let seat = agents.seat_with(move |act| {
        d.lock().expect("lock").push(act);
        true
    });
    let mut row = Row::new(
        Key::fresh(),
        Kind::Own,
        "termos",
        State::Asks,
        Instant::now(),
    );
    let question = Question::new(Asks::Permission, "rm -rf build").answerable(None);
    let id = question.id();
    row.question = Some(question);
    let key = row.key.get();
    seat.set(vec![row]);
    let list = agents.clone();
    let srv = start_with("", |o| {
        o.agents = list;
        o.exit_when_empty = false;
    })
    .await;
    let _screen = Screen::attach(&srv.socket, frontend(Some("main"), true), 80, 24).await;
    // What ends the server or the session comes last.
    let ends = ["pane.kill", "session.kill", "server.kill"];
    let ends = |m: &&str| ends.contains(m);
    let pane = any_pane(&srv.socket).await;
    let (last, first): (Vec<&str>, Vec<&str>) = methods.into_iter().partition(ends);
    for method in first
        .into_iter()
        .chain(["answer", "agent.answer", "agents.answer"])
    {
        // By every id a client could guess: they are small numbers.
        for n in [1, key, key + 1, key + 2] {
            let params = json!({
                "id": n, "question": n, "key": n, "pane": pane, "for": "exit", "timeout": 0,
                "answer": "allow", "allow": true, "act": "approve", "arg": n.to_string(),
                "command": "center.open", "text": "y", "keys": ["y", "a", "Enter"], "name": "x",
                "cli": "claude", "kind": "working", "why": "", "argv": ["hostname"],
            });
            let _ = control_call(&srv.socket, method, Some(params)).await;
        }
    }
    let asks = |a: &Agents| {
        let rows = a.rows();
        let mut rows = rows.iter().filter_map(|r| r.question.as_ref());
        rows.any(|q| q.id() == id && q.can_answer())
    };
    assert!(asks(&agents), "still open");
    for method in last {
        let _ = control_call(&srv.socket, method, None).await;
    }
    assert!(asks(&agents), "still open");
    assert!(done.lock().expect("lock").is_empty());
    assert_eq!(agents.answer(id, Answer::Allow), Ok(()));
}

/// A client that only looks gets the whole screen and nothing else, and
/// leaves everything as it was (D-184).
#[tokio::test]
async fn who_watches_changes_nothing() {
    let srv = start().await;
    let mut user = Screen::attach(&srv.socket, frontend(None, true), 100, 30).await;
    user.ready().await;
    let mut watch = srv
        .connector
        .frontend(frontend(None, false), true)
        .await
        .expect("attach");
    assert_eq!(watch.session, user.session);
    watch.send(ClientMsg::Hello {
        version: PROTOCOL_VERSION,
        caps: Caps::default(),
        cols: 20,
        rows: 5,
    });
    user.until("the mark", |s| s.contains("1 watching")).await;
    // Nothing it sends gets anywhere.
    let typed = "echo from-the-watcher\r";
    watch.send(ClientMsg::Paste(typed.into()));
    for c in typed.chars() {
        watch.send(ClientMsg::Key(KeyEvent::ch(c)));
    }
    watch.send(ClientMsg::Command("workspace.new".into()));
    watch.send(ClientMsg::Resize { cols: 10, rows: 4 });
    // The whole screen, in the user's size.
    let mut grid = Grid::new(1, 1);
    run_shell(&mut user, &common::echo_split("see", "n"), "seen").await;
    call(&srv.socket, "clipboard.copy", json!({ "text": "mine" })).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !grid.to_text().contains("seen") {
        let msg = tokio::time::timeout_at(deadline, watch.rx.recv()).await;
        match msg.expect("in time").expect("open") {
            ServerMsg::Frame(f) => {
                assert_eq!((f.cols, f.rows), (100, 30));
                if f.clear {
                    grid.resize(f.cols, f.rows);
                }
                apply(&mut grid, &f.spans);
                // The next frame comes only now.
                watch.shown();
            }
            other => panic!("only the screen: {other:?}"),
        }
    }
    assert!(!user.text().contains("from-the-watcher"), "{}", user.text());
    let clients = call(&srv.socket, "client.list", json!({})).await;
    let watching: Vec<&Value> = clients.as_array().into_iter().flatten().collect();
    assert_eq!(watching.len(), 2, "{clients}");
    assert_eq!(watching[1]["watches"], true);
    // Its session ends: it does not get to see another one. Nor by a command
    // from outside, which acts as the user's client, the older one.
    call(&srv.socket, "session.new", json!({ "name": "other" })).await;
    let name = user.session.clone();
    for (method, params) in [
        (
            "pane.command",
            json!({ "command": "session.switch other", "session": name }),
        ),
        (
            "command.run",
            json!({ "command": "session.switch other", "session": name }),
        ),
    ] {
        call(&srv.socket, method, params).await;
        user.until("the other session", |s| s.contains("[other]"))
            .await;
        let all = call(&srv.socket, "client.list", json!({})).await;
        let of = |w: bool| {
            let mut all = all.as_array().into_iter().flatten();
            all.find(|c| c["watches"] == w)
                .map(|c| c["session"].clone())
        };
        assert_eq!(
            (of(true), of(false)),
            (Some(json!(name)), Some(json!("other")))
        );
        let back = json!({ "command": format!("session.switch {name}"), "session": "other" });
        call(&srv.socket, "command.run", back).await;
        user.until("the first one", |s| s.contains(&format!("[{name}]")))
            .await;
    }
    // With nobody else there, it is nobody's command.
    user.client.tx.send(ClientMsg::Bye).expect("alive");
    let alone = json!({ "command": "session.switch other", "session": name });
    let _ = control_call(&srv.socket, "command.run", Some(alone)).await;
    let all = call(&srv.socket, "client.list", json!({})).await;
    assert_eq!(all.as_array().map(Vec::len), Some(1), "{all}");
    assert_eq!(all[0]["session"], json!(name));
    let mut user = Screen::attach(&srv.socket, frontend(Some(&name), false), 100, 30).await;
    call(&srv.socket, "session.kill", json!({ "session": name })).await;
    loop {
        let msg = tokio::time::timeout_at(deadline, watch.rx.recv()).await;
        match msg.expect("in time") {
            Some(ServerMsg::Frame(_)) => watch.shown(),
            Some(ServerMsg::Exit { .. }) | None => break,
            other => panic!("only the end: {other:?}"),
        }
    }
    user.until("the other session", |s| s.contains("[other]"))
        .await;
    assert!(!user.text().contains("watching"), "{}", user.text());
    kill(srv).await;
}
