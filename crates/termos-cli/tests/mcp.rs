// SPDX-License-Identifier: GPL-3.0-or-later
//! TermOS's MCP server end to end (D-094): the real `termos mcp serve`,
//! started by an MCP client library the way Claude Code and Codex CLI
//! start it, against a real TermOS server: the handshake, its tools, a
//! command typed into another pane and read back, a denied command, the
//! audit log and the command center's history. Then the calls that wait, for
//! clients of the older versions of MCP and of the newer one with its tasks.

mod common;

use std::time::{Duration, Instant};

use rmcp::ServiceExt as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CancelTaskParams, ClientCapabilities, ClientConfig,
    ContentBlock, GetTaskParams, Implementation, ProtocolVersion, TASKS_EXTENSION_ID, TaskPayload,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt as _, Service};
use serde_json::{Value, json};
use termos_core::journal::{Event, Journal};

fn pane_ids(env: &common::Env) -> Vec<u64> {
    let out = env.run(&["msg", "pane.list"]);
    serde_json::from_slice::<Value>(&out.stdout)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p.get("id").and_then(Value::as_u64))
        .collect()
}

type Client<S = ()> = rmcp::service::RunningService<rmcp::RoleClient, S>;

fn params(tool: &str, args: &Value) -> CallToolRequestParams {
    let mut params = CallToolRequestParams::new(tool.to_owned());
    params.arguments = args.as_object().cloned();
    params
}

async fn call<S: Service<rmcp::RoleClient>>(
    client: &Client<S>,
    tool: &str,
    args: Value,
) -> (String, bool) {
    let r = client.call_tool(params(tool, &args)).await;
    text_of(r.expect("tools/call"))
}

fn text_of(r: rmcp::model::CallToolResult) -> (String, bool) {
    let text = r
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (text, r.is_error.unwrap_or(false))
}

#[test]
fn agents_use_termos_through_its_mcp_server() {
    let t = common::Termos::start("");
    t.wait_ready();
    let env = &t.env;
    assert!(env.run(&["msg", "pane.split-right"]).status.success());
    let end = Instant::now() + Duration::from_secs(20);
    while pane_ids(env).len() < 2 {
        assert!(Instant::now() < end, "two panes");
        std::thread::sleep(Duration::from_millis(100));
    }
    let ids = pane_ids(env);
    // The agent runs in the first pane; the second is a shell it uses.
    let (own, other) = (ids[0], ids[1]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let mut cmd = env.command_in(env.path(), &["mcp", "serve"]);
        cmd.env("TERMOS_PANE", own.to_string());
        let (transport, _) =
            rmcp::transport::TokioChildProcess::builder(tokio::process::Command::from(cmd))
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("start termos mcp serve");
        let client: Client = ().serve(transport).await.expect("MCP handshake");
        let info = client.peer_info().expect("server info");
        let server = info.server_info.as_ref().expect("serverInfo");
        assert_eq!(server.name, "termos");

        let tools = client.list_all_tools().await.expect("tools/list");
        let names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names, termos_core::config::agents::TERMOS_MCP_TOOLS);

        let (text, err) = call(&client, "list_panes", json!({})).await;
        assert!(!err, "{text}");
        let panes: Value = serde_json::from_str(&text).expect("JSON");
        let mine: Vec<&Value> = panes
            .as_array()
            .expect("array")
            .iter()
            .filter(|p| p["this"] == true)
            .collect();
        assert_eq!(mine.len(), 1, "{text}");
        assert_eq!(mine[0]["id"], own);

        // A command typed into the other pane, and its output read back.
        let line = if cfg!(windows) {
            "echo from^-mcp"
        } else {
            "echo from''-mcp"
        };
        let (text, err) = call(
            &client,
            "send_to_pane",
            json!({ "pane": other, "text": line, "enter": true }),
        )
        .await;
        assert!(!err, "{text}");
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let (text, err) = call(&client, "read_pane", json!({ "pane": other })).await;
            assert!(!err, "{text}");
            if text.lines().any(|l| l.trim() == "from-mcp") {
                break;
            }
            assert!(Instant::now() < end, "the output never showed: {text}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (text, err) = call(&client, "send_to_pane", json!({ "pane": own, "text": "x" })).await;
        assert!(err && text.contains("your own pane"), "{text}");

        // Into a question of another agent nothing is typed.
        let event = |kind: &str| {
            let event = json!({ "pane": other, "cli": "codex", "kind": kind });
            assert!(
                env.run(&["msg", "agent.event", &event.to_string()])
                    .status
                    .success()
            );
        };
        event("needs-you");
        let yes = json!({ "pane": other, "text": "y", "enter": true });
        let (text, err) = call(&client, "send_to_pane", yes).await;
        assert!(err && text.contains("only the user answers"), "{text}");
        event("ended");

        // A command TermOS's rules deny never runs; an allowed one does.
        let (text, err) = call(&client, "run_command", json!({ "command": "session.quit" })).await;
        assert!(err && text.contains("deny-commands"), "{text}");
        let (text, err) = call(
            &client,
            "run_command",
            json!({ "command": "layout.select tiled" }),
        )
        .await;
        assert!(!err, "{text}");
        let (text, err) = call(&client, "notify", json!({ "text": "tests pass" })).await;
        assert!(!err, "{text}");
        client.cancel().await.expect("closed");
    });
    assert!(env.server_alive(), "the session is still there");

    // Every call is in a verified audit log, and the history has the tool
    // calls (names and decisions, not what was typed).
    let audit = env.run(&["audit", "list"]);
    let listed = String::from_utf8_lossy(&audit.stdout).into_owned();
    assert!(listed.contains("mcp-"), "{listed}");
    let verified = env.run(&["audit", "verify"]);
    assert!(
        verified.status.success(),
        "{}",
        String::from_utf8_lossy(&verified.stdout)
    );
    let journal = Journal::new(&env.paths().state_dir, 7);
    let records = journal.read(0);
    let tools: Vec<(&str, &str)> = records
        .iter()
        .filter_map(|r| match &r.event {
            Event::Tool { tool, decision, .. } => Some((tool.as_str(), decision.as_str())),
            _ => None,
        })
        .collect();
    assert!(tools.contains(&("run_command", "denied")), "{tools:?}");
    assert!(tools.contains(&("send_to_pane", "allowed")), "{tools:?}");
    assert!(records.iter().any(|r| matches!(&r.event,
        Event::Session { profile, state, .. } if profile == "termos-mcp" && state == "ended")));
}

/// `termos mcp serve` as the agent in `pane`.
fn serve_as(env: &common::Env, pane: u64) -> rmcp::transport::TokioChildProcess {
    let mut cmd = env.command_in(env.path(), &["mcp", "serve"]);
    cmd.env("TERMOS_PANE", pane.to_string());
    let cmd = tokio::process::Command::from(cmd);
    let (transport, _) = rmcp::transport::TokioChildProcess::builder(cmd)
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start termos mcp serve");
    transport
}

fn script(unix: &str, windows: &str) -> Value {
    json!(if cfg!(windows) { windows } else { unix })
}

/// A command that goes on until the file `go` is there.
fn until_go() -> Value {
    script(
        "until [ -e go ]; do sleep 0.05; done; echo the end; exit 4",
        "(for /l %i in (0,0,1) do @if exist go (echo the end& exit 4) else ping -n 2 127.0.0.1 >nul)",
    )
}

/// What an agent sees of a command it runs in a window, and of one that it
/// types into another.
#[test]
fn a_command_in_a_window_is_waited_for() {
    let t = common::Termos::start("");
    t.wait_ready();
    let env = &t.env;
    let own = pane_ids(env)[0];
    let focused = || -> Value {
        let out = env.run(&["msg", "pane.list"]);
        let panes: Value = serde_json::from_slice(&out.stdout).expect("JSON");
        let mut panes = panes.as_array().expect("panes").iter();
        panes.find(|p| p["focused"] == true).expect("one")["id"].clone()
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let client: Client = ().serve(serve_as(env, own)).await.expect("MCP handshake");
        let line = script(
            "echo \"a 'quoted' word\" && echo token=q8w7e6r5t4y3u2i1o0p9 && exit 3",
            "echo \"a 'quoted' word\" && echo token=q8w7e6r5t4y3u2i1o0p9 && exit 3",
        );
        let (text, err) = call(&client, "run_in_pane", json!({ "command": line })).await;
        assert!(!err, "{text}");
        assert!(text.starts_with("exited\n"), "{text}");
        assert!(text.contains("\nexit status: 3\n"), "{text}");
        assert!(text.contains("a 'quoted' word"), "{text}");
        assert!(text.contains("token=[redacted]"), "{text}");
        assert_eq!(focused(), own, "the user stays where they are");
        // The whole output is there too.
        let run = text.lines().find_map(|l| l.strip_prefix("run: "));
        let run = json!({ "run": run.expect("a run") });
        let (text, err) = call(&client, "read_output", run).await;
        assert!(!err && text.contains("a 'quoted' word"), "{text}");
        assert!(
            text.contains("[exit status 3]") && !text.contains("q8w7"),
            "{text}"
        );

        // Side by side: what waits holds up nobody.
        let start = json!({ "command": until_go(), "wait_seconds": 0 });
        let (text, err) = call(&client, "run_in_pane", start).await;
        assert!(!err && text.starts_with("started\n"), "{text}");
        let pane = text.lines().find_map(|l| l.strip_prefix("pane: "));
        let pane: u64 = pane.expect("a pane").parse().expect("a number");
        let waits = json!({ "pane": pane });
        let end = call(&client, "wait_for_pane", waits);
        let says = json!({ "pane": pane, "text": "the end" });
        let says = call(&client, "wait_for_pane", says);
        let meanwhile = async {
            let (text, err) = call(&client, "list_panes", json!({})).await;
            assert!(!err && text.contains("\"this\": true"), "{text}");
            let short = json!({ "pane": pane, "wait_seconds": 1 });
            let (text, _) = call(&client, "wait_for_pane", short).await;
            assert!(text.starts_with("still running\n"), "{text}");
            std::fs::write(env.path().join("go"), "").expect("go");
        };
        let (end, says, ()) = tokio::join!(end, says, meanwhile);
        assert!(end.0.starts_with("exited\n") && end.0.contains("exit status: 4"));
        assert!(says.0.starts_with("text found\n"), "{}", says.0);
        assert!(says.0.contains("line: the end"), "{}", says.0);
        let (text, err) = call(&client, "wait_for_pane", json!({ "pane": own })).await;
        assert!(err && text.contains("your own pane"), "{text}");
        client.cancel().await.expect("closed");
    });
    let log = env.run(&["audit", "verify"]);
    assert!(log.status.success(), "{log:?}");
}

/// A client of the newest version that can fetch results later, as Claude
/// Code and Codex are.
#[test]
fn a_long_command_is_a_task_for_clients_that_know_them() {
    let t = common::Termos::start("");
    t.wait_ready();
    let env = &t.env;
    let own = pane_ids(env)[0];
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut can = ClientCapabilities::default();
    let tasks = [(TASKS_EXTENSION_ID.to_owned(), serde_json::Map::new())];
    can.extensions = Some(tasks.into_iter().collect());
    let who = ClientConfig::new(can, Implementation::new("codex-mcp-client", "1"));
    let newest = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    rt.block_on(async {
        let client = who.serve_with_lifecycle(serve_as(env, own), newest).await;
        let client = client.expect("discovered");
        let info = client.peer_info().expect("server info");
        assert_eq!(info.protocol_version, ProtocolVersion::V_2026_07_28);
        let tools = client.list_all_tools().await.expect("tools/list");
        assert!(tools.iter().any(|t| t.name == "run_in_pane"));

        let long = json!({ "command": until_go(), "wait_seconds": 3000 });
        let mut begun = Vec::new();
        for _ in 0..2 {
            let r = client.call_tool_once(params("run_in_pane", &long)).await;
            let Ok(CallToolResponse::Task(r)) = r else {
                panic!("{r:?}");
            };
            begun.push(r.task);
        }
        let status = async |task: &rmcp::model::Task| {
            let get = GetTaskParams::new(task.task_id.clone());
            client.get_task(get).await.expect("tasks/get").task.payload
        };
        for task in &begun {
            assert!(matches!(status(task).await, TaskPayload::Working));
        }
        let cancel = CancelTaskParams::new(&begun[0].task_id);
        client.cancel_task(cancel).await.expect("tasks/cancel");
        assert!(matches!(status(&begun[0]).await, TaskPayload::Cancelled));
        std::fs::write(env.path().join("go"), "").expect("go");
        let end = Instant::now() + Duration::from_secs(60);
        let result = loop {
            match status(&begun[1]).await {
                TaskPayload::Completed { result } => break result,
                TaskPayload::Working => {}
                other => panic!("{other:?}"),
            }
            assert!(Instant::now() < end, "it never ended");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // As Codex reads it.
        let result = serde_json::from_value(Value::Object(result));
        let (text, err) = text_of(result.expect("a tool's result"));
        assert!(!err && text.contains("exit status: 4"), "{text}");
        assert!(text.contains("the end"), "{text}");
        client.cancel().await.expect("closed");
    });
}

/// `termos mcp register` with stand-ins for the two CLIs: Claude Code is
/// asked with `claude mcp add`; Codex's config.toml is edited in place.
#[cfg(unix)]
#[test]
fn registers_with_claude_code_and_codex() {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = tempfile::tempdir().expect("tempdir");
    let calls = bin.path().join("claude-calls");
    let claude = bin.path().join("claude");
    std::fs::write(
        &claude,
        format!("#!/bin/sh\necho \"$*\" >> '{}'\n", calls.display()),
    )
    .expect("write");
    let codex = bin.path().join("codex");
    std::fs::write(&codex, "#!/bin/sh\nexit 0\n").expect("write");
    // Never the machine's own.
    let agy = bin.path().join("agy");
    std::fs::write(&agy, "#!/bin/sh\nexit 0\n").expect("write");
    for p in [&claude, &codex, &agy] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let codex_home = bin.path().join("codex-home");
    std::fs::create_dir_all(&codex_home).expect("mkdir");
    std::fs::write(
        codex_home.join("config.toml"),
        "model = \"fixture-model\"\n",
    )
    .expect("write");
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let env = common::Env::with_vars(
        "",
        vec![("PATH", path.into()), ("CODEX_HOME", codex_home.clone())],
    );
    let out = env.run(&["mcp", "register"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let asked = std::fs::read_to_string(&calls).expect("claude ran");
    let add = asked.lines().last().expect("a line");
    assert!(
        add.starts_with("mcp add --scope user termos -- /") && add.ends_with(" mcp serve"),
        "{asked}"
    );
    let config = std::fs::read_to_string(codex_home.join("config.toml")).expect("config");
    assert!(config.starts_with("model = \"fixture-model\""), "{config}");
    assert!(config.contains("[mcp_servers.termos]"), "{config}");
    assert!(config.contains("args = [\"mcp\", \"serve\"]"), "{config}");
    assert!(config.contains("tool_timeout_sec = 600"), "{config}");
    let status = env.run(&["agent", "status"]);
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(status.contains("also on PATH"), "{status}");
    assert!(
        status.contains("TermOS's MCP server: registered"),
        "{status}"
    );

    let out = env.run(&["mcp", "unregister", "codex"]);
    assert!(out.status.success());
    let config = std::fs::read_to_string(codex_home.join("config.toml")).expect("config");
    assert!(!config.contains("termos"), "{config}");
    assert!(env.run(&["mcp", "register", "gemini"]).status.code() != Some(0));
}
