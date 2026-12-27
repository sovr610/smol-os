// SPDX-License-Identifier: GPL-3.0-or-later
//! Anthropic's Messages API, streamed (API version 2026-10-21).
//!
//! - Models come from `GET /v1/models` (paginated with `after_id`), with
//!   each model's context window and output limit.
//! - A turn is `POST /v1/messages` with `stream: true`. Tools stream their
//!   input as it is generated (`eager_input_streaming`), so the input is
//!   checked here before anything runs.
//! - `thinking` and `redacted_thinking` blocks (and any block type this
//!   client does not know) are kept verbatim, signatures included, and
//!   sent back unchanged: the API checks that earlier turns were not
//!   edited.
//! - No sampling parameters are sent (the API version refuses them), and
//!   no `thinking` setting: each model's own default applies.
//! - Prompt caching is on (`cache_control` at the top level): an agent
//!   resends its whole conversation every turn.
//! - When a conversation gets long, the API leaves out old results of tools
//!   by itself (`context_management`). TermOS must not: the API checks that
//!   nothing before a `thinking` block has changed since the model wrote it.
//!   A server at another address may not know that field and gets it only
//!   until it says so.

use std::collections::BTreeMap;

use futures_util::future::BoxFuture;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use termos_core::config::agents::ProviderConfig;

use super::http::{client, for_each_event, get_json, network, status_error};
use super::{
    Api, Block, ChatFuture, ChatRequest, Cleared, Delta, ErrorKind, Message, ModelInfo,
    ProviderError, Reply, Role, StopReason, Usage, default_base_url, errors, tool_input,
};

/// The API version TermOS speaks.
pub const API_VERSION: &str = "2026-10-21";

/// Output tokens per reply when neither the config nor the model list
/// says.
const DEFAULT_MAX_TOKENS: u64 = 32_000;
/// The most output tokens asked for by default (a streamed reply can be
/// longer, but rarely needs to).
const MAX_DEFAULT: u64 = 64_000;

/// The beta that `context_management` belongs to, and its edit for old
/// results of tools.
const CLEARING: &str = "context-management-2025-06-27";
const CLEAR_RESULTS: &str = "clear_tool_uses_20250919";
/// The beta that `thinking.block_binding` belongs to.
const BINDING: &str = "thinking-binding-controls-2026-08-01";
/// How many of the last results always stay.
const KEEP: usize = 3;

/// When and what the API leaves out of a conversation by itself, in tokens and
/// results.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Clearing {
    /// It begins when the conversation is longer than this.
    pub(crate) trigger: u64,
    /// So many of the last results stay.
    pub(crate) keep: usize,
    /// It does nothing for less than this.
    pub(crate) at_least: u64,
}

impl Clearing {
    /// Of a model that takes `window` tokens and has not read `unread` results.
    pub(crate) fn of(window: u64, unread: usize) -> Self {
        Self {
            trigger: window * 6 / 10,
            keep: unread.max(KEEP),
            at_least: window / 5,
        }
    }
}

pub(super) struct Anthropic {
    base: String,
    key: SecretString,
    max_tokens: Option<u32>,
    /// Output limits from the model list, by id.
    limits: std::sync::Mutex<BTreeMap<String, u64>>,
    /// Whether the server knows [`CLEARING`], as far as it has shown it.
    clears: std::sync::Mutex<Option<bool>>,
}

impl Anthropic {
    pub(super) fn new(cfg: &ProviderConfig, base: String, key: SecretString) -> Self {
        let own = Some(base.as_str()) == default_base_url(cfg.kind);
        Self {
            base,
            key,
            max_tokens: cfg.max_tokens,
            limits: std::sync::Mutex::new(BTreeMap::new()),
            clears: std::sync::Mutex::new(own.then_some(true)),
        }
    }

    fn learned_clearing(&self, knows: bool) {
        if let Ok(mut c) = self.clears.lock() {
            *c = Some(knows);
        }
    }

    /// Whether `e` can be about [`CLEARING`]. A server that has not shown yet
    /// that it knows it may refuse it in any words.
    fn refuses_clearing(&self, e: &ProviderError) -> bool {
        let said = e.message.to_lowercase().replace(['-', '_'], " ");
        e.kind == ErrorKind::Request
            && !e.thinking_is_bound()
            && (said.contains("context management")
                || self.clears().is_none() && matches!(e.status, Some(400 | 422)))
    }

    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        let mut key =
            reqwest::header::HeaderValue::from_str(self.key.expose_secret()).map_err(|_| {
                ProviderError::new(
                    ErrorKind::Config,
                    "the API key has characters a header cannot carry",
                )
            })?;
        key.set_sensitive(true);
        Ok(client(&self.base)?
            .request(method, format!("{}{path}", self.base))
            .header("x-api-key", key)
            .header("anthropic-version", API_VERSION))
    }

    async fn list(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        // Bounded: a provider that always says "more" cannot loop us.
        for _ in 0..50 {
            let mut path = "/v1/models?limit=1000".to_owned();
            if let Some(id) = &after {
                path.push_str("&after_id=");
                path.push_str(&url_escape(id));
            }
            let page = get_json(self.request(reqwest::Method::GET, &path)?).await?;
            let (models, more, last) = parse_models_page(&page)?;
            out.extend(models);
            if !more || last.is_none() {
                break;
            }
            after = last;
        }
        if let Ok(mut limits) = self.limits.lock() {
            for m in &out {
                if let Some(max) = m.max_output {
                    limits.insert(m.id.clone(), max);
                }
            }
        }
        Ok(out)
    }

    fn max_tokens_for(&self, req: &ChatRequest) -> u64 {
        if let Some(n) = req.max_tokens {
            return n;
        }
        if let Some(n) = self.max_tokens {
            return u64::from(n);
        }
        self.limits
            .lock()
            .ok()
            .and_then(|l| l.get(&req.model).copied())
            .map_or(DEFAULT_MAX_TOKENS, |n| n.min(MAX_DEFAULT))
    }

    async fn turn(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<Reply, ProviderError> {
        let mut clearing = clearing(req).filter(|_| self.clears() != Some(false));
        let mut refused: Option<ProviderError> = None;
        let resp = loop {
            let mut body = request_body(req, self.max_tokens_for(req));
            let mut betas = Vec::new();
            if let Some(edits) = &clearing {
                body["context_management"] = json!({"edits": [edits]});
                betas.push(CLEARING);
            }
            if req.drop_thinking {
                betas.push(BINDING);
            }
            let mut post = self
                .request(reqwest::Method::POST, "/v1/messages")?
                .header("content-type", "application/json");
            if !betas.is_empty() {
                post = post.header("anthropic-beta", betas.join(","));
            }
            let resp = post
                .body(body.to_string())
                .send()
                .await
                .map_err(|e| network(&e))?;
            let now = match resp.status().is_success() {
                true => Ok(resp),
                false => Err(status_error(resp).await),
            };
            // What else is wrong is refused without the field, too.
            let same = |was: &ProviderError| now.as_ref().is_err_and(|e| e.message == was.message);
            if refused.as_ref().is_some_and(|was| !same(was)) {
                tracing::info!("a server does not know context_management");
                self.learned_clearing(false);
            }
            match now {
                Ok(resp) => break resp,
                Err(e) if clearing.is_some() && self.refuses_clearing(&e) => {
                    refused = Some(e);
                    clearing = None;
                }
                Err(e) => return Err(e),
            }
        };
        let mut state = StreamState::default();
        for_each_event(resp, |ev| state.event(&ev.event, &ev.data, on_delta)).await?;
        if state.context_management {
            self.learned_clearing(true);
        }
        state.finish()
    }
}

impl Api for Anthropic {
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        Box::pin(self.list())
    }

    fn clears(&self) -> Option<bool> {
        self.clears.lock().map_or(None, |c| *c)
    }

    fn takes_back(&self) -> Option<&'static str> {
        Some("anthropic")
    }

    fn chat<'a>(
        &'a self,
        req: &'a ChatRequest,
        on_delta: &'a mut (dyn FnMut(Delta) + Send),
    ) -> ChatFuture<'a> {
        Box::pin(self.turn(req, on_delta))
    }
}

fn url_escape(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// One page of `GET /v1/models`: the models, whether there are more, and
/// the id to continue after.
pub(crate) fn parse_models_page(
    page: &Value,
) -> Result<(Vec<ModelInfo>, bool, Option<String>), ProviderError> {
    let data = page
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::new(ErrorKind::Protocol, "model list without `data`"))?;
    let models = data
        .iter()
        .filter_map(|m| {
            Some(ModelInfo {
                id: m.get("id")?.as_str()?.to_owned(),
                name: m
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                context: m.get("max_input_tokens").and_then(Value::as_u64),
                max_output: m.get("max_tokens").and_then(Value::as_u64),
                price: None,
            })
        })
        .collect();
    let more = page
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last = page
        .get("last_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok((models, more, last))
}

/// The request body for a turn.
pub(crate) fn request_body(req: &ChatRequest, max_tokens: u64) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(req.model));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), json!(true));
    if !req.system.is_empty() {
        body.insert(
            "system".into(),
            json!([{"type": "text", "text": req.system}]),
        );
    }
    body.insert(
        "messages".into(),
        Value::Array(req.messages.iter().map(message_json).collect()),
    );
    if !req.tools.is_empty() {
        let tools = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.schema,
                    "eager_input_streaming": true,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if req.no_calls && !req.tools.is_empty() {
        body.insert("tool_choice".into(), json!({"type": "none"}));
    }
    body.insert("cache_control".into(), json!({"type": "ephemeral"}));
    if req.drop_thinking {
        // `adaptive` is what these models do without the field, too.
        body.insert(
            "thinking".into(),
            json!({
                "type": "adaptive",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            }),
        );
    }
    Value::Object(body)
}

/// Which old results of tools the API leaves out, once the conversation is
/// long. Many at once: each time, what follows them is no longer cached.
/// `None` while nobody knows how much the model takes.
fn clearing(req: &ChatRequest) -> Option<Value> {
    let window = u64::from(req.window?);
    if req.tools.is_empty() {
        return None;
    }
    // What just came back has not been read yet, all of it.
    let unread = req.messages.last().map_or(0, |m| {
        let is_result = |b: &&Block| matches!(b, Block::ToolResult { .. });
        m.content.iter().filter(is_result).count()
    });
    let does = Clearing::of(window, unread);
    let mut edit = json!({
        "type": CLEAR_RESULTS,
        "trigger": {"type": "input_tokens", "value": does.trigger},
        "keep": {"type": "tool_uses", "value": does.keep},
        "clear_at_least": {"type": "input_tokens", "value": does.at_least},
    });
    let offered = |name: &&&str| req.tools.iter().any(|t| t.name == **name);
    let never: Vec<&&str> = crate::room::NEVER.iter().filter(offered).collect();
    if !never.is_empty() {
        edit["exclude_tools"] = json!(never);
    }
    Some(edit)
}

fn message_json(m: &Message) -> Value {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let content: Vec<Value> = m
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } | Block::Context { text, .. } => {
                Some(json!({"type": "text", "text": text}))
            }
            Block::ToolUse { id, name, input } => {
                Some(json!({"type": "tool_use", "id": id, "name": name, "input": input}))
            }
            Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let mut v =
                    json!({"type": "tool_result", "tool_use_id": tool_use_id, "content": content});
                if *is_error {
                    v["is_error"] = json!(true);
                }
                Some(v)
            }
            Block::Opaque { provider, raw, .. } if provider == "anthropic" => Some(raw.clone()),
            // Another provider's private blocks mean nothing here.
            Block::Opaque { .. } => None,
        })
        .collect();
    json!({"role": role, "content": content})
}

/// A content block being streamed.
enum Building {
    Text(String),
    Tool {
        id: String,
        name: String,
        json: String,
    },
    Thinking {
        raw: Map<String, Value>,
        text: String,
        signature: String,
    },
    /// Anything else (`redacted_thinking`, newer types): as it started.
    Raw(Value),
}

#[derive(Default)]
struct StreamState {
    blocks: BTreeMap<u64, Building>,
    usage: Usage,
    stop: Option<StopReason>,
    stopped: bool,
    /// The server has said something of [`CLEARING`], if only that there was
    /// nothing to do.
    context_management: bool,
    cleared: Option<Cleared>,
}

fn proto(msg: impl Into<String>) -> ProviderError {
    ProviderError::new(ErrorKind::Protocol, msg)
}

impl StreamState {
    /// Handles one event; `false` once the message has ended.
    fn event(
        &mut self,
        name: &str,
        data: &str,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<bool, ProviderError> {
        if name == "ping" {
            return Ok(true);
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| proto(format!("a `{name}` event that is not JSON: {e}")))?;
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(name);
        match kind {
            "message_start" => {
                if let Some(u) = v.pointer("/message/usage") {
                    self.read_usage(u);
                }
            }
            "content_block_start" => {
                let index = index_of(&v)?;
                let block = v
                    .get("content_block")
                    .ok_or_else(|| proto("content_block_start without a block"))?;
                let building = match block.get("type").and_then(Value::as_str) {
                    Some("text") => Building::Text(
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                    Some("tool_use") => {
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        on_delta(Delta::ToolStart { name: name.clone() });
                        Building::Tool {
                            id: block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            name,
                            json: String::new(),
                        }
                    }
                    Some("thinking") => {
                        let raw = block.as_object().cloned().unwrap_or_default();
                        Building::Thinking {
                            text: raw
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            signature: raw
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            raw,
                        }
                    }
                    _ => Building::Raw(block.clone()),
                };
                self.blocks.insert(index, building);
            }
            "content_block_delta" => {
                let index = index_of(&v)?;
                let delta = v
                    .get("delta")
                    .ok_or_else(|| proto("a delta without `delta`"))?;
                let text = |field: &str| delta.get(field).and_then(Value::as_str).unwrap_or("");
                match (
                    self.blocks.get_mut(&index),
                    delta.get("type").and_then(Value::as_str),
                ) {
                    (Some(Building::Text(t)), Some("text_delta")) => {
                        let piece = text("text");
                        t.push_str(piece);
                        on_delta(Delta::Text(piece.to_owned()));
                    }
                    (Some(Building::Tool { json, .. }), Some("input_json_delta")) => {
                        json.push_str(text("partial_json"));
                    }
                    (Some(Building::Thinking { text: t, .. }), Some("thinking_delta")) => {
                        let piece = text("thinking");
                        t.push_str(piece);
                        on_delta(Delta::Thinking(piece.to_owned()));
                    }
                    (Some(Building::Thinking { signature, .. }), Some("signature_delta")) => {
                        signature.push_str(text("signature"));
                    }
                    (None, _) => return Err(proto(format!("a delta for unknown block {index}"))),
                    (Some(_), other) => {
                        tracing::debug!("anthropic: ignoring a {other:?} delta");
                    }
                }
            }
            "content_block_stop" => {}
            "message_delta" => {
                if let Some(reason) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop = Some(stop_reason(reason, &v));
                }
                if let Some(u) = v.get("usage") {
                    self.read_usage(u);
                }
                self.read_edits(&v);
            }
            "message_stop" => {
                self.stopped = true;
                return Ok(false);
            }
            "error" => return Err(errors::in_stream(&v)),
            other => tracing::debug!("anthropic: ignoring a {other} event"),
        }
        Ok(true)
    }

    fn read_edits(&mut self, event: &Value) {
        let Some(said) = event.get("context_management").filter(|m| m.is_object()) else {
            return;
        };
        self.context_management = true;
        let edits = said.get("applied_edits").and_then(Value::as_array);
        for e in edits.into_iter().flatten() {
            if e.get("type").and_then(Value::as_str) != Some(CLEAR_RESULTS) {
                continue;
            }
            let get = |k: &str| e.get(k).and_then(Value::as_u64).unwrap_or(0);
            let cleared = Cleared {
                results: get("cleared_tool_uses"),
                tokens: get("cleared_input_tokens"),
            };
            self.cleared = Some(cleared).filter(|c| c.results > 0);
        }
    }

    fn read_usage(&mut self, u: &Value) {
        let get = |k: &str| u.get(k).and_then(Value::as_u64);
        // message_start carries the input side; message_delta carries the
        // running output count (and, on some versions, the input again).
        if let Some(n) = get("input_tokens") {
            self.usage.input = n;
        }
        if let Some(n) = get("cache_read_input_tokens") {
            self.usage.cache_read = n;
        }
        if let Some(n) = get("cache_creation_input_tokens") {
            self.usage.cache_write = n;
        }
        if let Some(n) = get("output_tokens") {
            self.usage.output = n;
        }
    }

    fn finish(self) -> Result<Reply, ProviderError> {
        if !self.stopped {
            return Err(ProviderError::new(
                ErrorKind::Network,
                "the reply stopped before it was complete",
            ));
        }
        let mut content = Vec::new();
        let mut bad_inputs = Vec::new();
        for (_, b) in self.blocks {
            match b {
                Building::Text(text) => content.push(Block::Text { text }),
                Building::Tool { id, name, json } => {
                    let (input, bad) = tool_input(&json);
                    bad_inputs.extend(bad.map(|why| (id.clone(), why)));
                    content.push(Block::ToolUse { id, name, input });
                }
                Building::Thinking {
                    mut raw,
                    text,
                    signature,
                } => {
                    raw.insert("thinking".into(), json!(text));
                    raw.insert("signature".into(), json!(signature));
                    content.push(Block::Opaque {
                        provider: "anthropic".into(),
                        raw: Value::Object(raw),
                        shown: (!text.is_empty()).then_some(text),
                    });
                }
                Building::Raw(raw) => content.push(Block::Opaque {
                    provider: "anthropic".into(),
                    raw,
                    shown: None,
                }),
            }
        }
        let stop = self
            .stop
            .unwrap_or_else(|| StopReason::Other("none given".into()));
        Ok(Reply {
            bad_inputs,
            cleared: self.cleared,
            ..Reply::new(content, stop, self.usage)
        })
    }
}

fn index_of(v: &Value) -> Result<u64, ProviderError> {
    v.get("index")
        .and_then(Value::as_u64)
        .ok_or_else(|| proto("a block event without `index`"))
}

fn stop_reason(reason: &str, event: &Value) -> StopReason {
    match reason {
        "end_turn" | "stop_sequence" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" | "model_context_window_exceeded" => StopReason::MaxTokens,
        "refusal" => {
            let details = event.pointer("/delta/stop_details");
            let category = details
                .and_then(|d| d.get("category"))
                .and_then(Value::as_str);
            let explanation = details
                .and_then(|d| d.get("explanation"))
                .and_then(Value::as_str);
            StopReason::Refusal(match (category, explanation) {
                (Some(c), Some(e)) => Some(format!("{c}: {e}")),
                (Some(c), None) => Some(c.to_owned()),
                (None, e) => e.map(str::to_owned),
            })
        }
        other => StopReason::Other(other.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::provider::ToolSpec;
    use crate::sse::SseParser;

    /// Runs a recorded stream through the parser.
    pub(crate) fn replay(stream: &str) -> (Result<Reply, ProviderError>, Vec<Delta>) {
        let mut deltas = Vec::new();
        let mut state = StreamState::default();
        let mut parser = SseParser::new();
        let mut on = |d: Delta| deltas.push(d);
        let mut result = Ok(());
        'outer: for ev in parser.feed(stream.as_bytes()).expect("sse") {
            match state.event(&ev.event, &ev.data, &mut on) {
                Ok(true) => {}
                Ok(false) => break 'outer,
                Err(e) => {
                    result = Err(e);
                    break 'outer;
                }
            }
        }
        (result.and_then(|()| state.finish()), deltas)
    }

    #[test]
    fn a_text_and_tool_turn() {
        let (reply, deltas) = replay(include_str!("../../tests/fixtures/anthropic/tool_turn.sse"));
        let reply = reply.expect("reply");
        assert_eq!(reply.stop, StopReason::ToolUse);
        assert_eq!(
            reply.usage,
            Usage {
                input: 412,
                output: 87,
                cache_read: 1800,
                cache_write: 0
            }
        );
        let blocks = &reply.message.content;
        assert!(
            matches!(&blocks[0], Block::Opaque { raw, .. } if raw["signature"] == "EqQBCkYIBBgCKkB")
        );
        assert_eq!(
            blocks[1],
            Block::Text {
                text: "I'll run the tests first.".into()
            }
        );
        assert_eq!(
            blocks[2],
            Block::ToolUse {
                id: "toolu_01A".into(),
                name: "run_command".into(),
                input: json!({"command": "cargo test", "timeout": 120}),
            }
        );
        assert!(deltas.contains(&Delta::ToolStart {
            name: "run_command".into()
        }));
        assert_eq!(
            deltas
                .iter()
                .filter(|d| matches!(d, Delta::Text(_)))
                .count(),
            2
        );
    }

    #[test]
    fn refusals_errors_and_cut_streams() {
        let (reply, _) = replay(include_str!("../../tests/fixtures/anthropic/refusal.sse"));
        assert_eq!(
            reply.expect("reply").stop,
            StopReason::Refusal(Some("cyber".into()))
        );

        let (reply, _) = replay(include_str!(
            "../../tests/fixtures/anthropic/overloaded.sse"
        ));
        let err = reply.expect_err("overloaded");
        assert_eq!(err.kind, ErrorKind::RateLimited);
        assert!(err.retryable());

        let (reply, _) =
            replay("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n");
        assert_eq!(reply.expect_err("cut").kind, ErrorKind::Network);
    }

    #[test]
    fn bad_tool_input_is_reported_not_run() {
        let stream = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"write_file\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\": \\\"a\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let reply = replay(stream).0.expect("reply");
        assert_eq!(reply.stop, StopReason::MaxTokens);
        assert_eq!(reply.bad_inputs.len(), 1);
        assert_eq!(reply.bad_inputs[0].0, "t");
    }

    #[test]
    fn request_body_shape() {
        let req = ChatRequest {
            model: "fixture-model".into(),
            system: "be brief".into(),
            messages: Arc::new(vec![
                Message::user_text("hi"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Block::Opaque {
                            provider: "anthropic".into(),
                            raw: json!({"type": "thinking", "thinking": "", "signature": "s"}),
                            shown: None,
                        },
                        Block::Opaque {
                            provider: "kimi".into(),
                            raw: json!({"reasoning_content": "x"}),
                            shown: None,
                        },
                        Block::ToolUse {
                            id: "t".into(),
                            name: "list_dir".into(),
                            input: json!({}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        tool_use_id: "t".into(),
                        content: "a\nb".into(),
                        is_error: true,
                    }],
                },
            ]),
            tools: Arc::new(vec![ToolSpec {
                name: "list_dir".into(),
                description: "List a folder".into(),
                schema: json!({"type": "object"}),
            }]),
            ..ChatRequest::default()
        };
        insta::assert_snapshot!(
            serde_json::to_string_pretty(&request_body(&req, 1000)).expect("json")
        );
    }

    /// What it is asked to leave out by itself. The names are those of the
    /// document on context editing.
    #[test]
    fn old_results_are_left_out_by_the_api() {
        let tool = |name: &str| ToolSpec {
            name: name.into(),
            description: String::new(),
            schema: json!({"type": "object"}),
        };
        let result = Block::ToolResult {
            tool_use_id: "t".into(),
            content: "a".into(),
            is_error: false,
        };
        let mut req = ChatRequest {
            tools: Arc::new(vec![tool("read_file"), tool("skill")]),
            messages: Arc::new(vec![Message {
                role: Role::User,
                content: vec![result; 5],
            }]),
            ..ChatRequest::default()
        };
        assert_eq!(clearing(&req), None, "nobody knows the window");
        req.window = Some(200_000);
        assert_eq!(
            clearing(&req),
            Some(json!({
                "type": "clear_tool_uses_20250919",
                "trigger": {"type": "input_tokens", "value": 120_000},
                // All that has just come back, though more than three.
                "keep": {"type": "tool_uses", "value": 5},
                "clear_at_least": {"type": "input_tokens", "value": 40_000},
                "exclude_tools": ["skill"],
            }))
        );
        req.tools = Arc::default();
        assert_eq!(clearing(&req), None);

        // At its own address it is known to do it, elsewhere it has to show.
        let at = |base: &str| {
            let cfg = ProviderConfig::new(termos_core::config::agents::ProviderKind::Anthropic);
            Anthropic::new(&cfg, base.into(), SecretString::from("k".to_owned())).clears()
        };
        assert_eq!(at("https://api.anthropic.com"), Some(true));
        assert_eq!(at("https://proxy.example"), None);
    }

    #[test]
    fn what_was_left_out_is_read() {
        let end = |more: &str| {
            format!(
                "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":9}}{more}}}\n\n\
                 event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            )
        };
        let cleared = |more: &str| replay(&end(more)).0.expect("reply").cleared;
        assert_eq!(cleared(""), None);
        assert_eq!(cleared(r#","context_management":null"#), None);
        assert_eq!(
            cleared(r#","context_management":{"applied_edits":[]}"#),
            None
        );
        assert_eq!(
            cleared(
                r#","context_management":{"applied_edits":[{"type":"clear_thinking_20251015","cleared_thinking_turns":3,"cleared_input_tokens":15000},{"type":"clear_tool_uses_20250919","cleared_tool_uses":8,"cleared_input_tokens":50000}]}"#
            ),
            Some(Cleared {
                results: 8,
                tokens: 50_000
            })
        );
    }

    #[test]
    fn model_pages() {
        let page = json!({
            "data": [{"id": "fixture-a", "display_name": "Fixture A", "max_input_tokens": 1000000, "max_tokens": 128000, "type": "model"}],
            "has_more": true, "first_id": "fixture-a", "last_id": "fixture-a"
        });
        let (models, more, last) = parse_models_page(&page).expect("page");
        assert_eq!(models[0].context, Some(1_000_000));
        assert_eq!(models[0].max_output, Some(128_000));
        assert!(more);
        assert_eq!(last.as_deref(), Some("fixture-a"));
        assert_eq!(url_escape("a b/c"), "a%20b%2Fc");
    }
}
