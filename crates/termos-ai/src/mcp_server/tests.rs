// SPDX-License-Identifier: GPL-3.0-or-later
use std::cell::{Cell, RefCell};

use super::*;

/// Long enough for a slow machine; nothing waits for it to pass.
const T: Duration = Duration::from_secs(30);

/// TermOS, recorded: each call and a canned answer. What is waited for ends
/// when the test says so.
#[derive(Clone, Default)]
struct Fake {
    calls: Rc<RefCell<Vec<(String, Value)>>>,
    /// Panes whose wait has an answer.
    ends: Rc<RefCell<BTreeMap<u64, Value>>>,
    /// What `pane.read` gives.
    shows: Rc<RefCell<Vec<String>>>,
    changed: Rc<tokio::sync::Notify>,
    /// Waits that are held now.
    held: Rc<Cell<usize>>,
    /// `pane.list` hangs.
    stuck: Rc<Cell<bool>>,
}

/// Counts a wait for as long as somebody wants its answer.
struct Held(Rc<Cell<usize>>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl Fake {
    fn end(&self, pane: u64, how: Value) {
        self.ends.borrow_mut().insert(pane, how);
        self.changed.notify_waiters();
    }

    fn sent(&self, method: &str) -> Vec<Value> {
        let calls = self.calls.borrow();
        let of = calls.iter().filter(|(m, _)| m == method);
        of.map(|(_, p)| p.clone()).collect()
    }

    async fn wait(&self, params: &Value) -> Value {
        self.held.set(self.held.get() + 1);
        let _held = Held(self.held.clone());
        let pane = params["pane"].as_u64().expect("a pane");
        let limit = Duration::from_secs_f64(params["timeout"].as_f64().expect("a limit"));
        let end = async {
            loop {
                let changed = self.changed.notified();
                if let Some(end) = self.ends.borrow().get(&pane) {
                    return end.clone();
                }
                changed.await;
            }
        };
        let end = tokio::time::timeout(limit, end).await;
        end.unwrap_or_else(|_| json!({ "state": "timeout", "pane": pane, "seconds": 0.1 }))
    }
}

impl Control for Fake {
    fn call<'a>(&'a self, method: &'a str, params: Value, _limit: Duration) -> Answer<'a> {
        Box::pin(async move {
            let call = (method.to_owned(), params.clone());
            self.calls.borrow_mut().push(call);
            match method {
                "pane.list" => {
                    while self.stuck.get() {
                        self.changed.notified().await;
                    }
                    Ok(json!([
                        { "id": 1, "title": "zsh", "kind": "terminal" },
                        { "id": 2, "title": "claude", "kind": "terminal" },
                    ]))
                }
                "pane.read" => {
                    let shows = self.shows.borrow();
                    let lines = params["lines"]
                        .as_u64()
                        .and_then(|l| usize::try_from(l).ok());
                    let skip = shows.len().saturating_sub(lines.expect("how many"));
                    Ok(json!({ "lines": shows[skip..] }))
                }
                "pane.open" => {
                    let pane = 6 + self.sent("pane.open").len();
                    let mut opened = json!({ "pane": pane });
                    if params.get("log").is_some() {
                        opened["run"] = json!(format!("run{pane}"));
                    }
                    Ok(opened)
                }
                "pane.wait" => Ok(self.wait(&params).await),
                "pane.send-text" if params["pane"] == 99 => Err("no pane %99".into()),
                "pane.send-text" => Ok(json!({ "ok": true, "block": 12 })),
                _ => Ok(json!({})),
            }
        })
    }
}

/// An MCP client, line by line.
struct Client {
    server: Server,
    fake: Fake,
    journal: Arc<Journal>,
    rt: tokio::runtime::Runtime,
    /// What came and was not asked for yet.
    came: Vec<Value>,
}

fn client_with(dir: &Path, config: &AgentsConfig) -> Client {
    let fake = Fake::default();
    *fake.shows.borrow_mut() = [
        "$ cargo build",
        "export OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwx",
        "ok",
    ]
    .map(str::to_owned)
    .into();
    let journal = Arc::new(Journal::new(dir, 7));
    let context = Context {
        pane: Some(2),
        session: Some("$1".into()),
        cwd: dir.to_owned(),
    };
    let control = Box::new(fake.clone());
    let server = Server::new(control, context, config, Some(dir), Some(journal.clone()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    Client {
        server,
        fake,
        journal,
        rt,
        came: Vec::new(),
    }
}

fn client(dir: &Path) -> Client {
    client_with(dir, &AgentsConfig::default())
}

fn denying(deny: &[&str]) -> AgentsConfig {
    let mut config = AgentsConfig::default();
    config.termos_mcp.deny = deny.iter().map(|d| (*d).to_owned()).collect();
    config
}

/// A request of the older versions.
fn request(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "method": method, "params": params })
}

fn tool(id: impl Into<Value>, name: &str, args: Value) -> Value {
    request(id, "tools/call", json!({ "name": name, "arguments": args }))
}

/// The same request in the newer version, from a client with these
/// extensions.
fn stateless(mut request: Value, extensions: Value) -> Value {
    if request["params"].is_null() {
        request["params"] = json!({});
    }
    request["params"]["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "codex-mcp-client", "version": "1" },
        "io.modelcontextprotocol/clientCapabilities": { "extensions": extensions },
    });
    request
}

fn with_tasks(request: Value) -> Value {
    stateless(request, json!({ "io.modelcontextprotocol/tasks": {} }))
}

fn text_of(result: &Value) -> (String, bool) {
    let text = result["content"][0]["text"].as_str().expect("text");
    (
        text.to_owned(),
        result["isError"].as_bool().expect("isError"),
    )
}

impl Client {
    fn send(&mut self, msg: &Value) {
        self.line(&msg.to_string());
    }

    fn line(&mut self, line: &str) {
        self.server.take(line.as_bytes());
        self.came.append(&mut self.server.out);
    }

    fn step(&mut self) {
        let (_tx, mut none) = mpsc::channel(1);
        let next = self.server.next(&mut none, false);
        let next = async { tokio::time::timeout(T, next).await };
        self.rt.block_on(next).expect("something happens");
        self.came.append(&mut self.server.out);
    }

    /// The next message that `is` it; what else came stays.
    fn until(&mut self, is: impl Fn(&Value) -> bool) -> Value {
        loop {
            if let Some(i) = self.came.iter().position(&is) {
                return self.came.remove(i);
            }
            self.step();
        }
    }

    fn reply(&mut self, id: impl Into<Value>) -> Value {
        let id = id.into();
        self.until(|m| m["id"] == id)
    }

    fn ask(&mut self, msg: &Value) -> Value {
        self.send(msg);
        self.reply(msg["id"].clone())
    }

    fn call(&mut self, id: u64, name: &str, args: Value) -> (String, bool) {
        let r = self.ask(&tool(id, name, args));
        text_of(&r["result"])
    }

    /// Lets everything go on that does not wait.
    fn settle(&mut self) {
        let (_tx, mut none) = mpsc::channel(1);
        loop {
            let next = self.server.next(&mut none, false);
            let next = async { tokio::time::timeout(Duration::from_millis(50), next).await };
            if self.rt.block_on(next).is_err() {
                break;
            }
        }
        self.came.append(&mut self.server.out);
    }

    fn until_held(&mut self, waits: usize) {
        let start = Instant::now();
        while self.fake.held.get() != waits {
            let held = self.fake.held.get();
            assert!(start.elapsed() < T, "{held} waits, not {waits}");
            self.settle();
        }
    }

    /// The audit log's lines, which verify.
    fn log(&self, dir: &Path) -> String {
        let log = audit::dir(dir).join(format!("{}.jsonl", self.server.id()));
        audit::verify(&log).expect("verifies");
        std::fs::read_to_string(&log).expect("log")
    }
}

/// Where nothing can be recorded, as in the sandbox, an agent may only
/// read (D-137).
#[test]
fn without_an_audit_log_nothing_is_done() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Its folder cannot be made.
    std::fs::write(audit::dir(dir.path()), "").expect("write");
    let mut c = client(dir.path());
    let (text, failed) = c.call(1, "list_panes", json!({}));
    assert!(!failed, "{text}");
    let before = c.fake.calls.borrow().len();
    for (name, args) in [
        ("open_pane", json!({ "command": ["make", "test"] })),
        ("run_in_pane", json!({ "command": "make test" })),
    ] {
        let (text, failed) = c.call(2, name, args);
        assert!(failed && text.contains("audit log"), "{text}");
    }
    assert_eq!(c.fake.calls.borrow().len(), before);
    // The same when it cannot be written any more, by the time it is needed.
    c.server.unrecorded = false;
    c.server.audit = Some(AuditLog::unwritable());
    let (text, failed) = c.call(4, "run_in_pane", json!({ "command": "make test" }));
    assert!(failed && text.contains("was not started"), "{text}");
    assert_eq!(c.fake.calls.borrow().len(), before);
    c.fake.end(1, json!({ "state": "exited", "exit": 0 }));
    let (text, failed) = c.call(3, "wait_for_pane", json!({ "pane": 1 }));
    assert!(!failed && text.starts_with("exited\n"), "{text}");
}

#[test]
fn handshake_lists_tools_and_negotiates_the_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    let r = c.ask(&request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "claude-code", "version": "9.9.9" },
        }),
    ));
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(r["result"]["serverInfo"]["name"], "termos");
    assert!(r["result"]["capabilities"]["tools"].is_object());
    // A version this server does not know, or one that has no `initialize`:
    // the newest that has.
    for version in ["1999-01-01", "2026-07-28"] {
        let r = client(dir.path()).ask(&request(
            0,
            "initialize",
            json!({ "protocolVersion": version }),
        ));
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }
    // Notifications get no reply; unknown methods an error.
    c.line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    assert!(c.came.is_empty());
    for method in ["resources/list", "tasks/get", "subscriptions/listen"] {
        let r = c.ask(&request(1, method, json!({})));
        assert_eq!(r["error"]["code"], METHOD_NOT_FOUND, "{method}");
    }
    let r = c.ask(&request(2, "ping", json!({})));
    assert_eq!(r["result"], json!({}));
    c.line("{not json");
    let r = c.reply(Value::Null);
    assert_eq!(r["error"]["code"], PARSE_ERROR);
    let r = c.ask(&request(3, "tools/list", json!({})));
    let list = r["result"].as_object().expect("an object");
    assert_eq!(list.keys().collect::<Vec<_>>(), ["tools"]);
    let tools = list["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(
        names,
        termos_core::config::agents::TERMOS_MCP_TOOLS,
        "the config's list of tools is this server's"
    );
    // Codex asks before a tool only when it says one of these.
    let says = |hint: &str| -> Vec<&str> {
        let yes = tools.iter().filter(|t| t["annotations"][hint] == true);
        yes.filter_map(|t| t["name"].as_str()).collect()
    };
    let programs = ["send_to_pane", "open_pane", "run_in_pane", "run_command"];
    assert_eq!(says("destructiveHint"), programs);
    assert_eq!(says("openWorldHint"), programs);
    assert_eq!(
        says("readOnlyHint"),
        [
            "list_panes",
            "read_pane",
            "read_output",
            "wait_for_pane",
            "wait_for_task"
        ]
    );
    assert!(tools.iter().all(|t| t.get("_meta").is_none()));
}

/// `[agents] ask-each-run`: whatever can start a program, or the agent goes
/// around the question.
#[test]
fn claude_code_can_be_made_to_ask_each_time() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = AgentsConfig {
        ask_each_run: true,
        ..AgentsConfig::default()
    };
    let mut c = client_with(dir.path(), &config);
    let r = c.ask(&request(1, "tools/list", json!({})));
    let tools = r["result"]["tools"].as_array().expect("tools");
    for t in tools {
        let asks = t["_meta"]["anthropic/requiresUserInteraction"] == true;
        assert_eq!(asks, t["annotations"]["openWorldHint"] == true, "{t}");
    }
    assert!(tools.iter().any(|t| t["name"] == "run_in_pane"));
}

#[test]
fn tools_reach_termos_as_the_agents_pane() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    let hello = json!({ "clientInfo": { "name": "claude-code" } });
    c.ask(&request(0, "initialize", hello));
    let (text, err) = c.call(1, "list_panes", json!({}));
    assert!(!err);
    let panes: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(panes[1]["this"], true, "{text}");
    assert!(panes[0].get("this").is_none());

    // Pane text is masked before it leaves.
    let (text, err) = c.call(2, "read_pane", json!({ "pane": 1, "lines": 5000 }));
    assert!(!err);
    assert!(
        text.contains("cargo build") && !text.contains("sk-proj-abc"),
        "{text}"
    );

    let send = json!({ "pane": 1, "text": "make test", "enter": true });
    let (text, err) = c.call(3, "send_to_pane", send);
    assert!(!err && text.contains("pane 1 and block 12"), "{text}");
    let send = json!({ "pane": 1, "text": "cd x\nmake test\n" });
    let (text, _) = c.call(3, "send_to_pane", send);
    assert!(text.contains("the first of these commands"), "{text}");
    let (text, _) = c.call(3, "send_to_pane", json!({ "pane": 1, "text": "y" }));
    assert!(!text.contains("wait_for_pane"), "nothing runs yet: {text}");
    let (text, err) = c.call(4, "send_to_pane", json!({ "pane": 2, "text": "x" }));
    assert!(err && text.contains("your own pane"), "{text}");
    let (text, err) = c.call(5, "send_to_pane", json!({ "pane": 99, "text": "x" }));
    assert!(err && text.contains("no pane"), "{text}");
    let dev = json!({ "command": ["npm", "run", "dev"], "place": "right" });
    let (_, err) = c.call(6, "open_pane", dev);
    assert!(!err);
    let (text, err) = c.call(7, "open_pane", json!({}));
    assert!(err && text.contains("`command`"), "{text}");
    let tiled = json!({ "command": "layout.select tiled" });
    let (_, err) = c.call(8, "run_command", tiled);
    assert!(!err);
    let quit = json!({ "command": "session.quit" });
    let (text, err) = c.call(9, "run_command", quit);
    assert!(err && text.contains("deny-commands"), "{text}");
    let (_, err) = c.call(10, "notify", json!({ "text": "tests pass" }));
    assert!(!err);
    let (text, err) = c.call(11, "open_file", json!({ "path": "missing.md" }));
    assert!(err && text.contains("does not exist"), "{text}");

    let find = |m: &str| c.fake.sent(m).first().cloned().expect("sent");
    assert_eq!(find("pane.read")["lines"], MAX_LINES + ABOVE);
    assert_eq!(find("pane.send-text")["text"], "make test\r");
    let open = find("pane.open");
    assert_eq!(
        (&open["pane"], &open["where"], &open["focus"]),
        (&json!(2), &json!("right"), &json!(false))
    );
    assert_eq!(find("pane.command")["pane"], 2);
    assert_eq!(find("notify.send")["text"], "Claude Code: tests pass");
    let calls = c.fake.calls.borrow().clone();
    assert!(
        !calls.iter().any(|(_, p)| p["command"] == "session.quit"),
        "denied commands never reach TermOS"
    );

    // The audit log verifies and holds the calls; the history holds
    // names and decisions only.
    c.server.end();
    let text = c.log(dir.path());
    assert!(text.lines().count() >= 12, "{text}");
    assert!(text.contains("\"decision\":\"denied\"") && text.contains("make test"));
    let history = c.journal.read(0);
    assert!(history.iter().any(|r| matches!(&r.event,
        journal::Event::Session { state, provider, .. } if state == "ended" && provider == "claude-code")));
    let tools = history
        .iter()
        .filter(|r| matches!(r.event, journal::Event::Tool { .. }))
        .count();
    assert_eq!(tools, 13);
    let raw = std::fs::read_to_string(
        std::fs::read_dir(c.journal.dir())
            .expect("dir")
            .flatten()
            .next()
            .expect("a day")
            .path(),
    )
    .expect("read");
    assert!(
        !raw.contains("make test") && !raw.contains("tests pass"),
        "{raw}"
    );
}

/// A password on a command line is one by its place: it can be a plain word,
/// or an argument of its own. Neither the log nor the window's name has it.
#[test]
fn a_password_among_the_arguments_is_not_written_down() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    let apart = json!({ "command": ["mysql", "--password", "correcthorse"] });
    let (_, err) = c.call(1, "open_pane", apart);
    assert!(!err);
    let line = json!({ "command": "mysql --password swordfish", "wait_seconds": 0 });
    let (_, err) = c.call(2, "run_in_pane", line);
    assert!(!err);
    let name = c.fake.sent("pane.rename")[0]["name"].clone();
    assert_eq!(name, "mysql --password [redacted]");
    c.server.end();
    let log = c.log(dir.path());
    assert!(log.contains("mysql"), "{log}");
    for secret in ["correcthorse", "swordfish"] {
        assert!(!log.contains(secret), "{log}");
    }
}

/// The end of a pane can begin inside a key: its lines do not look like one.
#[test]
fn a_key_that_begins_above_the_last_lines_is_masked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    let mut lines = vec!["-----BEGIN PRIVATE KEY-----".to_owned()];
    for i in 0..30 {
        lines.push(format!("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC{i:02}xYz"));
    }
    lines.push("-----END PRIVATE KEY-----".into());
    lines.push("done".into());
    *c.fake.shows.borrow_mut() = lines;
    let (text, _) = c.call(1, "read_pane", json!({ "pane": 1, "lines": 5 }));
    assert!(text.ends_with("done") && !text.contains("MII"), "{text}");
    c.fake.end(7, json!({ "state": "exited", "exit": 0 }));
    let (text, _) = c.call(2, "run_in_pane", json!({ "command": "cat key" }));
    assert!(text.ends_with("done") && !text.contains("MII"), "{text}");
}

#[test]
fn denied_tools_are_hidden_and_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client_with(dir.path(), &denying(&["read_pane", "open_pane"]));
    let r = c.ask(&request(1, "tools/list", json!({})));
    let tools = r["result"]["tools"].as_array().expect("tools");
    // Also the tools that run a command in a new pane, and tell what one
    // shows.
    assert_eq!(tools.len(), TOOLS.len() - 4);
    let (text, err) = c.call(2, "read_pane", json!({ "pane": 1 }));
    assert!(err && text.contains("do not allow `read_pane`"), "{text}");
    let (text, err) = c.call(3, "run_in_pane", json!({ "command": "ls" }));
    assert!(err && text.contains("they deny `open_pane`"), "{text}");
    let (text, err) = c.call(5, "wait_for_pane", json!({ "pane": 1, "wait_seconds": 0 }));
    assert!(err && text.contains("they deny `read_pane`"), "{text}");
    assert!(c.fake.calls.borrow().is_empty());
    let r = c.ask(&tool(4, "rm_rf", json!({})));
    assert_eq!(r["error"]["code"], INVALID_PARAMS);
}

/// All of a connection, with its thread that reads.
fn served(dir: &Path, input: impl Into<Vec<u8>>) -> (Vec<Value>, Fake, String) {
    let mut c = client(dir);
    let mut out = Vec::new();
    let input = io::Cursor::new(input.into());
    c.server.serve(input, &mut out).expect("serves");
    let out = String::from_utf8(out).expect("utf-8");
    let messages = out.lines().map(|l| serde_json::from_str(l).expect("JSON"));
    let log = c.log(dir);
    (messages.collect(), c.fake, log)
}

#[test]
fn serves_lines_until_the_client_closes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","clientInfo":{"name":"codex-mcp-client"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\r\n\n",
        r#"[{"jsonrpc":"2.0","id":2,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/cancelled"}]"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_panes"}}"#,
    );
    let (out, ..) = served(dir.path(), input);
    assert_eq!(out.len(), 3, "{out:?}");
    assert_eq!(out[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(out[1], json!([{ "id": 2, "jsonrpc": "2.0", "result": {} }]));
    // What was asked before the end is still answered.
    assert_eq!(out[2]["id"], 3);
}

/// What is no message does not end the connection, and takes no more room
/// than the longest one.
#[test]
fn what_is_no_message_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let list = tool(1, "list_panes", json!({ "x": "~" })).to_string();
    let not_text = |b| if b == b'~' { 0xff } else { b };
    let mut input: Vec<u8> = list.bytes().map(not_text).collect();
    input.push(b'\n');
    let long = json!({ "text": "x".repeat(LONGEST) });
    input.extend(format!("{}\n", tool(2, "copy_to_clipboard", long)).bytes());
    // One that fits, and half a one.
    let fits = request(3, "ping", json!({ "x": "x".repeat(LONGEST - 100) }));
    input.extend(format!("{fits}\n{}", &list[..list.len() / 2]).bytes());
    let (out, fake, _) = served(dir.path(), input);
    let codes: Vec<&Value> = out.iter().map(|m| &m["error"]["code"]).collect();
    let refused = json!(PARSE_ERROR);
    assert_eq!(codes, [&refused, &refused, &Value::Null, &refused]);
    assert_eq!(out[2]["id"], 3);
    assert!(fake.calls.borrow().is_empty());
}

/// A client that is gone waits for nothing. The log says what goes on.
#[test]
fn the_end_of_the_client_ends_its_waits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    c.send(&tool(1, "run_in_pane", json!({ "command": "sleep 600" })));
    c.send(&tool(2, "wait_for_pane", json!({ "pane": 1 })));
    c.until_held(2);
    let mut out = Vec::new();
    c.server.serve(io::empty(), &mut out).expect("serves");
    assert!(out.is_empty(), "nobody is there");
    let log = c.log(dir.path());
    let ends = "run_in_pane (call 1): the connection ended; the command goes on in pane 7";
    assert!(log.contains(ends), "{log}");
    let ends = "wait_for_pane (call 2): the connection ended\"";
    assert!(log.contains(ends), "{log}");
    assert_eq!(c.fake.held.get(), 0);
}

#[test]
fn a_command_runs_in_a_window() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    std::fs::create_dir(dir.path().join("sub")).expect("mkdir");
    let run = json!({ "command": "DB_PASSWORD=hunter2hunter2 make test && echo \"ok\"", "cwd": "sub", "wait_seconds": 100 });
    c.send(&tool("a", "run_in_pane", run));
    c.until_held(1);
    // What was asked is in the log before it ends.
    let log = c.log(dir.path());
    assert!(log.contains("\"decision\":\"allowed\"") && log.contains("make test"));
    assert!(
        log.contains("run_in_pane (call a): started in pane 7, run run7"),
        "{log}"
    );
    assert!(!log.contains("hunter2"), "{log}");
    let open = c.fake.sent("pane.open").remove(0);
    let (argv, env) =
        crate::tools::shell_command("DB_PASSWORD=hunter2hunter2 make test && echo \"ok\"");
    assert_eq!(open["argv"], json!(argv));
    assert_eq!(
        open["env"],
        json!(env.into_iter().collect::<BTreeMap<_, _>>())
    );
    assert_eq!(open["cwd"], json!(dir.path().join("sub")));
    // Beside the agent's own pane, quietly, and it stays.
    let how = ["pane", "keep", "focus", "session"].map(|k| open[k].clone());
    assert_eq!(how, [json!(2), json!(true), json!(false), json!("$1")]);
    let name = c.fake.sent("pane.rename").remove(0);
    let name = name["name"].as_str().expect("a name").to_owned();
    assert!(
        name.contains("make test") && !name.contains("hunter2"),
        "{name}"
    );
    assert!(name.chars().count() <= 40, "{name}");
    let wait = c.fake.sent("pane.wait").remove(0);
    assert_eq!(wait, json!({ "for": "exit", "pane": 7, "timeout": 100.0 }));

    c.fake.end(
        7,
        json!({ "state": "exited", "exit": 2, "ran": 83.2, "seconds": 80.0 }),
    );
    let (text, err) = text_of(&c.reply("a")["result"]);
    assert!(!err);
    assert_eq!(
        text,
        "exited\npane: 7\nexit status: 2\nrun: run7\nseconds: 83.2\n\
         next: read_output with run \"run7\" has all of its output\n\n\
         The last lines:\n$ cargo build\nexport OPENAI_API_KEY=[redacted]\nok"
    );
    let log = c.log(dir.path());
    let ended = "run_in_pane (call a): exited, pane 7, exit status 2, run run7, seconds 83.2";
    assert!(log.contains(ended), "{log}");
    assert!(!log.contains("cargo build"), "{log}");
    // One call, in the history too.
    let tools = c.journal.read(0);
    let tools = tools
        .iter()
        .filter(|r| matches!(r.event, journal::Event::Tool { .. }));
    assert_eq!(tools.count(), 1);

    for (args, why) in [
        (json!({}), "`command` is required"),
        (json!({ "command": "  " }), "empty"),
        (json!({ "command": "a\0b" }), "NUL"),
        (
            json!({ "command": "ls", "cwd": "nowhere" }),
            "is not a folder",
        ),
    ] {
        let (text, err) = c.call(3, "run_in_pane", args);
        assert!(err && text.contains(why), "{text}");
    }
    assert_eq!(c.fake.sent("pane.open").len(), 1);
}

/// The first word, and what the model can do next.
#[test]
fn how_a_command_stands() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    let mut run = |end: Value, wait_seconds: f64| {
        let pane = 7 + c.fake.sent("pane.open").len() as u64;
        if !end.is_null() {
            c.fake.end(pane, end);
        }
        let args = json!({ "command": "make", "wait_seconds": wait_seconds });
        let (text, err) = c.call(1, "run_in_pane", args);
        assert!(!err, "{text}");
        (text, c.fake.sent("pane.wait").len())
    };
    let (text, waits) = run(Value::Null, 0.0);
    assert!(text.starts_with("started\npane: 7\nrun: run7\n"), "{text}");
    assert_eq!(waits, 0);
    let (text, _) = run(Value::Null, 0.1);
    assert!(text.starts_with("still running\npane: 8\n"), "{text}");
    assert!(text.contains("wait_for_pane with pane 8") && text.ends_with("ok"));
    let (text, _) = run(json!({ "state": "needs-input", "asks": "password" }), 9.0);
    assert!(text.starts_with("needs input\n"), "{text}");
    assert!(text.contains("Only the user types that"), "{text}");
    let (text, _) = run(json!({ "state": "closed" }), 9.0);
    assert!(
        text.starts_with("closed\n") && !text.contains("last lines"),
        "{text}"
    );
    assert!(text.contains("read_output with run \"run10\""), "{text}");
    let (text, _) = run(json!({ "state": "exited", "exit": null }), 9.0);
    assert!(text.contains("exit status: unknown"), "{text}");
}

#[test]
fn other_panes_are_waited_for() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    let mut wait = |pane: u64, more: Value, end: Value| {
        c.fake.end(pane, end);
        let mut args = more;
        args["pane"] = json!(pane);
        let got = c.call(1, "wait_for_pane", args);
        (got, c.fake.sent("pane.wait").pop().unwrap_or_default())
    };
    let done = json!({ "state": "finished", "exit": 1, "block": 12, "ran": 3.0 });
    let ((text, _), asked) = wait(1, json!({ "block": 12 }), done.clone());
    assert_eq!(
        (&asked["for"], &asked["block"]),
        (&json!("command"), &json!(12))
    );
    assert_eq!(asked["timeout"], 240.0);
    assert!(
        text.starts_with("finished\npane: 1\nexit status: 1\nseconds: 3.0\n"),
        "{text}"
    );

    let found = json!({ "state": "text", "line": "Listening on 4000" });
    let ((text, _), asked) = wait(1, json!({ "text": "on \\d+" }), found);
    assert_eq!(
        (&asked["for"], &asked["pattern"]),
        (&json!("text"), &json!("on \\d+"))
    );
    assert!(text.starts_with("text found\n") && text.contains("line: Listening on 4000"));
    let ((text, _), _) = wait(1, json!({ "text": "never" }), done);
    assert!(text.contains("it ended without that text"), "{text}");

    let agent = json!({ "for": "agent" });
    let ((text, _), asked) = wait(3, agent.clone(), json!({ "state": "finished" }));
    assert_eq!(asked["for"], "agent");
    assert!(
        text.starts_with("finished\n") && !text.contains("exit status"),
        "{text}"
    );
    let ((text, _), _) = wait(3, agent, json!({ "state": "asking" }));
    assert!(text.contains("only the user answers"), "{text}");

    let sent = c.fake.sent("pane.wait").len();
    for (args, why) in [
        (json!({ "pane": 2 }), "your own pane"),
        (json!({}), "`pane`"),
        (
            json!({ "pane": 1, "for": "luck" }),
            "cannot wait for `luck`",
        ),
        (json!({ "pane": 1, "for": "exit", "text": "x" }), "not both"),
        (json!({ "pane": 1, "text": "" }), "not both"),
        (json!({ "pane": 1, "block": "12" }), "`block` is a number"),
        (
            json!({ "pane": 1, "wait_seconds": "0" }),
            "`wait_seconds` is a number",
        ),
    ] {
        let (text, err) = c.call(2, "wait_for_pane", args);
        assert!(err && text.contains(why), "{text}");
    }
    assert_eq!(c.fake.sent("pane.wait").len(), sent, "refused at once");
}

/// Several chats of one agent share a connection: nobody waits for another.
#[test]
fn calls_go_side_by_side() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    c.send(&tool(1, "run_in_pane", json!({ "command": "make" })));
    c.send(&tool(2, "wait_for_pane", json!({ "pane": 1 })));
    let (_, err) = c.call(3, "read_pane", json!({ "pane": 1 }));
    assert!(!err);
    assert!(c.came.is_empty(), "the others wait: {:?}", c.came);

    // Quick ones keep their order, and a slow one of them holds up only them.
    c.fake.stuck.set(true);
    c.send(&tool(4, "list_panes", json!({})));
    let text = json!({ "pane": 1, "text": "make\r" });
    c.send(&tool(5, "send_to_pane", text));
    c.send(&tool(6, "read_pane", json!({ "pane": 1 })));
    c.fake.end(1, json!({ "state": "finished", "exit": 0 }));
    c.reply(2);
    c.ask(&request(7, "ping", json!({})));
    assert!(c.came.is_empty(), "{:?}", c.came);
    assert!(c.fake.sent("pane.send-text").is_empty());
    c.fake.stuck.set(false);
    c.fake.changed.notify_waiters();
    let ids: Vec<Value> = (0..3).map(|_| c.until(|_| true)["id"].clone()).collect();
    assert_eq!(ids, [4, 5, 6]);

    c.fake.end(7, json!({ "state": "exited", "exit": 0 }));
    c.reply(1);
    assert_eq!(c.fake.held.get(), 0);
}

fn cancelled(id: impl Into<Value>) -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id.into(), "reason": "Esc" } })
}

#[test]
fn taking_a_call_back_ends_only_that_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    c.send(&tool(1, "run_in_pane", json!({ "command": "make" })));
    c.send(&tool("1", "wait_for_pane", json!({ "pane": 1 })));
    c.until_held(2);
    c.send(&cancelled(1));
    c.send(&cancelled(8));
    c.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled" }));
    c.until_held(1);
    c.settle();
    assert!(c.came.is_empty(), "no answer: {:?}", c.came);
    // The command goes on: nothing was closed or typed.
    let sent: Vec<String> = c
        .fake
        .calls
        .borrow()
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    assert_eq!(sent.iter().filter(|m| *m == "pane.wait").count(), 2);
    assert!(
        !sent
            .iter()
            .any(|m| m == "pane.kill" || m.starts_with("pane.send"))
    );
    let log = c.log(dir.path());
    let ends = "run_in_pane (call 1): cancelled; the command goes on in pane 7";
    assert!(log.contains(ends), "{log}");

    // One whose turn has not come does nothing.
    c.fake.stuck.set(true);
    c.send(&tool(4, "list_panes", json!({})));
    c.send(&tool(5, "send_to_pane", json!({ "pane": 1, "text": "x" })));
    c.send(&cancelled(5));
    c.send(&cancelled(4));
    c.fake.stuck.set(false);
    c.fake.changed.notify_waiters();
    let (_, err) = c.call(6, "read_pane", json!({ "pane": 1 }));
    assert!(!err && c.came.is_empty(), "{:?}", c.came);
    assert!(c.fake.sent("pane.send-text").is_empty());

    c.fake.end(1, json!({ "state": "finished", "exit": 0 }));
    let (text, _) = text_of(&c.reply("1")["result"]);
    assert!(text.starts_with("finished"), "{text}");
}

#[test]
fn not_too_many_wait() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    for i in 0..MOST_WAITS as u64 {
        c.send(&tool(i, "wait_for_pane", json!({ "pane": 1 })));
    }
    c.until_held(MOST_WAITS);
    let (text, err) = c.call(50, "run_in_pane", json!({ "command": "make" }));
    assert!(err && text.contains("16 calls wait already"), "{text}");
    assert!(c.fake.sent("pane.open").is_empty(), "nothing was started");
    let now = json!({ "command": "make", "wait_seconds": 0 });
    let (text, err) = c.call(51, "run_in_pane", now);
    assert!(!err && text.starts_with("started"), "{text}");
    c.send(&cancelled(3));
    c.until_held(MOST_WAITS - 1);
    c.fake.end(8, json!({ "state": "exited", "exit": 0 }));
    let (text, err) = c.call(52, "run_in_pane", json!({ "command": "make" }));
    assert!(!err && text.starts_with("exited"), "{text}");
}

/// The replies of a batch come together, whenever they are ready.
#[test]
fn a_batch_is_answered_at_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    let batch = json!([
        tool(1, "wait_for_pane", json!({ "pane": 1 })),
        tool(2, "read_pane", json!({ "pane": 1 })),
        tool(3, "wait_for_pane", json!({ "pane": 4 })),
        request(4, "ping", json!({})),
        { "id": 5 },
        stateless(request(6, "tools/list", json!({})), json!({})),
    ]);
    c.send(&batch);
    c.until_held(2);
    assert!(c.came.is_empty(), "{:?}", c.came);
    c.send(&cancelled(3));
    c.fake.end(1, json!({ "state": "finished", "exit": 0 }));
    let replies = c.until(Value::is_array);
    let ids = replies.as_array().expect("replies").iter();
    let mut ids: Vec<u64> = ids.filter_map(|r| r["id"].as_u64()).collect();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2, 4, 5, 6]);
    let of = |id: u64| {
        let mut all = replies.as_array().expect("replies").iter();
        all.find(|r| r["id"] == id).expect("there").clone()
    };
    assert_eq!(of(5)["error"]["code"], INVALID_REQUEST);
    assert_eq!(of(6)["error"]["code"], INVALID_REQUEST, "no batches there");
    c.line("[]");
    c.settle();
    assert!(c.came.is_empty() && c.server.batches.is_empty());
}

#[test]
fn a_client_of_the_newer_version_needs_no_opening() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    let ask = |id: u64, method: &str| stateless(request(id, method, json!({})), json!({}));
    let r = c.ask(&ask(1, "server/discover"))["result"].take();
    assert_eq!(r["supportedVersions"], json!(["2026-07-28"]));
    assert_eq!(r["resultType"], "complete");
    let extensions = &r["capabilities"]["extensions"];
    assert_eq!(extensions["io.modelcontextprotocol/tasks"], json!({}));
    assert!(r["capabilities"]["tools"].is_object());
    assert_eq!(r["cacheScope"], "private");
    assert!(r["ttlMs"].is_u64() && r["instructions"].is_string());
    let server = &r["_meta"]["io.modelcontextprotocol/serverInfo"];
    assert_eq!(server["name"], "termos");
    // The connection is in the log from the first word on.
    assert!(c.log(dir.path()).contains("codex-mcp-client"));

    let r = c.ask(&ask(2, "tools/list"))["result"].take();
    assert_eq!(r["tools"].as_array().map(Vec::len), Some(TOOLS.len()));
    assert_eq!(
        (&r["resultType"], &r["cacheScope"]),
        (&json!("complete"), &json!("private"))
    );
    assert!(r["ttlMs"].is_u64());
    let r = c.ask(&stateless(
        tool(3, "notify", json!({ "text": "hi" })),
        json!({}),
    ));
    assert_eq!(r["result"]["resultType"], "complete");
    assert_eq!(c.fake.sent("notify.send")[0]["text"], "Codex: hi");
    // Each request says who asks, and the last one was somebody else.
    let mut other = stateless(tool(3, "notify", json!({ "text": "hi" })), json!({}));
    other["params"]["_meta"]["io.modelcontextprotocol/clientInfo"]["name"] = json!("claude-code");
    c.ask(&other);
    assert_eq!(c.fake.sent("notify.send")[1]["text"], "Claude Code: hi");
    for gone in ["initialize", "ping", "resources/list"] {
        assert_eq!(
            c.ask(&ask(4, gone))["error"]["code"],
            METHOD_NOT_FOUND,
            "{gone}"
        );
    }
    // Nothing changes that it could be told of.
    c.send(&stateless(
        request(
            5,
            "subscriptions/listen",
            json!({ "notifications": { "toolsListChanged": true } }),
        ),
        json!({}),
    ));
    let said = c.until(|m| m["method"] == "notifications/subscriptions/acknowledged");
    assert!(said.get("id").is_none());
    assert_eq!(said["params"]["notifications"], json!({}));
    assert_eq!(said["params"]["_meta"][SUBSCRIPTION], 5);
    // One of an older version on the same connection is served as ever.
    let old = c.ask(&request(6, "tools/list", json!({})));
    assert!(old["result"].get("resultType").is_none());
}

/// A call that takes long is fetched later, if the client can do that.
#[test]
fn a_long_call_becomes_a_task() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    c.server.hand_over = Duration::from_millis(20);
    let get =
        |id: u64, task: &Value| with_tasks(request(id, "tasks/get", json!({ "taskId": task })));
    let run = json!({ "command": "make", "wait_seconds": 3000 });
    let r = c.ask(&with_tasks(tool(1, "run_in_pane", run)))["result"].take();
    assert_eq!(
        (&r["resultType"], &r["status"]),
        (&json!("task"), &json!("working"))
    );
    assert_eq!(r["statusMessage"], "runs in pane 7 (run run7)");
    assert_eq!(r["ttlMs"], 3_600_000);
    let task = r["taskId"].clone();
    // One wait for all of it.
    let waits = c.fake.sent("pane.wait");
    assert_eq!((waits.len(), &waits[0]["timeout"]), (1, &json!(3000.0)));
    // It was answered: this is no way to end it.
    c.send(&cancelled(1));
    c.settle();
    let r = c.ask(&get(2, &task))["result"].take();
    assert_eq!(
        (&r["resultType"], &r["status"]),
        (&json!("complete"), &json!("working"))
    );
    let update = json!({ "taskId": task, "inputResponses": { "x": {} } });
    let r = c.ask(&with_tasks(request(3, "tasks/update", update)));
    assert_eq!(r["result"]["resultType"], "complete");

    c.fake.end(7, json!({ "state": "exited", "exit": 0 }));
    c.settle();
    assert!(c.came.is_empty(), "the call was answered: {:?}", c.came);
    let r = c.ask(&get(4, &task))["result"].take();
    assert_eq!(r["status"], "completed");
    assert_eq!(r["result"]["resultType"], "complete");
    assert!(text_of(&r["result"]).0.starts_with("exited\npane: 7\n"));
    // It can be fetched again.
    assert_eq!(c.ask(&get(5, &task))["result"]["status"], "completed");

    // Whoever does not say each time that they know tasks gets none.
    let ask = |id, method| request(id, method, json!({ "taskId": task }));
    for method in ["tasks/get", "tasks/update", "tasks/cancel"] {
        let r = c.ask(&stateless(ask(6, method), json!({})));
        assert_eq!(r["error"]["code"], -32021, "{method}");
        let needed = &r["error"]["data"]["requiredCapabilities"]["extensions"];
        assert!(needed["io.modelcontextprotocol/tasks"].is_object());
        let r = c.ask(&with_tasks(request(7, method, json!({ "taskId": "8" }))));
        assert_eq!(r["error"]["code"], INVALID_PARAMS, "{method}");
    }
    let listen = json!({ "notifications": { "taskIds": [task] } });
    let r = c.ask(&stateless(
        request(8, "subscriptions/listen", listen),
        json!({}),
    ));
    assert_eq!(r["error"]["code"], -32021);
}

#[test]
fn only_who_knows_tasks_is_given_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    c.server.hand_over = Duration::from_millis(1);
    let wait = |id: u64| {
        tool(
            id,
            "wait_for_pane",
            json!({ "pane": 1, "wait_seconds": 3000 }),
        )
    };
    c.send(&stateless(wait(1), json!({})));
    c.send(&wait(2));
    c.until_held(2);
    c.settle();
    assert!(c.came.is_empty(), "{:?}", c.came);
    for asked in c.fake.sent("pane.wait") {
        assert_eq!(asked["timeout"], 280.0, "Codex would give up on more");
    }
    // What ends soon is no task for anybody.
    c.server.hand_over = T;
    c.fake.end(1, json!({ "state": "finished", "exit": 0 }));
    let r = c.ask(&with_tasks(wait(3)))["result"].take();
    assert_eq!(r["resultType"], "complete");
    assert!(text_of(&r).0.starts_with("finished"));
}

#[test]
fn a_task_can_be_cancelled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = client(dir.path());
    c.server.hand_over = Duration::from_millis(1);
    let run = with_tasks(tool(1, "run_in_pane", json!({ "command": "make" })));
    let task = c.ask(&run)["result"]["taskId"].take();
    let other = with_tasks(tool(2, "wait_for_pane", json!({ "pane": 1 })));
    let other = c.ask(&other)["result"]["taskId"].take();
    let ask = |id: u64, method: &str, task: &Value| {
        with_tasks(request(id, method, json!({ "taskId": task })))
    };
    let r = c.ask(&ask(3, "tasks/cancel", &task))["result"].take();
    assert_eq!(r["resultType"], "complete");
    assert!(r.get("status").is_none(), "an empty answer: {r}");
    c.until_held(1);
    c.settle();
    let r = c.ask(&ask(4, "tasks/get", &task));
    assert_eq!(r["result"]["status"], "cancelled");
    let r = c.ask(&ask(5, "tasks/get", &other));
    assert_eq!(r["result"]["status"], "working");
    let log = c.log(dir.path());
    assert!(
        log.contains("cancelled; the command goes on in pane 7"),
        "{log}"
    );
}
