// SPDX-License-Identifier: GPL-3.0-or-later
//! TermOS's MCP server (D-094): whatever lines a client sends, in whichever
//! version of MCP, each gets at most one message, which is JSON on a line of
//! its own, and handling them never panics. The end of the lines ends the
//! server, also while calls wait.
#![no_main]

use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use serde_json::{Value, json};
use termos_ai::mcp_server::{Answer, Context, Control, Server};
use termos_core::config::agents::AgentsConfig;

/// A TermOS that answers every call at once, except waits for the odd panes:
/// those never end.
struct Echo;

impl Control for Echo {
    fn call<'a>(&'a self, method: &'a str, params: Value, _limit: Duration) -> Answer<'a> {
        Box::pin(async move {
            match method {
                "pane.list" => Ok(json!([{ "id": 1 }, { "id": 2 }])),
                "pane.read" => Ok(json!({ "lines": [params.to_string()] })),
                "pane.open" => Ok(json!({ "pane": 3, "run": "abcd2345" })),
                "pane.wait" if params["pane"].as_u64().is_some_and(|p| p % 2 == 1) => {
                    std::future::pending().await
                }
                "pane.wait" => Ok(json!({ "state": params["for"], "line": params.to_string() })),
                _ => Ok(json!({})),
            }
        })
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let mut server = Server::new(
        Box::new(Echo),
        Context {
            pane: Some(2),
            session: None,
            cwd: std::env::temp_dir(),
        },
        &AgentsConfig::default(),
        None,
        None,
    );
    let mut out = Vec::new();
    let input = std::io::Cursor::new(text.to_owned().into_bytes());
    server.serve(input, &mut out).expect("nothing to fail at");
    let out = String::from_utf8(out).expect("text");
    let messages: Vec<&str> = out.lines().collect();
    assert!(messages.len() <= text.lines().count(), "{out}");
    for m in messages {
        assert!(serde_json::from_str::<Value>(m).is_ok(), "{m}");
    }
});
