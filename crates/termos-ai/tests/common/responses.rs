// SPDX-License-Identifier: GPL-3.0-or-later
//! OpenAI's Responses API as its published specification has it: what it
//! refuses in a request, and the events of a reply.

#![allow(dead_code)]

use serde_json::{Value, json};

use super::Answer;

/// The error the API answers a request with, if it would refuse it.
pub fn refusal(body: &Value) -> Option<Answer> {
    let no = |message: String, param: &str, code: Value| {
        let error = json!({"message": message, "type": "invalid_request_error", "param": param, "code": code});
        Some(Answer::Json(400, json!({"error": error}).to_string()))
    };
    let text = |v: &Value, field: &str| v[field].as_str().unwrap_or_default().to_owned();
    for (field, _) in body.as_object().into_iter().flatten() {
        let known = [
            "model",
            "input",
            "stream",
            "store",
            "reasoning",
            "max_output_tokens",
            "tools",
            "tool_choice",
        ];
        if !known.contains(&field.as_str()) {
            let message = format!("Unknown parameter: '{field}'.");
            return no(message, field, json!("unknown_parameter"));
        }
    }
    if body["store"] != false || body["stream"] != true {
        return no("Kept, or not streamed.".into(), "store", Value::Null);
    }
    for t in body["tools"].as_array().into_iter().flatten() {
        if t["type"] != "function" || t["name"].as_str().is_none() || t["strict"] != false {
            return no(format!("Invalid tool: {t}"), "tools", Value::Null);
        }
    }
    let items = body["input"].as_array().cloned().unwrap_or_default();
    let of_a_reply = |i: Option<&Value>| {
        i.is_some_and(|i| {
            ["reasoning", "function_call"].contains(&text(i, "type").as_str())
                || i["role"] == "assistant"
        })
    };
    let mut open: Vec<String> = Vec::new();
    // Whether the reply an item belongs to has reasoning in it.
    let mut thought = false;
    for (n, item) in items.iter().enumerate() {
        let id = text(item, "id");
        thought &= of_a_reply(Some(item));
        let wrong = match text(item, "type").as_str() {
            // Not OpenAI, but llama-server.
            "" if item["role"] == "assistant" => Some("Cannot determine type of 'item'".to_owned()),
            "" | "message" => {
                let role = text(item, "role");
                let roles = ["developer", "system", "user", "assistant"];
                (!roles.contains(&role.as_str()) || item["content"].is_null())
                    .then(|| format!("Invalid value: 'input[{n}]'."))
            }
            "reasoning" if text(item, "encrypted_content").is_empty() => Some(format!(
                "Item with id '{id}' not found. Items are not persisted when `store` is set to false."
            )),
            "reasoning" => {
                thought = true;
                (!of_a_reply(items.get(n + 1))).then(|| {
                    format!("Item '{id}' of type 'reasoning' was provided without its required following item.")
                })
            }
            "function_call" => {
                open.push(text(item, "call_id"));
                // These tests call one that came with reasoning so.
                (id.starts_with("fc_thought") && !thought).then(|| {
                    format!("Item '{id}' of type 'function_call' was provided without its required 'reasoning' item.")
                })
            }
            "function_call_output" => {
                let call = text(item, "call_id");
                let asked = open.iter().position(|o| *o == call);
                if let Some(at) = asked {
                    open.remove(at);
                }
                asked.is_none().then(|| {
                    format!("No tool call found for function call output with call_id {call}.")
                })
            }
            other => Some(format!("Invalid value: '{other}'.")),
        };
        if let Some(message) = wrong {
            return no(message, "input", Value::Null);
        }
    }
    if let Some(id) = open.first() {
        let message = format!("No tool output found for function call {id}.");
        return no(message, "input", Value::Null);
    }
    None
}

/// The outputs of tools in a request.
pub fn outputs(body: &Value) -> Vec<String> {
    let items = body["input"].as_array().into_iter().flatten();
    items
        .filter(|i| i["type"] == "function_call_output")
        .filter_map(|i| i["output"].as_str().map(str::to_owned))
        .collect()
}

pub fn reasoning(id: &str, summary: &str) -> Value {
    let mut parts = Vec::new();
    if !summary.is_empty() {
        parts.push(json!({"type": "summary_text", "text": summary}));
    }
    json!({"type": "reasoning", "id": id, "summary": parts, "encrypted_content": format!("sealed-{id}")})
}

pub fn message(id: &str, text: &str) -> Value {
    json!({"type": "message", "id": id, "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": [], "logprobs": []}]})
}

pub fn call(id: &str, call_id: &str, name: &str, arguments: &Value) -> Value {
    json!({"type": "function_call", "id": id, "call_id": call_id, "name": name,
        "arguments": arguments.to_string(), "status": "completed"})
}

/// The events of a reply made of `items`: `input` tokens in (a quarter of them
/// from the cache, a quarter into it), `output` out.
pub fn events(items: &[Value], input: u64, output: u64) -> Vec<Value> {
    let part = input / 4;
    let usage = json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": part, "cache_write_tokens": part},
        "output_tokens": output,
        "output_tokens_details": {"reasoning_tokens": output / 2},
        "total_tokens": input + output,
    });
    let mut out = vec![
        json!({"type": "response.created", "response": {"id": "resp", "status": "in_progress"}}),
    ];
    for (at, item) in items.iter().enumerate() {
        let mut begun = item.clone();
        for (field, empty) in [
            ("content", json!([])),
            ("summary", json!([])),
            ("arguments", json!("")),
        ] {
            if !begun[field].is_null() {
                begun[field] = empty;
            }
        }
        out.push(json!({"type": "response.output_item.added", "output_index": at, "item": begun}));
        let mut pieces = |kind: &str, text: &str| {
            for piece in text.split_inclusive(' ') {
                out.push(
                    json!({"type": kind, "output_index": at, "item_id": item["id"],
                    "content_index": 0, "summary_index": 0, "delta": piece}),
                );
            }
        };
        if let Some(text) = item["content"][0]["text"].as_str() {
            pieces("response.output_text.delta", text);
        }
        if let Some(text) = item["summary"][0]["text"].as_str() {
            pieces("response.reasoning_summary_text.delta", text);
        }
        if let Some(text) = item["arguments"].as_str() {
            pieces("response.function_call_arguments.delta", text);
        }
        out.push(json!({"type": "response.output_item.done", "output_index": at, "item": item}));
    }
    out.push(
        json!({"type": "response.completed", "response": {"id": "resp", "status": "completed",
        "error": null, "incomplete_details": null, "output": items, "usage": usage}}),
    );
    out
}

/// Events as a stream.
pub fn stream(events: &[Value]) -> Answer {
    let one = |e: &Value| {
        format!(
            "event: {}\ndata: {e}\n\n",
            e["type"].as_str().unwrap_or("message")
        )
    };
    Answer::Stream(events.iter().map(one).collect())
}

/// A reply made of `items`.
pub fn reply(items: &[Value]) -> Answer {
    stream(&events(items, 40, 8))
}
