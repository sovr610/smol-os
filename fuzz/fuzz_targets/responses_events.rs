// SPDX-License-Identifier: GPL-3.0-or-later
//! A stream of OpenAI's Responses API, whatever is in it: read without
//! panicking, and what is kept of it can be sent back.
#![no_main]

use std::collections::BTreeSet;
use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use serde_json::Value;
use termos_ai::provider::responses::{read, sent};
use termos_ai::provider::{Block, ChatRequest, Message, Role};

fuzz_target!(|data: &[u8]| {
    let Ok(reply) = read(data, &mut |_| {}) else {
        return;
    };
    let mut calls = BTreeSet::new();
    let mut results = Vec::new();
    for b in &reply.message.content {
        if let Block::ToolUse { id, .. } = b {
            assert!(!id.is_empty() && calls.insert(id.clone()), "{id:?}");
            results.push(Block::ToolResult {
                tool_use_id: id.clone(),
                content: "done".into(),
                is_error: false,
            });
        }
    }
    assert!(reply.bad_inputs.iter().all(|(id, _)| calls.contains(id)));
    // Twice, as a server without ids of its own would have it.
    let turn = [
        Message::user_text("go on"),
        reply.message.clone(),
        Message {
            role: Role::User,
            content: results,
        },
    ];
    let whole = |b: &Block| matches!(b, Block::Opaque { .. });
    let times = if reply.message.content.iter().any(whole) { 1 } else { 2 };
    let req = ChatRequest {
        messages: Arc::new(turn.iter().cycle().take(3 * times).cloned().collect()),
        ..ChatRequest::default()
    };
    // Every call has its result, by an id that is there once.
    let items = sent(&req);
    let ids = |kind: &str| -> Vec<&Value> {
        let of = items.iter().filter(|i| i["type"] == kind);
        of.map(|i| &i["call_id"]).collect()
    };
    let (asked, answered) = (ids("function_call"), ids("function_call_output"));
    assert_eq!(asked, answered);
    assert_eq!(asked.len(), times * calls.len());
    let once: BTreeSet<String> = asked.iter().map(ToString::to_string).collect();
    assert_eq!(once.len(), asked.len());
});
