// SPDX-License-Identifier: GPL-3.0-or-later
//! Stand-ins for servers whose models take only so much: they count what they
//! are sent, refuse what is too long as the real ones do, and check what those
//! check: a result for each call, no empty message, thinking that still fits
//! what was before it. And the agent's side of a test with them.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use secrecy::SecretString;
use serde_json::{Value, json};
use termos_ai::agent::{self, Input, Item, Launch, Phase, SecretSlot};
use termos_ai::audit;
use termos_ai::history::{self, Saved};
use termos_ai::secrets::{Backend, SecretStore};
use termos_ai::tools::Headless;
use termos_core::config::agents::{AgentsConfig, ProviderConfig, ProviderKind, SecretRef};
use termos_core::paths::Paths;

use super::{Answer, MockServer, Recorded, responses};

pub const MODEL: &str = "fixture-coder";
pub const LEFT_OUT: &str = "[Left out by TermOS to save room: ";

/// What a stand-in's model does when it has seen so many results.
pub type Plan = dyn Fn(usize) -> Step + Send + Sync;

pub type Next = dyn Fn(&[&str]) -> Option<(&'static str, Value)> + Send + Sync;

/// The next step by what a request says, for work that goes on when results are
/// gone: it can only be done by who still knows what it needs.
pub type ByBody = dyn Fn(&Value) -> Option<Step> + Send + Sync;

pub enum Step {
    /// Calls these tools, all in one answer.
    Call(Vec<(&'static str, Value)>),
    Say(&'static str),
    /// Says this and calls these.
    Both(String, Vec<(&'static str, Value)>),
    /// The answer is cut off here.
    Cut(String),
}

impl Step {
    fn parts(self) -> (String, Vec<(&'static str, Value)>) {
        match self {
            Self::Call(calls) => (String::new(), calls),
            Self::Say(text) => (text.into(), Vec::new()),
            Self::Both(text, calls) => (text, calls),
            Self::Cut(text) => (text, Vec::new()),
        }
    }

    /// The bytes of what it writes, where a test is about them.
    fn size(&self) -> usize {
        match self {
            Self::Call(_) | Self::Say(_) => 0,
            Self::Cut(text) => text.len(),
            Self::Both(text, calls) => {
                let args = calls.iter().map(|c| c.1.to_string().len());
                text.len() + args.sum::<usize>()
            }
        }
    }
}

/// How a request for notes ends.
const TASK: &str = "[From TermOS, not from the user.]";

/// The messages of a request, of any API.
pub fn all_messages(body: &Value) -> &Vec<Value> {
    let of = |field: &str| body[field].as_array();
    of("messages").or_else(|| of("input")).expect("messages")
}

/// Whether it asks the model for notes.
pub fn asks_for_notes(body: &Value) -> bool {
    let last = all_messages(body).last();
    last.is_some_and(|m| m.to_string().contains(TASK))
}

/// Answers a request for notes with those of the `facts` it has, as a good
/// model would.
pub fn summariser(facts: &'static [&'static str]) -> impl Fn(&Value) -> Option<Step> + Send + Sync {
    move |body| {
        asks_for_notes(body).then(|| {
            let all = Value::from(all_messages(body).clone()).to_string();
            let known = facts.iter().filter(|f| all.contains(**f));
            let known: Vec<&str> = known.copied().collect();
            Step::Both(
                format!(
                    "Goal: all the files.\n\n**Decisions:** {}\n\n## Next step\nthe next file",
                    known.join(" ")
                ),
                Vec::new(),
            )
        })
    }
}

/// Which file comes next: the last one that a request speaks of, and one.
pub fn next_file(body: &Value) -> usize {
    let all = Value::from(all_messages(body).clone()).to_string();
    let named = all.split("made").skip(1).filter_map(|rest| {
        let (n, _) = rest.split_once(".txt")?;
        n.parse::<usize>().ok()
    });
    named.max().map_or(0, |n| n + 1)
}

/// Writes `files` files of `size` bytes, one in each round. It says at first
/// what it has decided, and stops where one of the `facts` is missing.
pub fn writer(
    files: usize,
    size: usize,
    decision: &'static str,
    facts: &'static [&'static str],
) -> impl Fn(&Value) -> Option<Step> + Send + Sync {
    move |body| {
        if asks_for_notes(body) {
            return None;
        }
        let next = next_file(body);
        let all = Value::from(all_messages(body).clone()).to_string();
        if let Some(gone) = facts.iter().find(|f| next > 0 && !all.contains(**f)) {
            return Some(Step::Both(format!("I do not know: {gone}"), Vec::new()));
        }
        if next >= files {
            return Some(Step::Say("All written."));
        }
        let text = format!("file {next}: let value = compute(a, b);\n");
        let text = text.repeat(size / text.len());
        let args = json!({"path": format!("made{next}.txt"), "content": text});
        let says = if next == 0 {
            decision.to_owned()
        } else {
            String::new()
        };
        Some(Step::Both(says, vec![("write_file", args)]))
    }
}

pub fn read(path: String) -> (&'static str, Value) {
    ("read_file", json!({ "path": path }))
}

/// Reads `files` files, one in each round, then says so.
pub fn reader(files: usize) -> impl Fn(usize) -> Step + Send + Sync {
    move |seen| {
        if seen < files {
            Step::Call(vec![read(format!("f{seen}.txt"))])
        } else {
            Step::Say("All read.")
        }
    }
}

#[derive(Default)]
pub struct Seen {
    pub refused: AtomicUsize,
    /// The longest request that was taken.
    pub longest: AtomicUsize,
    /// Of the last one.
    pub cleared: AtomicUsize,
    pub dropped: AtomicUsize,
}

impl Seen {
    pub fn refused(&self) -> usize {
        self.refused.load(Ordering::SeqCst)
    }
}

/// So many bytes a token, as a real tokenizer has them of code.
pub fn count(v: &Value, per: f64) -> usize {
    count_bytes(v.to_string().len(), per)
}

fn count_bytes(bytes: usize, per: f64) -> usize {
    (bytes as f64 / per) as usize
}

/// Events with any characters in them, as the server writes pieces of bytes.
fn stream(events: &[String]) -> Answer {
    let bytes = events.iter().map(|e| super::as_latin1(e.as_bytes()));
    Answer::Stream(bytes.collect())
}

pub fn error(status: u16, message: &str) -> Answer {
    Answer::Json(status, json!({"error": {"message": message}}).to_string())
}

// ---------------------------------------------------------------------
// Chat Completions

#[derive(Clone, Copy, PartialEq)]
pub enum Refuses {
    /// As llama.cpp does.
    InFull,
    /// With a 200 first (OpenRouter).
    InTheStream,
    /// Without a number.
    InWords,
    /// It counts the room for the reply too (vLLM).
    WithTheReply,
}

pub struct Chat {
    pub window: usize,
    /// Whether the list of models says it.
    pub listed: bool,
    pub per: f64,
    pub refuses: Refuses,
    pub plan: Box<Plan>,
    /// Goes before the plan: the next call, by what the ones before it gave.
    pub next: Option<Box<Next>>,
    /// Reasoning in each answer, in bytes.
    pub thinks: usize,
    /// The most tokens it reads, and counts, of what it takes (Ollama).
    pub reads: usize,
    /// Goes before all the others.
    pub by_body: Vec<Box<ByBody>>,
}

impl Chat {
    pub fn new(window: usize, plan: impl Fn(usize) -> Step + Send + Sync + 'static) -> Self {
        Self {
            window,
            listed: true,
            per: 3.8,
            refuses: Refuses::InFull,
            plan: Box::new(plan),
            next: None,
            thinks: 0,
            reads: usize::MAX,
            by_body: Vec::new(),
        }
    }

    pub fn answer(&self, req: &Recorded, seen: &Seen) -> Answer {
        if req.path.ends_with("/models") {
            let context = self.listed.then_some(self.window);
            let list = json!({"data": [{"id": MODEL, "context_length": context}]});
            return Answer::Json(200, list.to_string());
        }
        let body = req.json();
        if let Some(wrong) = malformed_chat(&body["messages"]) {
            return error(400, &format!("malformed: {wrong}"));
        }
        let sent = count(&body["messages"], self.per) + count(&body["tools"], self.per);
        let reply = body["max_tokens"].as_u64().unwrap_or(0) as usize;
        let whole = if self.refuses == Refuses::WithTheReply {
            sent + reply
        } else {
            sent
        };
        if whole > self.window {
            seen.refused.fetch_add(1, Ordering::SeqCst);
            let (limit, words) = (self.window, "exceeds the available context size");
            return match self.refuses {
                Refuses::InFull => Answer::Json(400, json!({"error": {
                    "code": 400, "type": "exceed_context_size_error",
                    "message": format!("request ({sent} tokens) {words} ({limit} tokens), try increasing it"),
                    "n_prompt_tokens": sent, "n_ctx": limit}}).to_string()),
                Refuses::InTheStream => Answer::Stream(vec![
                    ": waiting\n\n".into(),
                    format!("data: {}\n\n", json!({"error": {"code": 400,
                        "message": format!("This endpoint's maximum context length is {limit} tokens. However, you requested about {sent} tokens"),
                        "metadata": {"error_type": "context_length_exceeded"}}})),
                ]),
                Refuses::InWords => error(400, "prompt is too long"),
                Refuses::WithTheReply => error(400, &format!(
                    "This model's maximum context length is {limit} tokens. However, you requested {whole} tokens ({sent} in the messages, {reply} in the completion)")),
            };
        }
        seen.longest.fetch_max(sent, Ordering::SeqCst);
        let all = messages(&body).iter().filter(|m| m["role"] == "tool");
        let all: Vec<&str> = all.filter_map(|m| m["content"].as_str()).collect();
        let results = all.len();
        let call = self.next.as_ref().and_then(|next| next(&all));
        let mut events = Vec::new();
        let mut delta = |d: Value, finish: Option<&str>| {
            let v = json!({"choices": [{"index": 0, "delta": d, "finish_reason": finish}]});
            events.push(format!("data: {v}\n\n"));
        };
        let mut wrote = 20;
        if self.thinks > 0 {
            delta(
                json!({"reasoning_content": "hm ".repeat(self.thinks / 3)}),
                None,
            );
            wrote += (self.thinks as f64 / self.per) as usize;
        }
        let step = self.by_body.iter().find_map(|next| next(&body));
        let step = step.or_else(|| call.map(|c| Step::Call(vec![c])));
        let step = step.unwrap_or_else(|| (self.plan)(results));
        wrote += (step.size() as f64 / self.per) as usize;
        let cut = matches!(step, Step::Cut(_));
        let (text, calls) = step.parts();
        if !text.is_empty() || calls.is_empty() {
            delta(json!({ "content": text }), None);
        }
        for (n, (name, args)) in calls.iter().enumerate() {
            delta(
                json!({"tool_calls": [{"index": n, "id": format!("c{results}-{n}"),
                "function": {"name": name, "arguments": args.to_string()}}]}),
                None,
            );
        }
        let ends = if cut {
            "length"
        } else if calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        delta(json!({}), Some(ends));
        let usage = json!({"choices": [], "usage": {"prompt_tokens": sent.min(self.reads), "completion_tokens": wrote}});
        events.push(format!("data: {usage}\n\n"));
        events.push("data: [DONE]\n\n".into());
        stream(&events)
    }

    pub fn start(self) -> (MockServer, Arc<Seen>) {
        let seen = Arc::new(Seen::default());
        let of_it = Arc::clone(&seen);
        let server = MockServer::start_on_thread(move |req| self.answer(req, &of_it));
        (server, seen)
    }
}

/// What strict servers refuse.
pub fn malformed_chat(messages: &Value) -> Option<String> {
    let mut open: Vec<&str> = Vec::new();
    let mut before = "";
    for m in messages.as_array()? {
        let role = m["role"].as_str()?;
        // The templates of some models.
        if std::mem::replace(&mut before, role) == role && role != "tool" {
            return Some(format!("{role} twice in a row"));
        }
        if role == "tool" {
            let id = m["tool_call_id"].as_str()?;
            let Some(at) = open.iter().position(|o| *o == id) else {
                return Some(format!("a result without a call: {id}"));
            };
            open.remove(at);
            continue;
        }
        if !open.is_empty() {
            return Some(format!("calls without a result: {open:?}"));
        }
        let calls = m["tool_calls"].as_array();
        if calls.is_none() && m["content"].as_str().is_none_or(str::is_empty) {
            return Some(format!("an empty {role} message"));
        }
        open = calls
            .into_iter()
            .flatten()
            .filter_map(|c| c["id"].as_str())
            .collect();
    }
    None
}

// ---------------------------------------------------------------------
// Anthropic's Messages API

pub struct Anthropic {
    pub window: usize,
    pub listed: bool,
    /// Knows `context_management`, or says that it does not.
    pub clears: bool,
    /// Knows `thinking.block_binding`.
    pub binds: bool,
    pub plan: Box<Plan>,
    /// Goes before it.
    pub by_body: Vec<Box<ByBody>>,
}

pub const CLEARING: &str = "context-management-2025-06-27";
pub const BINDING: &str = "thinking-binding-controls-2026-08-01";

impl Anthropic {
    pub fn new(window: usize, plan: impl Fn(usize) -> Step + Send + Sync + 'static) -> Self {
        Self {
            window,
            listed: true,
            clears: true,
            binds: true,
            plan: Box::new(plan),
            by_body: Vec::new(),
        }
    }

    pub fn answer(&self, req: &Recorded, seen: &Seen) -> Answer {
        if req.path.contains("/models") {
            let context = self.listed.then_some(self.window);
            let list =
                json!({"data": [{"id": MODEL, "max_input_tokens": context}], "has_more": false});
            return Answer::Json(200, list.to_string());
        }
        let refuse = |message: &str| {
            Answer::Json(400, json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}}).to_string())
        };
        let body = req.json();
        let betas: Vec<&str> = req
            .header("anthropic-beta")
            .unwrap_or_default()
            .split(',')
            .collect();
        let edit = &body["context_management"]["edits"][0];
        if !edit.is_null() && !(self.clears && betas.contains(&CLEARING)) {
            return refuse("context_management: Extra inputs are not permitted");
        }
        let binding = &body["thinking"]["block_binding"]["prefix_mismatch_behavior"];
        if !binding.is_null() && !(self.binds && betas.contains(&BINDING)) {
            return refuse("thinking.adaptive.block_binding: Extra inputs are not permitted");
        }
        if let Some(wrong) = malformed_anthropic(&body["messages"]) {
            return refuse(&format!("malformed: {wrong}"));
        }
        let mut messages = body["messages"].as_array().cloned().unwrap_or_default();
        // Each piece of thinking against what was before it.
        let mut before = None;
        let mut dropped = Vec::new();
        for (i, m) in messages.iter().enumerate() {
            for (n, b) in m["content"].as_array().into_iter().flatten().enumerate() {
                if b["type"] != "thinking" {
                    continue;
                }
                let is = b["signature"].as_str().map(str::to_owned);
                let fits = is.as_deref().is_some_and(|is| {
                    let now = sign(&body, i, before.as_deref());
                    // The oldest can be missing, but none in between.
                    is == now || before.is_none() && is.split('-').next() == now.split('-').next()
                });
                if !fits {
                    if binding != "drop_block" {
                        return refuse(&format!(
                            "messages.{i}.content.{n}: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block."
                        ));
                    }
                    dropped.push((i, n));
                    continue;
                }
                before = is;
            }
        }
        seen.dropped.store(dropped.len(), Ordering::SeqCst);
        for (i, n) in dropped.into_iter().rev() {
            messages[i]["content"]
                .as_array_mut()
                .expect("content")
                .remove(n);
        }
        let results = messages
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten());
        let results = results.filter(|b| b["type"] == "tool_result").count();
        let size = |messages: &Vec<Value>| {
            count(&json!(messages), 3.8) + count(&body["tools"], 3.8) + count(&body["system"], 3.8)
        };
        // Old results go, as the document on context editing says.
        let whole = size(&messages);
        let at = |field: &str| edit[field]["value"].as_u64().unwrap_or(0) as usize;
        let mut cleared = 0;
        if !edit.is_null() && whole > at("trigger") {
            let mut fewer = messages.clone();
            let old = fewer
                .iter_mut()
                .flat_map(|m| m["content"].as_array_mut().into_iter().flatten());
            let old = old.filter(|b| b["type"] == "tool_result");
            for b in old.take(results.saturating_sub(at("keep"))) {
                b["content"] = json!("[cleared]");
                cleared += 1;
            }
            if whole - size(&fewer) >= at("clear_at_least") {
                messages = fewer;
            } else {
                cleared = 0;
            }
        }
        let sent = size(&messages);
        if sent > self.window {
            seen.refused.fetch_add(1, Ordering::SeqCst);
            return refuse(&format!(
                "prompt is too long: {sent} tokens > {} maximum",
                self.window
            ));
        }
        seen.longest.fetch_max(sent, Ordering::SeqCst);
        seen.cleared.store(cleared, Ordering::SeqCst);

        let mut events = vec![
            json!({"type": "message_start", "message": {"usage": {"input_tokens": sent, "output_tokens": 1}}}),
        ];
        let mut index = 0;
        let mut block = |start: Value, delta: Vec<Value>| {
            events.push(
                json!({"type": "content_block_start", "index": index, "content_block": start}),
            );
            for d in delta {
                events.push(json!({"type": "content_block_delta", "index": index, "delta": d}));
            }
            events.push(json!({"type": "content_block_stop", "index": index}));
            index += 1;
        };
        let signature = sign(
            &body,
            body["messages"].as_array().map_or(0, Vec::len),
            before.as_deref(),
        );
        block(
            json!({"type": "thinking", "thinking": "", "signature": ""}),
            vec![json!({"type": "signature_delta", "signature": signature})],
        );
        let step = self.by_body.iter().find_map(|next| next(&body));
        let step = step.unwrap_or_else(|| (self.plan)(results));
        let wrote = 40 + count_bytes(step.size(), 3.8);
        let cut = matches!(step, Step::Cut(_));
        let (text, calls) = step.parts();
        if !text.is_empty() || calls.is_empty() {
            block(
                json!({"type": "text", "text": ""}),
                vec![json!({"type": "text_delta", "text": text})],
            );
        }
        for (n, (name, args)) in calls.iter().enumerate() {
            block(
                json!({"type": "tool_use", "id": format!("t{results}-{n}"), "name": name, "input": {}}),
                vec![json!({"type": "input_json_delta", "partial_json": args.to_string()})],
            );
        }
        let stop = if cut {
            "max_tokens"
        } else if calls.is_empty() {
            "end_turn"
        } else {
            "tool_use"
        };
        let mut end = json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": wrote}});
        if !edit.is_null() {
            let applied = json!([{"type": "clear_tool_uses_20250919", "cleared_tool_uses": cleared, "cleared_input_tokens": whole - sent}]);
            end["context_management"] =
                json!({"applied_edits": if cleared > 0 { applied } else { json!([]) }});
        }
        events.push(end);
        events.push(json!({"type": "message_stop"}));
        let event = |e: &Value| {
            format!(
                "event: {}\ndata: {e}\n\n",
                e["type"].as_str().unwrap_or_default()
            )
        };
        stream(&events.iter().map(event).collect::<Vec<_>>())
    }

    pub fn start(self) -> (MockServer, Arc<Seen>) {
        let seen = Arc::new(Seen::default());
        let of_it = Arc::clone(&seen);
        let server = MockServer::start_on_thread(move |req| self.answer(req, &of_it));
        (server, seen)
    }
}

/// What thinking in the message `at` is bound to: everything before it, and
/// the thinking before it.
pub fn sign(body: &Value, at: usize, before: Option<&str>) -> String {
    let hash = |s: &str| {
        let mut h = DefaultHasher::new();
        s.hash(&mut h);
        h.finish()
    };
    let mut all = format!("{}{}", body["system"], body["tools"]);
    let messages = body["messages"].as_array().into_iter().flatten().take(at);
    for b in messages.flat_map(|m| m["content"].as_array().into_iter().flatten()) {
        if b["type"] != "thinking" {
            all.push_str(&b.to_string());
        }
    }
    format!(
        "sig{:016x}-{:08x}",
        hash(&all),
        hash(before.unwrap_or_default())
    )
}

pub fn malformed_anthropic(messages: &Value) -> Option<String> {
    let mut open: Vec<&str> = Vec::new();
    for m in messages.as_array()? {
        let content = m["content"].as_array()?;
        if content.is_empty() {
            return Some("an empty message".into());
        }
        let blank = |b: &&Value| {
            b["type"] == "text" && b["text"].as_str().is_none_or(|t| t.trim().is_empty())
        };
        if content.iter().any(|b| blank(&b)) {
            return Some("a text without text".into());
        }
        if content.iter().all(|b| b["type"] == "thinking") {
            return Some("a message of thinking alone".into());
        }
        let results: Vec<&str> = content
            .iter()
            .filter_map(|b| b["tool_use_id"].as_str())
            .collect();
        if results != open {
            return Some(format!("calls {open:?}, results {results:?}"));
        }
        open = content
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(|b| b["id"].as_str())
            .collect();
    }
    None
}

// ---------------------------------------------------------------------
// OpenAI's Responses API

/// One whose model takes only so much. Reasoning after a changed beginning is
/// left out by the server, not refused, as its specification says.
pub struct Responses {
    pub window: usize,
    pub by_body: Vec<Box<ByBody>>,
}

impl Responses {
    pub fn answer(&self, req: &Recorded, seen: &Seen) -> Answer {
        if req.path.ends_with("/models") {
            let list = json!({"data": [{"id": MODEL, "context_length": self.window}]});
            return Answer::Json(200, list.to_string());
        }
        let body = req.json();
        if let Some(refused) = responses::refusal(&body) {
            return refused;
        }
        let sent = count(&body["input"], 3.8) + count(&body["tools"], 3.8);
        if sent > self.window {
            seen.refused.fetch_add(1, Ordering::SeqCst);
            let error = json!({"type": "response.failed", "response": {"id": "resp",
                "status": "failed", "usage": null, "error": {"type": "invalid_request_error",
                "code": "context_length_exceeded",
                "message": "Your input exceeds the context window of this model."}}});
            return responses::stream(&[error]);
        }
        seen.longest.fetch_max(sent, Ordering::SeqCst);
        let step = self.by_body.iter().find_map(|next| next(&body));
        let step = step.expect("a step");
        let wrote = 40 + count_bytes(step.size(), 3.8);
        let (text, calls) = step.parts();
        let n = all_messages(&body).len();
        let mut items = vec![responses::reasoning(&format!("rs_{n}"), "")];
        if !text.is_empty() {
            items.push(responses::message(&format!("msg_{n}"), &text));
        }
        for (i, (name, args)) in calls.iter().enumerate() {
            let id = format!("fc_thought{n}-{i}");
            items.push(responses::call(&id, &format!("call{n}-{i}"), name, args));
        }
        let (sent, wrote) = (sent as u64, wrote as u64);
        // At once: a file has a thousand of them, and each takes its time.
        match responses::stream(&responses::events(&items, sent, wrote)) {
            Answer::Stream(events) => Answer::Stream(vec![events.concat()]),
            other => other,
        }
    }

    pub fn start(self) -> (MockServer, Arc<Seen>) {
        let seen = Arc::new(Seen::default());
        let of_it = Arc::clone(&seen);
        let server = MockServer::start_on_thread(move |req| self.answer(req, &of_it));
        (server, seen)
    }
}

// ---------------------------------------------------------------------
// The agent's side

/// A project with files `f0.txt`… of so many bytes, each with its number in
/// every line.
pub fn project(dir: &Path, files: usize, size: usize) {
    let ws = dir.join("project");
    std::fs::create_dir_all(&ws).expect("ws");
    for n in 0..files {
        let mut text = String::new();
        let mut line = 1;
        while text.len() < size {
            text.push_str(&format!(
                "file {n} line {line}: let value = compute(a, b);\n"
            ));
            line += 1;
        }
        std::fs::write(ws.join(format!("f{n}.txt")), text).expect("write");
    }
}

pub fn launch(dir: &Path, base: &str, kind: ProviderKind) -> Launch {
    let paths = Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    };
    let file = termos_ai::secrets::file_path(&paths.data_dir);
    let there = file.exists();
    let store = SecretStore::with_backend(Backend::File, file).with_work_factor(2);
    let pass = || SecretString::from("pass".to_owned());
    if there {
        store.unlock(pass()).expect("unlock");
    } else {
        store.create(pass()).expect("create");
        store
            .set("lab", SecretString::from("sk-fixture".to_owned()))
            .expect("set");
    }
    let mut agents = AgentsConfig::default();
    let base = match kind {
        ProviderKind::Anthropic => base.to_owned(),
        _ => format!("{base}/v1"),
    };
    agents.providers.insert(
        "lab".into(),
        ProviderConfig {
            base_url: Some(base),
            key: Some(SecretRef::parse("keyring:lab").expect("ref")),
            ..ProviderConfig::new(kind)
        },
    );
    Launch {
        agents,
        secrets: Arc::new(SecretSlot::with(store)),
        journal: None,
        paths,
        profile: "default".into(),
        workspace: dir.join("project"),
        resume: None,
        helper: None,
        config_file: None,
        home: Some(dir.join("home")),
        record_dir: None,
        list: None,
        provider: None,
        model: Some(MODEL.into()),
        headless: Headless::Off,
        turns: None,
        rules: None,
        skills: Vec::new(),
    }
}

pub fn ask(launch: Launch, prompt: &str) -> Result<agent::Answer, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        // One that waits for an answer nobody gives would wait for good.
        let asked = agent::ask(launch, prompt.into(), |_| {});
        let ends = tokio::time::timeout(Duration::from_secs(240), asked);
        ends.await.expect("it ends")
    })
}

/// What the models were asked, in their order.
pub fn asked(server: &MockServer) -> Vec<Value> {
    let all = server.requests();
    let chats = all.iter().filter(|r| r.method == "POST");
    chats.map(Recorded::json).collect()
}

pub fn messages(body: &Value) -> &Vec<Value> {
    body["messages"].as_array().expect("messages")
}

/// The requests that were for the next step, not for notes.
pub fn steps(bodies: &[Value]) -> Vec<Value> {
    let steps = bodies.iter().filter(|b| !asks_for_notes(b));
    steps.cloned().collect()
}

/// How often a request did not go on with the one before it, word for word:
/// each time the provider has to read it again.
pub fn rewrites(bodies: &[Value]) -> usize {
    let goes_on = |w: &&[Value]| {
        let (was, is) = (all_messages(&w[0]), all_messages(&w[1]));
        is.len() >= was.len() && is[..was.len()] == was[..]
    };
    bodies.windows(2).filter(|w| !goes_on(w)).count()
}

pub fn wait_until(handle: &agent::Handle, what: &str, f: impl Fn(&agent::View) -> bool) {
    let start = Instant::now();
    loop {
        {
            let v = handle.view.lock().expect("view");
            if f(&v) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timed out waiting for {what}: {:?} {:?}",
                v.phase,
                v.items
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sends `text` and waits until its turn is over.
pub fn say(handle: &agent::Handle, text: &str) {
    handle.send(Input::Send(text.into()));
    wait_until(handle, "the turn to begin", |v| {
        v.items
            .iter()
            .any(|i| matches!(i, Item::User(t) if t == text))
    });
    wait_until(handle, "its end", |v| v.phase == Phase::Ready);
}

/// Closes the session and waits until it has saved the conversation.
pub fn close(handle: &agent::Handle, state: &Path) -> Saved {
    let id = handle.view.lock().expect("view").session_id.clone();
    handle.send(Input::Close);
    let log = audit::dir(state).join(format!("{id}.jsonl"));
    let ends = |e: &audit::Entry| matches!(&e.event, audit::Event::Note { text } if text.contains("closed"));
    // As often as it was opened.
    let begins = |e: &audit::Entry| matches!(&e.event, audit::Event::Session { .. });
    let start = Instant::now();
    loop {
        let saved = Saved::load(&history::dir(state), &id).expect("saved");
        let all = audit::read(&log).expect("audit");
        if all.iter().filter(|e| ends(e)).count() == all.iter().filter(|e| begins(e)).count()
            && audit::verify_with_head(&log, saved.audit_head.as_deref()).is_ok()
        {
            return saved;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "not closed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn notices(handle: &agent::Handle) -> Vec<String> {
    let v = handle.view.lock().expect("view");
    let said = v.items.iter().filter_map(|i| match i {
        Item::Notice(t) | Item::Error(t) => Some(t.clone()),
        _ => None,
    });
    said.collect()
}
