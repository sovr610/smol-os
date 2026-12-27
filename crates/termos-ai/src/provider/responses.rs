// SPDX-License-Identifier: GPL-3.0-or-later
//! OpenAI's Responses API, streamed (D-151).
//!
//! - OpenAI's current models take tools only here, so its own address always
//!   gets it; `api` in the provider's table says otherwise, for any server
//!   that speaks OpenAI's APIs. The list of models is the one of Chat
//!   Completions.
//! - Nothing is kept on the server (`store: false`): every request has the
//!   whole conversation. What the model gave is kept as it came
//!   ([`Block::Opaque`], [`TAG`]) and sent back unchanged and in order, its
//!   encrypted reasoning too. The text and the calls stand beside it, for
//!   other providers; their turns are sent here as text and calls.
//! - Only `response.completed` ends an answer. The calls of one that was cut
//!   off are not run, and the model is told.
//! - Two things a server can refuse are left out, and the same request is sent
//!   once more: the summary of the reasoning (OpenAI wants to know the
//!   organization first), and earlier reasoning it cannot read (of another
//!   account, model or server).
//! - No sampling parameters and no effort: each model's own default applies.
//!
//! The events are fuzzed by `fuzz/fuzz_targets/responses_events.rs`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::http::for_each_event;
use super::openai::OpenAi;
use super::{
    Api, Block, ChatFuture, ChatRequest, Delta, ErrorKind, Message, ModelInfo, ProviderError,
    Reply, Role, StopReason, Usage, errors, tool_input,
};
use crate::sse::SseParser;

/// Marks what this API gave. Not `openai`: that marks the reasoning of Chat
/// Completions, also in conversations of older versions.
pub(super) const TAG: &str = "openai-responses";

/// The least the API takes for `max_output_tokens`.
const LEAST_OUTPUT: u64 = 16;
/// The longest `call_id` the API takes. Some gateways of other providers put
/// more than a name into it.
const LONGEST_CALL_ID: usize = 64;

pub(super) struct Responses {
    server: OpenAi,
    /// Who says the system prompt. OpenAI's models listen to a `developer`;
    /// other servers do not all know that role.
    system: &'static str,
    refused: Mutex<Refused>,
}

/// What the server would not take, so that it is not sent again.
#[derive(Debug, Clone, Default)]
struct Refused {
    /// The models that give no summary of their reasoning.
    summary: BTreeSet<String>,
    /// Items of earlier replies, by [`name_of`].
    items: BTreeSet<String>,
}

impl Responses {
    pub(super) fn new(server: OpenAi, openais_own: bool) -> Self {
        Self {
            server,
            system: if openais_own { "developer" } else { "system" },
            refused: Mutex::default(),
        }
    }

    fn refused(&self) -> MutexGuard<'_, Refused> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn turn(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<Reply, ProviderError> {
        loop {
            let without = self.refused().clone();
            let mut shown = false;
            let went = {
                let mut on = |d: Delta| {
                    shown = true;
                    on_delta(d);
                };
                self.once(req, &without, &mut on).await
            };
            match went {
                Err(e) if !shown && self.goes_without(req, &without, &e) => {
                    tracing::debug!("responses: sent again without what was refused");
                }
                went => return went,
            }
        }
    }

    async fn once(
        &self,
        req: &ChatRequest,
        without: &Refused,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<Reply, ProviderError> {
        let max_tokens = self.server.max_tokens(req);
        let body = request_body(req, self.system, max_tokens, without);
        let resp = self.server.post("/responses", &body).await?;
        let mut state = StreamState::default();
        for_each_event(resp, |ev| state.event(&ev.event, &ev.data, on_delta)).await?;
        state.finish()
    }

    /// Whether the request that ended in `e` can go without something it was
    /// sent with. That is remembered, so each thing is tried once.
    fn goes_without(&self, req: &ChatRequest, sent: &Refused, e: &ProviderError) -> bool {
        if e.kind != ErrorKind::Request {
            return false;
        }
        let words = e.message.to_lowercase();
        let code = e.code.as_deref().unwrap_or_default();
        let of_earlier_items = code == "invalid_encrypted_content"
            || [
                "encrypted content",
                "encrypted_content",
                "'reasoning'",
                "reasoning item",
                "required following item",
                "items are not persisted",
                // By its number, for a field that is given and not taken.
                "'input[",
                // llama-server, which wants reasoning in words.
                "item['content']",
            ]
            .iter()
            .any(|w| words.contains(w));
        let names: Vec<String> = (req.messages.iter())
            .flat_map(given)
            .filter_map(name_of)
            .filter(|n| !sent.items.contains(*n))
            .map(str::to_owned)
            .collect();
        if of_earlier_items && !names.is_empty() {
            self.refused().items.extend(names);
            return true;
        }
        let of_a_setting = [
            "unsupported_value",
            "unsupported_parameter",
            "unknown_parameter",
        ]
        .contains(&code);
        if !sent.summary.contains(&req.model) && (words.contains("summar") || of_a_setting) {
            self.refused().summary.insert(req.model.clone());
            return true;
        }
        false
    }
}

impl Api for Responses {
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        Box::pin(self.server.list())
    }

    fn takes_back(&self) -> Option<&'static str> {
        Some(TAG)
    }

    fn chat<'a>(
        &'a self,
        req: &'a ChatRequest,
        on_delta: &'a mut (dyn FnMut(Delta) + Send),
    ) -> ChatFuture<'a> {
        Box::pin(self.turn(req, on_delta))
    }
}

fn is(item: &Value, kind: &str) -> bool {
    text_in(item, "type") == kind
}

fn text_in<'a>(item: &'a Value, field: &str) -> &'a str {
    item.get(field).and_then(Value::as_str).unwrap_or_default()
}

/// The items of this API in a message, as they came.
fn given(m: &Message) -> impl Iterator<Item = &Value> {
    m.content.iter().filter_map(|b| match b {
        Block::Opaque { provider, raw, .. } if provider == TAG => Some(raw),
        _ => None,
    })
}

/// What an item is known by: not every server gives ids.
fn name_of(item: &Value) -> Option<&str> {
    ["id", "encrypted_content"]
        .iter()
        .map(|f| text_in(item, f))
        .find(|n| !n.is_empty())
}

/// The request body for a turn, with the system prompt said by `system`.
fn request_body(
    req: &ChatRequest,
    system: &str,
    max_tokens: Option<u64>,
    without: &Refused,
) -> Value {
    let mut body = json!({
        "model": req.model,
        "input": input(req, system, without),
        "stream": true,
        // On is the default, and keeps the conversation for a month.
        "store": false,
    });
    if !without.summary.contains(&req.model) {
        body["reasoning"] = json!({"summary": "auto"});
    }
    if let Some(n) = max_tokens {
        body["max_output_tokens"] = json!(n.max(LEAST_OUTPUT));
    }
    if !req.tools.is_empty() {
        let tools = req.tools.iter().map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.schema,
                // Not said, it is on where the schema allows it, and then the
                // model has to fill in every optional field.
                "strict": false,
            })
        });
        body["tools"] = tools.collect();
        if req.no_calls {
            body["tool_choice"] = json!("none");
        }
    }
    body
}

/// The body of a request to a server that has refused nothing yet.
#[cfg(test)]
pub(super) fn plain_body(req: &ChatRequest) -> Value {
    request_body(req, "developer", None, &Refused::default())
}

fn input(req: &ChatRequest, system: &str, without: &Refused) -> Vec<Value> {
    let mut items = Vec::new();
    if !req.system.is_empty() {
        // `instructions` would stand behind the conversation with some models,
        // and be paid for in full each time.
        items.push(json!({"role": system, "content": req.system}));
    }
    let mut ids = CallIds::default();
    for (n, m) in req.messages.iter().enumerate() {
        match m.role {
            Role::User => {
                for b in &m.content {
                    if let Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } = b
                    {
                        items.push(json!({
                            "type": "function_call_output",
                            "call_id": ids.of(tool_use_id),
                            "output": if *is_error { format!("error: {content}") } else { content.clone() },
                        }));
                    }
                }
                let text = m.text_to_send();
                if !text.is_empty() {
                    items.push(json!({"role": "user", "content": text}));
                }
            }
            Role::Assistant => match given_back(m, without) {
                Some(theirs) => {
                    ids.keep(theirs.iter().map(|i| text_in(i, "call_id")));
                    items.extend(theirs);
                }
                None => {
                    let text = m.text();
                    if !text.is_empty() {
                        items.push(said_before(&text));
                    }
                    let calls = m.content.iter().filter_map(|b| match b {
                        Block::ToolUse { id, name, input } => Some((id, name, input)),
                        _ => None,
                    });
                    ids.name(calls.clone().map(|(id, ..)| id.as_str()), n);
                    items.extend(calls.map(|(id, name, input)| {
                        json!({
                            "type": "function_call",
                            "call_id": ids.of(id),
                            "name": name,
                            "arguments": input.to_string(),
                        })
                    }));
                }
            },
        }
    }
    items
}

/// What this API gave in `m`, to be sent back. `None`: nothing of it, so its
/// text and calls are sent.
fn given_back(m: &Message, without: &Refused) -> Option<Vec<Value>> {
    let items: Vec<&Value> = given(m).collect();
    // Reasoning that led to nothing is refused.
    let end = items.iter().rposition(|i| !is(i, "reasoning"))? + 1;
    let items = &items[..end];
    let taken = |i: &Value| {
        let readable = !is(i, "reasoning")
            || !text_in(i, "encrypted_content").is_empty()
            // The reasoning of open models is not encrypted.
            || i.get("content").and_then(Value::as_array).is_some_and(|c| !c.is_empty());
        readable && !name_of(i).is_some_and(|n| without.items.contains(n))
    };
    if items.iter().all(|i| taken(i)) {
        let whole = items.iter().map(|i| {
            let mut item = (*i).clone();
            if let Some(fields) = item.as_object_mut() {
                // The only field that is given and not taken.
                fields.remove("created_by");
            }
            item
        });
        return Some(whole.collect());
    }
    // An item with an id is refused without the reasoning before it.
    let bare = items.iter().filter_map(|i| match text_in(i, "type") {
        "message" => {
            let (said, refusal) = words_of(i);
            let text = paragraphs([said, refusal]);
            let mut item = said_before(&text);
            if let Some(phase) = i.get("phase").filter(|p| p.is_string()) {
                item["phase"] = phase.clone();
            }
            (!text.is_empty()).then_some(item)
        }
        "function_call" => {
            let of = |field: &str| text_in(i, field);
            Some(json!({
                "type": "function_call",
                "call_id": of("call_id"),
                "name": of("name"),
                "arguments": of("arguments"),
            }))
        }
        _ => None,
    });
    Some(bare.collect())
}

/// Words of the model that are sent without an id. The type is optional, but
/// llama-server wants it.
fn said_before(text: &str) -> Value {
    json!({"type": "message", "role": "assistant", "content": text})
}

/// Names calls that came with an id this API does not take: one that is too
/// long, or of an earlier call (some servers begin at 0 with each reply). The
/// same conversation gets the same names each time.
#[derive(Default)]
struct CallIds {
    used: HashSet<String>,
    /// The new names of the last calls.
    renamed: BTreeMap<String, String>,
}

impl CallIds {
    /// The ids of calls that this API made.
    fn keep<'a>(&mut self, ids: impl Iterator<Item = &'a str>) {
        self.renamed.clear();
        self.used.extend(ids.map(str::to_owned));
    }

    /// Those of another provider's message, the number `n`.
    fn name<'a>(&mut self, ids: impl Iterator<Item = &'a str>, n: usize) {
        self.renamed.clear();
        for (k, id) in ids.enumerate() {
            let fits = !id.is_empty() && id.chars().count() <= LONGEST_CALL_ID;
            if fits && self.used.insert(id.to_owned()) {
                continue;
            }
            let new = not_in(&self.used, format!("call_{n}_{k}"));
            self.used.insert(new.clone());
            self.renamed.insert(id.to_owned(), new);
        }
    }

    fn of<'a>(&'a self, id: &'a str) -> &'a str {
        self.renamed.get(id).map_or(id, String::as_str)
    }
}

/// `id`, made different from all that are there.
fn not_in(used: &HashSet<String>, mut id: String) -> String {
    while used.contains(&id) {
        id.push('_');
    }
    id
}

/// What a message says, and what it says in place of an answer.
fn words_of(message: &Value) -> (String, String) {
    let part = |kind: &str| {
        let parts = message.get("content").and_then(Value::as_array);
        let texts = parts.into_iter().flatten().map(|p| text_in(p, kind));
        texts.collect::<String>()
    };
    (part("text"), part("refusal"))
}

/// The reasoning in words, as far as the server gave it.
fn thoughts_in(item: &Value) -> Option<String> {
    ["summary", "content"]
        .iter()
        .map(|field| {
            let parts = item.get(field).and_then(Value::as_array);
            let texts = parts.into_iter().flatten().map(|p| text_in(p, "text"));
            paragraphs(texts.map(str::to_owned))
        })
        .find(|t| !t.is_empty())
}

fn paragraphs(texts: impl IntoIterator<Item = String>) -> String {
    let texts: Vec<String> = texts.into_iter().filter(|t| !t.is_empty()).collect();
    texts.join("\n\n")
}

/// How a reply ended.
enum End {
    Completed,
    /// Before it was complete, for this reason.
    Incomplete(String),
}

/// A part of the reply that is shown while it comes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Part {
    thinking: bool,
    /// Which item it belongs to, and which part of its reasoning it is.
    item: u64,
    part: u64,
}

#[derive(Default)]
struct StreamState {
    /// The items of the reply by their place, as they came at their end.
    items: BTreeMap<u64, Value>,
    /// The same at their beginning, and the text that came for them.
    begun: BTreeMap<u64, Value>,
    said: BTreeMap<u64, String>,
    /// The items something was shown of, and the part that was the last.
    shown: BTreeSet<u64>,
    last: Option<Part>,
    usage: Usage,
    end: Option<End>,
}

fn protocol(what: impl Into<String>) -> ProviderError {
    ProviderError::new(ErrorKind::Protocol, what)
}

impl StreamState {
    /// Handles one event; `false` once the reply has ended.
    fn event(
        &mut self,
        name: &str,
        data: &str,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<bool, ProviderError> {
        let data = data.trim();
        if data == "[DONE]" {
            return Ok(false);
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| protocol(format!("a stream event that is not JSON: {e}")))?;
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(name);
        if kind == "error" || v.get("error").is_some_and(|e| !e.is_null()) {
            return Err(errors::in_stream(&v));
        }
        let number = |field: &str| v.get(field).and_then(Value::as_u64);
        let at = number("output_index").or_else(|| self.place(&v));
        let part = |thinking: bool, field: &str| Part {
            thinking,
            item: at.unwrap_or(0),
            part: number(field).unwrap_or(0),
        };
        match kind {
            "response.output_text.delta" => {
                let delta = text_in(&v, "delta");
                let said = self.said.entry(at.unwrap_or(0)).or_default();
                said.push_str(delta);
                // The parts of one message belong together.
                self.show(part(false, ""), delta, on_delta);
            }
            "response.reasoning_summary_text.delta" => {
                self.show(part(true, "summary_index"), text_in(&v, "delta"), on_delta);
            }
            "response.reasoning_text.delta" => {
                self.show(part(true, "content_index"), text_in(&v, "delta"), on_delta);
            }
            "response.output_item.added" => {
                if let Some(item) = v.get("item") {
                    let at = at.unwrap_or(self.begun.len() as u64);
                    self.show_call(at, item, on_delta);
                    self.begun.insert(at, item.clone());
                }
            }
            "response.output_item.done" => {
                if let Some(item) = v.get("item") {
                    let at = at.unwrap_or(self.items.len() as u64);
                    self.item(at, item, on_delta);
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = v.get("response").unwrap_or(&Value::Null);
                if response.get("error").is_some_and(|e| !e.is_null()) {
                    return Err(errors::in_stream(response));
                }
                self.ends(kind == "response.completed", response, on_delta);
                return Ok(false);
            }
            "response.failed" => {
                return Err(errors::in_stream(v.get("response").unwrap_or(&v)));
            }
            // A refusal is in the item, and is not shown as an answer.
            _ => {}
        }
        Ok(true)
    }

    /// The place of the item an event is about, where the server (an older
    /// llama-server) does not number them.
    fn place(&self, event: &Value) -> Option<u64> {
        let id = match event.get("item") {
            Some(item) => text_in(item, "id"),
            None => text_in(event, "item_id"),
        };
        let mut begun = self.begun.iter();
        let (at, _) = begun.find(|(_, i)| !id.is_empty() && text_in(i, "id") == id)?;
        Some(*at)
    }

    fn show(&mut self, part: Part, text: &str, on_delta: &mut (dyn FnMut(Delta) + Send)) {
        if text.is_empty() {
            return;
        }
        self.shown.insert(part.item);
        let goes_on = |l: Part| l.thinking == part.thinking && l != part;
        let text = if self.last.is_some_and(goes_on) {
            format!("\n\n{text}")
        } else {
            text.to_owned()
        };
        self.last = Some(part);
        on_delta(if part.thinking {
            Delta::Thinking(text)
        } else {
            Delta::Text(text)
        });
    }

    fn show_call(&mut self, at: u64, item: &Value, on_delta: &mut (dyn FnMut(Delta) + Send)) {
        if is(item, "function_call") && self.shown.insert(at) {
            self.last = None;
            on_delta(Delta::ToolStart {
                name: text_in(item, "name").to_owned(),
            });
        }
    }

    /// An item that is complete.
    fn item(&mut self, at: u64, item: &Value, on_delta: &mut (dyn FnMut(Delta) + Send)) {
        self.show_call(at, item, on_delta);
        // A server can send it all at once.
        if !self.shown.contains(&at) {
            let part = |thinking| Part {
                thinking,
                item: at,
                part: 0,
            };
            if is(item, "message") {
                self.show(part(false), &words_of(item).0, on_delta);
            } else if is(item, "reasoning") {
                let thoughts = thoughts_in(item).unwrap_or_default();
                self.show(part(true), &thoughts, on_delta);
            }
        }
        self.items.insert(at, item.clone());
    }

    fn ends(
        &mut self,
        completed: bool,
        response: &Value,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) {
        // The same items once more, and with some servers under other ids: a
        // call must not be taken for a second one.
        if self.items.is_empty() {
            let output = response.get("output").and_then(Value::as_array);
            for (at, item) in (0..).zip(output.into_iter().flatten()) {
                self.item(at, item, on_delta);
            }
        }
        if let Some(u) = response.get("usage") {
            self.usage = usage(u);
        }
        let left_out = response.get("input_transformations");
        for t in left_out.and_then(Value::as_array).into_iter().flatten() {
            let reason: String = text_in(t, "reason").chars().take(64).collect();
            tracing::debug!("responses: the model did not get earlier reasoning ({reason:?})");
        }
        let reason = response.pointer("/incomplete_details/reason");
        let status = text_in(response, "status");
        self.end = Some(match (reason.and_then(Value::as_str), status) {
            (Some(why), _) | (None, why @ ("cancelled" | "failed")) => {
                End::Incomplete(why.to_owned())
            }
            (None, status) if completed && status != "incomplete" => End::Completed,
            _ => End::Incomplete("no reason given".to_owned()),
        });
    }

    fn finish(self) -> Result<Reply, ProviderError> {
        let cut = match self.end {
            Some(End::Completed) => None,
            Some(End::Incomplete(why)) => Some(why),
            None => {
                return Err(ProviderError::new(
                    ErrorKind::Network,
                    "the reply stopped before it was complete",
                ));
            }
        };
        let filtered = cut.as_deref() == Some("content_filter");
        // The second is llama-server's: the window was full.
        let no_room = ["max_output_tokens", "context_limit"];
        if let Some(why) = &cut
            && !filtered
            && !no_room.contains(&why.as_str())
        {
            let why = termos_core::trust::visible(why);
            let mut e = ProviderError::new(
                ErrorKind::Server,
                format!("the reply ended before it was complete: {why}"),
            );
            // It is paid for, and would end that way again.
            e.final_word = true;
            return Err(e);
        }
        let mut items = self.items;
        // Whether all of it is there as the server wants it back.
        let mut whole = cut.is_none();
        for (at, item) in self.begun {
            if items.contains_key(&at) {
                continue;
            }
            if cut.is_none() && is(&item, "function_call") {
                return Err(protocol("a tool call without an end"));
            }
            whole = false;
            items.insert(at, item);
        }
        let mut said = self.said;
        let (mut texts, mut refusals) = (Vec::new(), Vec::new());
        if !items.values().any(|i| is(i, "message")) {
            // It was shown, so it is what was said.
            texts.extend(std::mem::take(&mut said).into_values());
            whole &= texts.iter().all(String::is_empty);
        }
        let mut calls: Vec<Block> = Vec::new();
        let mut bad_inputs = Vec::new();
        let mut ids = HashSet::new();
        for (at, item) in &items {
            if is(item, "message") {
                let (mut text, refusal) = words_of(item);
                let shown = said.remove(at).unwrap_or_default();
                if text.is_empty() && refusal.is_empty() && !shown.is_empty() {
                    whole = false;
                    text = shown;
                }
                texts.push(text);
                refusals.push(refusal);
            } else if is(item, "function_call") {
                let mut id = text_in(item, "call_id").to_owned();
                if id.is_empty() || ids.contains(&id) {
                    whole = false;
                    id = not_in(&ids, format!("call_{at}"));
                }
                ids.insert(id.clone());
                let (input, mut bad) = tool_input(text_in(item, "arguments"));
                if cut.is_some() {
                    bad = bad.or(Some("the reply ended before it was complete".into()));
                }
                bad_inputs.extend(bad.map(|why| (id.clone(), why)));
                calls.push(Block::ToolUse {
                    id,
                    name: text_in(item, "name").to_owned(),
                    input,
                });
            }
        }
        let refusal = paragraphs(refusals);
        let stop = match cut {
            Some(_) if filtered => StopReason::Refusal(Some("content filter".into())),
            Some(_) => StopReason::MaxTokens,
            None if !calls.is_empty() => StopReason::ToolUse,
            None if !refusal.is_empty() => StopReason::Refusal(Some(refusal.clone())),
            None => StopReason::EndTurn,
        };
        if matches!(stop, StopReason::Refusal(_)) {
            // Nobody asks it to try them again.
            calls.clear();
            bad_inputs.clear();
        }
        let text = paragraphs(texts.into_iter().chain([refusal]));
        let mut content = Vec::new();
        // Reasoning that led to nothing is nothing to go on with.
        if whole && !(text.is_empty() && calls.is_empty()) {
            content.extend(items.into_values().map(|raw| Block::Opaque {
                provider: TAG.to_owned(),
                shown: is(&raw, "reasoning").then(|| thoughts_in(&raw)).flatten(),
                raw,
            }));
        }
        if !text.is_empty() {
            content.push(Block::Text { text });
        }
        content.extend(calls);
        Ok(Reply {
            bad_inputs,
            ..Reply::new(content, stop, self.usage)
        })
    }
}

/// `input_tokens` counts all of the input, `output_tokens` the reasoning too.
fn usage(u: &Value) -> Usage {
    let get = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = get("/input_tokens_details/cached_tokens");
    let cache_write = get("/input_tokens_details/cache_write_tokens");
    Usage {
        input: get("/input_tokens")
            .saturating_sub(cache_read)
            .saturating_sub(cache_write),
        output: get("/output_tokens"),
        cache_read,
        cache_write,
    }
}

/// Reads a whole stream at once: for recorded ones, and for fuzzing.
pub fn read(
    stream: &[u8],
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Reply, ProviderError> {
    let mut state = StreamState::default();
    let events = SseParser::new()
        .feed(stream)
        .map_err(|e| protocol(e.to_string()))?;
    for ev in events {
        if !state.event(&ev.event, &ev.data, on_delta)? {
            break;
        }
    }
    state.finish()
}

/// The items `req` is sent as, before anything was refused.
pub fn sent(req: &ChatRequest) -> Vec<Value> {
    input(req, "developer", &Refused::default())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::provider::{ToolSpec, anthropic, openai};
    use termos_core::config::agents::ProviderKind;

    const TOOL_TURN: &str = include_str!("../../tests/fixtures/responses/tool_turn.sse");
    const ANSWER: &str = include_str!("../../tests/fixtures/responses/answer.sse");

    fn replay(stream: &str) -> (Result<Reply, ProviderError>, Vec<Delta>) {
        let mut deltas = Vec::new();
        let reply = read(stream.as_bytes(), &mut |d| deltas.push(d));
        (reply, deltas)
    }

    fn reply(stream: &str) -> Reply {
        replay(stream).0.expect("a reply")
    }

    /// A stream of these events.
    fn events(all: &[Value]) -> String {
        all.iter().map(|e| format!("data: {e}\n\n")).collect()
    }

    /// A reply that has only these items.
    fn completed(output: Value) -> String {
        events(&[json!({"type": "response.completed", "response": {"output": output}})])
    }

    fn result(id: &str, content: &str) -> Block {
        Block::ToolResult {
            tool_use_id: id.into(),
            content: content.into(),
            is_error: false,
        }
    }

    fn user(content: Vec<Block>) -> Message {
        Message {
            role: Role::User,
            content,
        }
    }

    fn request(messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            model: "fixture-model".into(),
            system: "be brief".into(),
            messages: Arc::new(messages),
            tools: Arc::new(vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file".into(),
                schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }]),
            ..ChatRequest::default()
        }
    }

    /// The items the server gave last in a recorded stream.
    fn output_of(stream: &str) -> Vec<Value> {
        let last = stream.lines().rfind(|l| l.starts_with("data: "));
        let last: Value = serde_json::from_str(&last.expect("an event")[6..]).expect("json");
        last["response"]["output"]
            .as_array()
            .expect("items")
            .clone()
    }

    #[test]
    fn a_turn_with_reasoning_and_calls() {
        let (reply, deltas) = replay(TOOL_TURN);
        let reply = reply.expect("reply");
        assert_eq!(reply.stop, StopReason::ToolUse);
        // Of the 1500 tokens of input, 1200 came from the cache and 250 went
        // into it. The reasoning is in the 140.
        let usage = Usage {
            input: 50,
            output: 140,
            cache_read: 1200,
            cache_write: 250,
        };
        assert_eq!(reply.usage, usage);
        assert_eq!(reply.usage.total(), 1640);
        assert!(reply.bad_inputs.is_empty());
        let content = &reply.message.content;
        let raws: Vec<Value> = given(&reply.message).cloned().collect();
        assert_eq!(raws, output_of(TOOL_TURN));
        let shown: Vec<_> = content
            .iter()
            .filter_map(|b| match b {
                Block::Opaque { shown, .. } => shown.as_deref(),
                _ => None,
            })
            .collect();
        let thoughts = "**Where to look**\n\nThe tests come first.\n\n**Then**\n\nThe code.";
        assert_eq!(shown, [thoughts]);
        assert_eq!(
            content[4..],
            [
                Block::Text {
                    text: "I'll look at both.".into()
                },
                Block::ToolUse {
                    id: "call_a".into(),
                    name: "read_file".into(),
                    input: json!({"path": "src/lib.rs"}),
                },
                Block::ToolUse {
                    id: "call_b".into(),
                    name: "list_dir".into(),
                    input: json!({"path": "."}),
                },
            ]
        );
        // What the window shows meanwhile.
        let text = |thinking: bool| -> String {
            let texts = deltas.iter().filter_map(|d| match d {
                Delta::Text(t) if !thinking => Some(t.as_str()),
                Delta::Thinking(t) if thinking => Some(t.as_str()),
                _ => None,
            });
            texts.collect()
        };
        assert_eq!(text(true), thoughts);
        assert_eq!(text(false), "I'll look at both.");
        let calls = deltas.iter().filter_map(|d| match d {
            Delta::ToolStart { name } => Some(name.as_str()),
            _ => None,
        });
        assert_eq!(calls.collect::<Vec<_>>(), ["read_file", "list_dir"]);
    }

    #[test]
    fn what_the_model_gave_is_sent_back_unchanged() {
        let first = reply(TOOL_TURN).message;
        let second = reply(ANSWER).message;
        let mut messages = vec![
            Message::user_text("look at both"),
            first,
            user(vec![
                result("call_a", "fn main() {}"),
                result("call_b", "src"),
            ]),
            second,
            Message::user_text("thanks"),
        ];
        let items = sent(&request(messages.clone()));
        let mut wanted = vec![
            json!({"role": "developer", "content": "be brief"}),
            json!({"role": "user", "content": "look at both"}),
        ];
        wanted.extend(output_of(TOOL_TURN));
        wanted.push(
            json!({"type": "function_call_output", "call_id": "call_a", "output": "fn main() {}"}),
        );
        wanted.push(json!({"type": "function_call_output", "call_id": "call_b", "output": "src"}));
        wanted.extend(output_of(ANSWER));
        wanted.push(json!({"role": "user", "content": "thanks"}));
        assert_eq!(items, wanted);
        // Also from a saved conversation.
        let saved = serde_json::to_string(&messages).expect("json");
        let again: Vec<Message> = serde_json::from_str(&saved).expect("back");
        assert_eq!(sent(&request(again)), wanted);
        // An old result that is left out changes nothing but itself.
        messages[2].content[0] = result("call_a", "[Left out by TermOS to save room]");
        wanted[6]["output"] = json!("[Left out by TermOS to save room]");
        assert_eq!(sent(&request(messages)), wanted);
    }

    #[test]
    fn request_body_shape() {
        let mut failed = result("call_b", "no such folder");
        if let Block::ToolResult { is_error, .. } = &mut failed {
            *is_error = true;
        }
        let rules = Block::Context {
            name: "Rules: AGENTS.md".into(),
            text: "Use tabs.".into(),
        };
        let go = Block::Text { text: "Go.".into() };
        let req = request(vec![
            user(vec![rules, go]),
            reply(TOOL_TURN).message,
            user(vec![result("call_a", "a\nb"), failed]),
        ]);
        let body = request_body(&req, "developer", Some(2048), &Refused::default());
        insta::assert_snapshot!(serde_json::to_string_pretty(&body).expect("json"));
    }

    #[test]
    fn the_least_a_reply_may_have() {
        let body = |n| request_body(&request(Vec::new()), "system", n, &Refused::default());
        assert_eq!(body(Some(1))["max_output_tokens"], 16);
        assert!(body(None).get("max_output_tokens").is_none());
        assert_eq!(body(None)["input"][0]["role"], "system");
    }

    /// A conversation that began elsewhere, and one that goes on elsewhere.
    #[test]
    fn a_conversation_can_change_its_provider() {
        let theirs = |id: &str| Message {
            role: Role::Assistant,
            content: vec![
                Block::Opaque {
                    provider: "openai".into(),
                    raw: json!({"reasoning_content": "Hm."}),
                    shown: Some("Hm.".into()),
                },
                Block::Text {
                    text: "Looking.".into(),
                },
                Block::ToolUse {
                    id: id.into(),
                    name: "list_dir".into(),
                    input: json!({"path": "."}),
                },
            ],
        };
        // Ids that come again with each reply, and one that is too long.
        let long = "x".repeat(65);
        let req = request(vec![
            Message::user_text("hi"),
            theirs("call_0"),
            user(vec![result("call_0", "a")]),
            theirs("call_0"),
            user(vec![result("call_0", "b")]),
            theirs(&long),
            user(vec![result(&long, "c")]),
            reply(TOOL_TURN).message,
            user(vec![result("call_a", "d"), result("call_b", "e")]),
        ]);
        let items = sent(&req);
        assert_eq!(
            items[2],
            json!({"type": "message", "role": "assistant", "content": "Looking."})
        );
        assert_eq!(
            items[3],
            json!({"type": "function_call", "call_id": "call_0", "name": "list_dir", "arguments": "{\"path\":\".\"}"})
        );
        let ids = |kind: &str| -> Vec<String> {
            let of = items.iter().filter(|i| i["type"] == kind);
            of.map(|i| i["call_id"].as_str().expect("an id").to_owned())
                .collect()
        };
        assert_eq!(
            ids("function_call"),
            ["call_0", "call_3_0", "call_5_0", "call_a", "call_b"]
        );
        assert_eq!(ids("function_call"), ids("function_call_output"));
        assert_eq!(items, sent(&req), "the same each time");

        // The other way round: text and calls, and nothing that is ours.
        let chat = openai::request_body(&req, ProviderKind::Openai, None);
        assert_eq!(
            chat["messages"][8],
            json!({"role": "assistant", "content": "I'll look at both.", "tool_calls": [
                {"id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}"}},
                {"id": "call_b", "type": "function", "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}},
            ]})
        );
        let claude = anthropic::request_body(&req, 100);
        let kinds = claude["messages"][7]["content"].as_array().expect("blocks");
        let kinds: Vec<&str> = kinds.iter().map(|b| text_in(b, "type")).collect();
        assert_eq!(kinds, ["text", "tool_use", "tool_use"]);
        for body in [chat, claude] {
            assert!(!body.to_string().contains("gAAAA"), "{body}");
        }
    }

    #[test]
    fn reasoning_that_cannot_be_read_goes_with_all_ids() {
        let whole = reply(TOOL_TURN).message;
        let bare = json!([
            {"type": "message", "role": "assistant", "content": "I'll look at both.", "phase": "commentary"},
            {"type": "function_call", "call_id": "call_a", "name": "read_file", "arguments": "{\"path\": \"src/lib.rs\"}"},
            {"type": "function_call", "call_id": "call_b", "name": "list_dir", "arguments": "{\"path\":\".\"}"},
        ]);
        let items =
            |m: &Message, without: &Refused| Value::Array(given_back(m, without).expect("items"));
        // The server refused it.
        let refused = |name: &str| Refused {
            items: [name.to_owned()].into(),
            ..Refused::default()
        };
        assert_eq!(items(&whole, &refused("rs_1")), bare);
        assert_eq!(items(&whole, &refused("fc_1")), bare);
        assert_eq!(items(&whole, &refused("rs_9")), json!(output_of(TOOL_TURN)));
        // It gave nothing that it could read later.
        for nothing in [json!(null), json!("")] {
            let mut m = whole.clone();
            if let Block::Opaque { raw, .. } = &mut m.content[0] {
                raw["encrypted_content"] = nothing;
            }
            assert_eq!(items(&m, &Refused::default()), bare);
            // Open models give it in words.
            if let Block::Opaque { raw, .. } = &mut m.content[0] {
                raw["content"] = json!([{"type": "reasoning_text", "text": "Hm."}]);
            }
            assert_eq!(
                items(&m, &Refused::default()).as_array().map(Vec::len),
                Some(4)
            );
        }
        // Another field may come that is not taken back.
        let mut m = whole.clone();
        if let Block::Opaque { raw, .. } = &mut m.content[2] {
            raw["created_by"] = json!("somebody");
        }
        assert_eq!(items(&m, &Refused::default()), json!(output_of(TOOL_TURN)));
        // At the end, it led to nothing.
        let mut m = whole;
        m.content.rotate_left(1);
        let end = m.content.pop();
        m.content.insert(3, end.expect("reasoning"));
        assert_eq!(
            items(&m, &Refused::default()).as_array().map(Vec::len),
            Some(3)
        );
    }

    #[test]
    fn a_refusal_is_not_an_answer() {
        let (reply, deltas) = replay(include_str!("../../tests/fixtures/responses/refusal.sse"));
        let reply = reply.expect("reply");
        let said = "I can't help with that.";
        assert_eq!(reply.stop, StopReason::Refusal(Some(said.into())));
        assert!(deltas.is_empty(), "{deltas:?}");
        // The next request, to anybody, has a turn of the model there.
        assert_eq!(reply.message.text(), said);

        let (reply, deltas) = replay(include_str!("../../tests/fixtures/responses/filtered.sse"));
        let reply = reply.expect("reply");
        assert_eq!(
            reply.stop,
            StopReason::Refusal(Some("content filter".into()))
        );
        assert_eq!(reply.message.text(), "The first step is");
        assert!(!deltas.is_empty());
    }

    #[test]
    fn the_calls_of_a_reply_that_was_cut_off_are_not_run() {
        let stream = include_str!("../../tests/fixtures/responses/cut_off.sse");
        let cut = reply(stream);
        assert_eq!(cut.stop, StopReason::MaxTokens);
        assert_eq!(cut.usage.output, 64);
        let bad: Vec<&str> = cut.bad_inputs.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(bad, ["call_c", "call_d"]);
        // The items are not whole: sent on as text and calls.
        assert_eq!(given(&cut.message).count(), 0);
        let items = sent(&request(vec![cut.message.clone()]));
        assert_eq!(
            items[1],
            json!({"type": "message", "role": "assistant", "content": "Now the files."})
        );
        assert_eq!(items[3]["arguments"], "{}");
        // Some servers do not send the end of what they cut.
        let last_item = |l: &&str| !(l.contains("output_item.done") && l.contains("call_d"));
        let lines: Vec<&str> = stream.lines().filter(last_item).collect();
        let unended = format!("{}\n\n", lines.join("\n"));
        assert_eq!(reply(&unended).message, cut.message);

        let filtered = stream.replace("max_output_tokens\"}", "content_filter\"}");
        let filtered = reply(&filtered);
        assert_eq!(
            filtered.stop,
            StopReason::Refusal(Some("content filter".into()))
        );
        assert!(filtered.bad_inputs.is_empty());
        assert_eq!(filtered.message.content.len(), 1);

        // llama-server, when the conversation fills the window meanwhile.
        let full = reply(&stream.replace("max_output_tokens\"}", "context_limit\"}"));
        assert_eq!((full.stop, full.message), (cut.stop, cut.message));

        // For a reason nobody knows: no answer, and none by asking again.
        let other = stream.replace("max_output_tokens\"}", "steered\"}");
        let e = replay(&other).0.expect_err("no answer");
        assert!(e.message.contains("steered") && !e.retryable(), "{e:?}");
    }

    #[test]
    fn errors_in_the_stream() {
        let e = replay(include_str!("../../tests/fixtures/responses/too_long.sse"));
        let e = e.0.expect_err("too long");
        assert_eq!(e.kind, ErrorKind::TooLong);
        assert_eq!(e.code.as_deref(), Some("context_length_exceeded"));

        let failed = |error: Value| {
            let response = json!({"status": "failed", "error": error, "output": []});
            let e = events(&[json!({"type": "response.failed", "response": response})]);
            replay(&e).0.expect_err("failed")
        };
        for (code, kind) in [
            ("server_error", ErrorKind::Server),
            ("rate_limit_exceeded", ErrorKind::RateLimited),
            ("server_is_overloaded", ErrorKind::RateLimited),
            ("insufficient_quota", ErrorKind::NoCredit),
            ("invalid_prompt", ErrorKind::Request),
            ("bio_policy", ErrorKind::Request),
            ("misalignment_policy_violation", ErrorKind::Request),
            ("data_residency_mismatch", ErrorKind::Request),
            ("unsupported_value", ErrorKind::Request),
        ] {
            let e = failed(json!({"code": code, "message": "No."}));
            assert_eq!((e.kind, e.message.as_str()), (kind, "No."), "{code}");
        }
        let wait = "Rate limit reached. Please try again in 11.054s.";
        let e = failed(json!({"code": "rate_limit_exceeded", "message": wait}));
        assert_eq!(e.retry_after.map(|w| w.as_millis()), Some(11_054));
        assert_eq!(failed(json!(null)).kind, ErrorKind::Server);

        // As the specification has it, and as the server sends it.
        for error in [
            json!({"type": "error", "code": "ERR_SOMETHING", "message": "Broken", "param": null}),
            json!({"type": "error", "error": {"type": "server_error", "code": null, "message": "Broken"}}),
        ] {
            let e = replay(&events(&[error])).0.expect_err("an error");
            assert_eq!((e.kind, e.message.as_str()), (ErrorKind::Server, "Broken"));
        }
        let e = replay("data: <html>\n\n").0.expect_err("not JSON");
        assert_eq!(e.kind, ErrorKind::Protocol);
    }

    /// What came of it is no answer, however much that is.
    #[test]
    fn a_stream_without_its_last_event_is_broken() {
        let all: Vec<&str> = TOOL_TURN.split_inclusive("\n\n").collect();
        for n in 0..all.len() {
            for end in ["", "data: [DONE]\n\n"] {
                let e = replay(&format!("{}{end}", all[..n].concat())).0;
                assert_eq!(e.expect_err("cut").kind, ErrorKind::Network, "{n}");
            }
        }
        // Nothing after the last one is waited for or read.
        let more = format!("{TOOL_TURN}data: <\n\n");
        assert_eq!(reply(&more), reply(TOOL_TURN));
    }

    #[test]
    fn events_that_are_new_or_missing() {
        // Another item, and an event nobody knows.
        let reasoning =
            json!({"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "e"});
        let message = json!({"type": "message", "role": "assistant", "content": [
            {"type": "output_text", "text": "Yes", "annotations": []}, {"type": "output_text", "text": ".", "annotations": []}]});
        let other = json!({"type": "some_new_item", "id": "n"});
        let stream = events(&[
            json!({"type": "response.some_new_event", "output_index": 7}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": other}),
            json!({"type": "response.output_item.done", "output_index": 2, "item": message}),
            // The same reply once more, under other ids.
            json!({"type": "response.completed", "response": {"output": [{"type": "function_call", "id": "x",
                "call_id": "x", "name": "run_command", "arguments": "{}"}]}}),
        ]);
        let (r, deltas) = replay(&stream);
        let r = r.expect("reply");
        assert_eq!(r.stop, StopReason::EndTurn);
        assert_eq!(r.message.text(), "Yes.");
        // Without pieces, it is shown when it is there.
        assert_eq!(deltas, [Delta::Text("Yes.".into())]);
        let raws: Vec<Value> = given(&r.message).cloned().collect();
        assert_eq!(raws, [reasoning.clone(), other, message.clone()]);

        // Only at the end.
        let (r, deltas) = replay(&completed(json!([reasoning, message])));
        assert_eq!(r.expect("reply").message.text(), "Yes.");
        assert_eq!(deltas, [Delta::Text("Yes.".into())]);

        // Only pieces, also beside another item.
        let stream = events(&[
            json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning}),
            json!({"type": "response.output_text.delta", "delta": "Y"}),
            json!({"type": "response.output_text.delta", "delta": "es."}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        let r = reply(&stream);
        assert_eq!(
            r.message.content,
            [Block::Text {
                text: "Yes.".into()
            }]
        );

        // Reasoning that led to nothing.
        let r = reply(&completed(json!([reasoning])));
        assert!(r.message.content.is_empty());
    }

    /// An older llama-server sends them so.
    #[test]
    fn items_that_have_no_number_are_known_by_their_id() {
        let part = json!({"type": "reasoning_text", "text": "Hm."});
        let reasoning = json!({"type": "reasoning", "id": "rs", "summary": [], "content": [part], "encrypted_content": ""});
        let message = json!({"type": "message", "id": "msg", "role": "assistant",
            "content": [{"type": "output_text", "text": "I look.", "annotations": []}]});
        let call = json!({"type": "function_call", "id": "fc", "call_id": "call", "name": "list_dir", "arguments": "{}"});
        let items = [&reasoning, &message, &call];
        let begun = |i: &Value| json!({"type": "response.output_item.added", "item": {"type": i["type"], "id": i["id"], "name": i["name"]}});
        let delta = |kind: &str, id: &str, delta: &str| json!({"type": kind, "item_id": id, "delta": delta});
        let mut all = vec![
            begun(&reasoning),
            delta("response.reasoning_text.delta", "rs", "Hm."),
            begun(&message),
            delta("response.output_text.delta", "msg", "I "),
            delta("response.output_text.delta", "msg", "look."),
            begun(&call),
            delta("response.function_call_arguments.delta", "fc", "{}"),
        ];
        all.extend(items.map(|i| json!({"type": "response.output_item.done", "item": i})));
        all.push(json!({"type": "response.completed", "response": {"output": items}}));
        let (r, deltas) = replay(&events(&all));
        let r = r.expect("reply");
        assert_eq!(given(&r.message).collect::<Vec<_>>(), items);
        assert_eq!(
            deltas,
            [
                Delta::Thinking("Hm.".into()),
                Delta::Text("I ".into()),
                Delta::Text("look.".into()),
                Delta::ToolStart {
                    name: "list_dir".into()
                },
            ]
        );
    }

    /// vLLM ends a reply that somebody stopped as if it were complete.
    #[test]
    fn a_reply_says_itself_whether_it_is_complete() {
        let call =
            json!({"type": "function_call", "call_id": "c", "name": "list_dir", "arguments": "{}"});
        let ended = |status: Value| {
            replay(&events(&[json!({"type": "response.completed",
                "response": {"status": status, "output": [call]}})]))
            .0
        };
        for whole in [json!("completed"), json!(null)] {
            assert_eq!(ended(whole).expect("reply").stop, StopReason::ToolUse);
        }
        for (broken, why) in [
            ("cancelled", "cancelled"),
            ("failed", "failed"),
            ("incomplete", "no reason given"),
        ] {
            let e = ended(json!(broken)).expect_err("not complete");
            assert!(e.message.contains(why) && !e.retryable(), "{e:?}");
        }
    }

    #[test]
    fn two_messages_are_two_paragraphs() {
        let message = |at: u64, text: &str| {
            let item = json!({"type": "message", "id": format!("m{at}"), "role": "assistant",
                "content": [{"type": "output_text", "text": text}]});
            [
                json!({"type": "response.output_text.delta", "output_index": at, "delta": text}),
                json!({"type": "response.output_item.done", "output_index": at, "item": item}),
            ]
        };
        let mut all = message(0, "One moment.").to_vec();
        all.extend(message(1, "It is fine."));
        all.push(json!({"type": "response.completed", "response": {}}));
        let (r, deltas) = replay(&events(&all));
        assert_eq!(
            r.expect("reply").message.text(),
            "One moment.\n\nIt is fine."
        );
        let shown: String = deltas
            .iter()
            .map(|d| match d {
                Delta::Text(t) => t.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(shown, "One moment.\n\nIt is fine.");
    }

    #[test]
    fn calls_of_a_careless_server() {
        let call = |id: &str, arguments: &str| json!({"type": "function_call", "call_id": id, "name": "list_dir", "arguments": arguments});
        let r = reply(&completed(json!([
            call("call_2", "{}"),
            call("call_2", "{\"path\""),
            call("", "[]"),
        ])));
        let ids: Vec<&str> = (r.message.content.iter())
            .filter_map(|b| match b {
                Block::ToolUse { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["call_2", "call_1", "call_2_"]);
        let bad: Vec<&str> = r.bad_inputs.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(bad, ["call_1", "call_2_"]);
        // Its items have other ids than their results will have.
        assert_eq!(given(&r.message).count(), 0);

        // It began a call and forgot it.
        let stream = events(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": call("a", "")}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        let e = replay(&stream).0.expect_err("no end");
        assert_eq!(e.kind, ErrorKind::Protocol);
    }
}
