// SPDX-License-Identifier: GPL-3.0-or-later
//! `delegate_task` end to end (D-179): an agent in a pane asks through the real
//! `termos mcp serve`, the user allows it in the command center with a key, a
//! stand-in for Codex does it, and the agent hears the answer.
#![cfg(unix)]

mod common;

use std::time::Duration;

use rmcp::ServiceExt as _;
use rmcp::model::{CallToolRequestParams, ContentBlock};
use serde_json::{Value, json};

const T: Duration = Duration::from_secs(40);

type Client = rmcp::service::RunningService<rmcp::RoleClient, ()>;

/// As an agent in `pane` would.
async fn client(env: &common::Env, pane: Option<u64>) -> Client {
    let mut cmd = env.command_in(&env.path().join("project"), &["mcp", "serve"]);
    if let Some(p) = pane {
        cmd.env("TERMOS_PANE", p.to_string());
    }
    let (transport, _) =
        rmcp::transport::TokioChildProcess::builder(tokio::process::Command::from(cmd))
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start termos mcp serve");
    ().serve(transport).await.expect("MCP handshake")
}

async fn call(client: &Client, tool: &str, args: Value) -> (String, bool) {
    let mut params = CallToolRequestParams::new(tool.to_owned());
    params.arguments = args.as_object().cloned();
    let r = client.call_tool(params).await.expect("tools/call");
    let text = r.content.iter().filter_map(|c| match c {
        ContentBlock::Text(t) => Some(t.text.as_str()),
        _ => None,
    });
    (text.collect(), r.is_error.unwrap_or(false))
}

#[test]
fn an_agent_hands_a_task_on_and_the_user_decides() {
    let bin = tempfile::tempdir().expect("tempdir");
    let said = json!({"type": "item.completed", "item": {"type": "agent_message", "text": "Line 3 is wrong."}});
    let begun = json!({"type": "thread.started", "thread_id": "s-1"});
    common::write_script(
        &bin.path().join("codex"),
        &format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'codex-cli 0.100.0'; exit; }}\n\
             cat > '{b}/prompt'; pwd > '{b}/where'; env > '{b}/env'\nprintf '%s\\n' '{begun}' '{said}'\n",
            b = bin.path().display(),
        ),
    );
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let env = common::Env::with_vars("", vec![("PATH", path.into())]);
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let t = common::Termos::start_in(env.clone());
    t.wait_ready();
    let panes = env.run(&["msg", "pane.list"]);
    let panes: Value = serde_json::from_slice(&panes.stdout).expect("JSON");
    let own = panes[0]["id"].as_u64().expect("a pane");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        // A helper is in no pane, so none of them asks for another.
        let nowhere = client(&env, None).await;
        let ask = json!({ "task": "Look at line 3.", "title": "Look",
            "to": "codex", "wait_seconds": 0 });
        let (text, err) = call(&nowhere, "delegate_task", ask.clone()).await;
        assert!(err && text.contains("only an agent in a window"), "{text}");
        nowhere.cancel().await.expect("closed");

        let agent = client(&env, Some(own)).await;
        let (text, err) = call(&agent, "delegate_task", ask).await;
        assert!(
            !err && text.starts_with("waits for the user's yes\n"),
            "{text}"
        );
        let id = text.lines().find_map(|l| l.strip_prefix("task: "));
        let id = id.expect("a name").to_owned();
        assert!(!bin.path().join("prompt").exists());

        // Told of it, the user looks, and allows it with a key.
        t.wait_for("the notification", T, |s| s.contains("Plan “Look”"));
        assert!(
            env.run(&["msg", "command.run", r#"{"command":"center.open"}"#])
                .status
                .success()
        );
        // There is no yes to what does not fit: `o` shows all of it.
        t.wait_for("the question", T, |s| s.contains("not all of it"));
        t.send(b"2o");
        let screen = t.wait_for("all of it", T, |s| s.contains("[Allow]"));
        assert!(screen.contains("a helper, Codex CLI: Look"), "{screen}");
        // Not at once: it could be a key for something else.
        tokio::time::sleep(Duration::from_millis(800)).await;
        t.send(b"a");
        let wait = json!({ "task": id, "wait_seconds": 30 });
        let (text, err) = call(&agent, "wait_for_task", wait).await;
        assert!(!err && text.starts_with("done\n"), "{text}");
        assert!(
            text.contains("Line 3 is wrong.") && text.contains("by: Codex CLI"),
            "{text}"
        );
        let read = |n: &str| std::fs::read_to_string(bin.path().join(n)).expect("read");
        assert!(read("prompt").starts_with("Look at line 3."));
        assert_eq!(
            read("where").trim(),
            project.canonicalize().expect("path").display().to_string()
        );
        assert!(!read("env").contains("TERMOS_PANE="));

        // The settings count as they are now.
        agent.cancel().await.expect("closed");
        let file = env.path().join("config/termos/config.toml");
        let mut config = std::fs::read_to_string(&file).expect("read");
        config.push_str("\n[harness]\nhelpers = \"off\"\n");
        std::fs::write(&file, config).expect("write");
        let agent = client(&env, Some(own)).await;
        let again = json!({ "task": "x", "to": "codex", "wait_seconds": 0 });
        let (text, err) = call(&agent, "delegate_task", again).await;
        assert!(err && text.contains("switched this off"), "{text}");
        agent.cancel().await.expect("closed");
    });
}
