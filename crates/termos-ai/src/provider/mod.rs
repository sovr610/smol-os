// SPDX-License-Identifier: GPL-3.0-or-later
//! LLM providers behind one trait (ARCHITECTURE.md §11, D-058).
//!
//! A provider lists its models and streams a chat turn. Model names are
//! never hardcoded: they come from [`Provider::list_models`], or the user
//! types one when a provider cannot list them.
//!
//! The conversation is provider-neutral ([`Message`], [`Block`]), except
//! for [`Block::Opaque`]: blocks a provider needs back unchanged on later
//! turns (Anthropic's `thinking` blocks with their signatures, the items of
//! OpenAI's Responses API), kept verbatim. Histories are append-only, so what
//! was sent once is sent the same way again, until the conversation gets too
//! long (`crate::room`).

pub mod anthropic;
pub mod check;
pub mod errors;
pub mod http;
pub mod local;
pub mod openai;
pub mod responses;
mod windows;

pub use errors::{ErrorKind, LONGEST_WAIT, ProviderError, TooLong};

use std::fmt;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use termos_core::config::agents::{OpenaiApi, Price, ProviderConfig, ProviderKind};
use termos_core::redact::Redactor;

use windows::Windows;

/// A model a provider offers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    /// A display name, when the provider gives one.
    pub name: Option<String>,
    /// Context window in tokens, when listed.
    pub context: Option<u64>,
    /// Most output tokens per reply, when listed.
    pub max_output: Option<u64>,
    /// Prices from the provider's own list (OpenRouter has them).
    pub price: Option<ListedPrice>,
}

/// Prices a provider lists, in US dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ListedPrice {
    pub input: f64,
    pub output: f64,
}

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// One piece of a message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    /// Text that TermOS put into a user message, such as the project's rules.
    /// It is sent like the user's own words, and never shown as theirs.
    Context {
        /// What the user reads in its place ("Rules: AGENTS.md").
        name: String,
        text: String,
    },
    /// The model asks to run a tool.
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// What a tool returned, in the next user message.
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
    /// A provider-specific block sent back exactly as received.
    Opaque {
        /// What produced it: a provider kind (`anthropic`, `kimi`…), or an API
        /// of its own (`openai-responses`).
        provider: String,
        raw: Value,
        /// Readable text for the window (a reasoning summary), if any.
        #[serde(default)]
        shown: Option<String>,
    },
}

/// One message of a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![Block::Text { text: text.into() }],
        }
    }

    /// What was said: the text blocks joined, without what TermOS added.
    pub fn text(&self) -> String {
        self.joined(false)
    }

    /// All of its text in one, for an API that takes no blocks.
    pub(crate) fn text_to_send(&self) -> String {
        self.joined(true)
    }

    fn joined(&self, context: bool) -> String {
        let texts: Vec<&str> = self
            .content
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                Block::Context { text, .. } if context => Some(text.as_str()),
                _ => None,
            })
            .collect();
        texts.join(match self.role {
            // Each was a message of its own, sent before there was an answer.
            Role::User => "\n\n",
            // The pieces of one answer.
            Role::Assistant => "",
        })
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the input object.
    pub schema: Value,
}

/// Which tools a conversation has, in short: another value, other tools.
pub fn tools_hash(tools: &[ToolSpec]) -> String {
    let sent = serde_json::to_vec(tools).unwrap_or_default();
    let hash = Sha256::digest(sent);
    hash.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The input of a tool call as the model wrote it. What cannot be used
/// becomes an empty object, with the reason ([`Reply::bad_inputs`]).
pub(crate) fn tool_input(written: &str) -> (Value, Option<String>) {
    if written.trim().is_empty() {
        return (json!({}), None);
    }
    match serde_json::from_str::<Value>(written) {
        Ok(v) if v.is_object() => (v, None),
        Ok(_) => (json!({}), Some("the input is not a JSON object".into())),
        Err(e) => (json!({}), Some(e.to_string())),
    }
}

/// The blocks of a message that go back with the next request, to a provider
/// that takes the [`Block::Opaque`] of `own` back ([`Provider::takes_back`]).
/// What another one gave means nothing to it.
pub(crate) fn sent_back<'a>(
    own: Option<&'static str>,
    content: &'a [Block],
) -> impl Iterator<Item = &'a Block> {
    let is_own =
        move |b: &Block| matches!(b, Block::Opaque { provider, .. } if own == Some(provider));
    // The items of the Responses API have the text and the calls in them.
    let all_in_them = own == Some(responses::TAG) && content.iter().any(is_own);
    content.iter().filter(move |b| match b {
        Block::Opaque { .. } => is_own(b),
        _ => !all_in_them,
    })
}

/// Whether this server can take the marks of its model's chat template in any
/// text it is sent for its own (llama.cpp does, by each API it speaks). Not
/// where who makes the model runs it.
pub(crate) fn reads_marks(cfg: &ProviderConfig) -> bool {
    let base = base_url(cfg);
    match cfg.kind {
        ProviderKind::Openai => !base.is_some_and(is_openais_own),
        ProviderKind::Anthropic | ProviderKind::Kimi => base != default_base_url(cfg.kind),
        ProviderKind::OpenaiCompatible | ProviderKind::Local => true,
    }
}

/// One chat turn to stream.
#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub model: String,
    pub system: String,
    pub messages: Arc<Vec<Message>>,
    pub tools: Arc<Vec<ToolSpec>>,
    /// Most tokens for the reply; `None`: the provider's default.
    pub max_tokens: Option<u64>,
    /// How many tokens the model takes, where it is known: for a provider
    /// that leaves out old results of tools by itself.
    pub window: Option<u32>,
    /// What an earlier message says is not what it was when the model
    /// thought about it: the provider may drop that thinking.
    pub drop_thinking: bool,
    /// The model may call no tool. They are named all the same: without them
    /// nothing before is the same to the provider.
    pub no_calls: bool,
}

/// What a provider left out of a conversation by itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cleared {
    /// Results of tools.
    pub results: u64,
    pub tokens: u64,
}

/// Tokens a turn used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Input not read from the prompt cache.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Usage {
    /// All of it. For one reply, that is how long the conversation is then.
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    pub fn add(&mut self, other: Usage) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }

    /// Cost in US dollars at `price` (per million tokens).
    pub fn cost(&self, price: &Price) -> f64 {
        let per = |tokens: u64, usd: f64| tokens as f64 * usd / 1_000_000.0;
        per(self.input, price.input)
            + per(self.output, price.output)
            + per(self.cache_read, price.cache_read.unwrap_or(price.input))
            + per(self.cache_write, price.cache_write.unwrap_or(price.input))
    }
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "kebab-case")]
pub enum StopReason {
    /// It finished its answer.
    EndTurn,
    /// It wants tools run.
    ToolUse,
    /// It hit the token limit.
    MaxTokens,
    /// It declined (with the provider's category or explanation).
    Refusal(Option<String>),
    Other(String),
}

/// Streamed pieces, for showing progress.
#[derive(Debug, Clone, PartialEq)]
pub enum Delta {
    Text(String),
    /// Readable reasoning (when the provider shows any).
    Thinking(String),
    /// A tool call started (its input is still streaming).
    ToolStart {
        name: String,
    },
}

/// A finished turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// The assistant message, complete, to append to the history.
    pub message: Message,
    pub stop: StopReason,
    pub usage: Usage,
    /// Tool calls whose input was not valid JSON: id → problem. Their
    /// [`Block::ToolUse`] carries an empty object instead.
    pub bad_inputs: Vec<(String, String)>,
    /// What the model did not see of the conversation.
    pub cleared: Option<Cleared>,
}

impl Reply {
    /// One of the model's `content`, in which every tool call can be used.
    pub(crate) fn new(content: Vec<Block>, stop: StopReason, usage: Usage) -> Self {
        Self {
            message: Message {
                role: Role::Assistant,
                content,
            },
            stop,
            usage,
            bad_inputs: Vec::new(),
            cleared: None,
        }
    }
}

/// Streams a chat turn. `on_delta` sees progress; the future resolves to
/// the whole reply. Dropping the future cancels the request.
pub type ChatFuture<'a> = BoxFuture<'a, Result<Reply, ProviderError>>;

/// An LLM API.
pub trait Provider: Send + Sync {
    /// The provider's name in the config.
    fn name(&self) -> &str;
    fn kind(&self) -> ProviderKind;
    /// The models it offers, newest first where the API says.
    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>>;
    /// How many tokens `model` takes, conversation and reply together, as far
    /// as it is known: from the config, a refusal, or the list of models once
    /// that was asked for. Asks nobody.
    fn window(&self, model: &str) -> Option<u32>;
    /// Whether it leaves out old results of tools by itself when a
    /// conversation gets long ([`ChatRequest::window`]). `None`: it has not
    /// shown it yet.
    fn clears(&self) -> Option<bool>;
    /// Whose [`Block::Opaque`] it takes back: its own. `None`: it takes none.
    fn takes_back(&self) -> Option<&'static str>;
    fn chat<'a>(
        &'a self,
        req: &'a ChatRequest,
        on_delta: &'a mut (dyn FnMut(Delta) + Send),
    ) -> ChatFuture<'a>;
}

/// What differs from API to API. [`Client`] does the rest.
trait Api: Send + Sync {
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>>;
    fn clears(&self) -> Option<bool> {
        Some(false)
    }
    fn takes_back(&self) -> Option<&'static str> {
        None
    }
    fn chat<'a>(
        &'a self,
        req: &'a ChatRequest,
        on_delta: &'a mut (dyn FnMut(Delta) + Send),
    ) -> ChatFuture<'a>;
}

/// A provider over its API.
struct Client {
    name: String,
    kind: ProviderKind,
    api: Box<dyn Api>,
    windows: Windows,
    /// Knows the key: some servers repeat what they refuse.
    redactor: Redactor,
}

impl Client {
    fn masked(&self, mut e: ProviderError) -> ProviderError {
        e.message = self.redactor.text_known(&e.message);
        e
    }
}

impl Provider for Client {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        Box::pin(async {
            let models = self.api.models().await.map_err(|e| self.masked(e))?;
            self.windows.listed(&models);
            Ok(models)
        })
    }

    fn window(&self, model: &str) -> Option<u32> {
        self.windows.of(model)
    }

    fn clears(&self) -> Option<bool> {
        self.api.clears()
    }

    fn takes_back(&self) -> Option<&'static str> {
        self.api.takes_back()
    }

    fn chat<'a>(
        &'a self,
        req: &'a ChatRequest,
        on_delta: &'a mut (dyn FnMut(Delta) + Send),
    ) -> ChatFuture<'a> {
        Box::pin(async move {
            let went = self.api.chat(req, on_delta).await;
            self.windows.learn(&req.model, &went);
            went.map_err(|e| self.masked(e))
        })
    }
}

impl fmt::Debug for dyn Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Provider({} {})", self.name(), self.kind())
    }
}

/// The address a provider kind uses when the config names none. A
/// `local` provider without one uses TermOS's model router, which
/// [`local::router`] finds (or starts) before [`build`].
pub fn default_base_url(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::Anthropic => Some("https://api.anthropic.com"),
        ProviderKind::Openai => Some("https://api.openai.com/v1"),
        ProviderKind::Kimi => Some("https://api.moonshot.ai/v1"),
        ProviderKind::OpenaiCompatible | ProviderKind::Local => None,
    }
}

/// Whether `cfg` uses TermOS's model router: a `local` provider with no
/// `base-url`.
pub fn uses_router(cfg: &ProviderConfig) -> bool {
    cfg.kind == ProviderKind::Local && cfg.base_url.is_none()
}

/// The address of `cfg`'s API.
fn base_url(cfg: &ProviderConfig) -> Option<&str> {
    let own = cfg.base_url.as_deref().map(|u| u.trim_end_matches('/'));
    own.or_else(|| default_base_url(cfg.kind))
}

/// Whether `cfg` is spoken to by OpenAI's Responses API.
fn uses_responses(cfg: &ProviderConfig) -> bool {
    match cfg.api {
        Some(api) => api == OpenaiApi::Responses,
        None => cfg.kind == ProviderKind::Openai && base_url(cfg).is_some_and(is_openais_own),
    }
}

/// Whether the provider `name` can have the `api` that `cfg` says.
fn check_api(name: &str, cfg: &ProviderConfig) -> Result<(), ProviderError> {
    let why_not = match (cfg.kind, cfg.api) {
        (ProviderKind::Anthropic, Some(_)) => "Anthropic has one API, and it is neither of them",
        (ProviderKind::Local, Some(OpenaiApi::Responses)) => {
            "a local provider has `api = \"chat\"` only"
        }
        _ => return Ok(()),
    };
    Err(ProviderError::new(
        ErrorKind::Config,
        format!(
            "provider {name}: {why_not}. Take `api` out of [agents.providers.{name}], or give it \
             the `kind` of its server (`openai`, `openai-compatible`)"
        ),
    ))
}

/// OpenAI's address, or one of its addresses for a region
/// (`eu.api.openai.com`).
fn is_openais_own(base: &str) -> bool {
    let url = reqwest::Url::parse(base).ok();
    url.as_ref()
        .and_then(reqwest::Url::host_str)
        .is_some_and(|h| h == "api.openai.com" || h.ends_with(".api.openai.com"))
}

/// Whether nothing can be asked of this kind of provider without a key.
pub fn needs_key(kind: ProviderKind) -> bool {
    match kind {
        ProviderKind::Anthropic | ProviderKind::Openai | ProviderKind::Kimi => true,
        ProviderKind::OpenaiCompatible | ProviderKind::Local => false,
    }
}

/// Builds the provider `name` from its config, with its key (if it has
/// one) already read from the secret store.
pub fn build(
    name: &str,
    cfg: &ProviderConfig,
    key: Option<SecretString>,
) -> Result<Arc<dyn Provider>, ProviderError> {
    let base = base_url(cfg).map(str::to_owned).ok_or_else(|| {
        ProviderError::new(
            ErrorKind::Config,
            format!(
                "provider {name}: a {} provider needs `base-url` in [agents.providers.{name}]",
                cfg.kind
            ),
        )
    })?;
    if base.starts_with("https://") && !http::tls_available() {
        return Err(ProviderError::new(
            ErrorKind::Config,
            format!("provider {name}: this build of TermOS has no TLS, so it cannot reach {base}"),
        ));
    }
    let mut redactor = Redactor::new();
    if let Some(key) = &key {
        redactor.add(key);
    }
    check_api(name, cfg)?;
    let key = match (cfg.kind, key) {
        (kind, None) if needs_key(kind) => return Err(missing_key(name)),
        (_, key) => key,
    };
    let api: Box<dyn Api> = match (cfg.kind, key) {
        (ProviderKind::Anthropic, Some(key)) => Box::new(anthropic::Anthropic::new(cfg, base, key)),
        (_, key) if uses_responses(cfg) => {
            let own = is_openais_own(&base);
            Box::new(responses::Responses::new(
                openai::OpenAi::new(cfg, base, key),
                own,
            ))
        }
        (_, key) => Box::new(openai::OpenAi::new(cfg, base, key)),
    };
    Ok(Arc::new(Client {
        name: name.to_owned(),
        kind: cfg.kind,
        api,
        windows: Windows::new(cfg),
        redactor,
    }))
}

fn missing_key(name: &str) -> ProviderError {
    ProviderError::new(
        ErrorKind::Config,
        format!(
            "provider {name} needs an API key: add `key = \"keyring:{name}\"` to \
             [agents.providers.{name}] and run `termos secret set {name}`"
        ),
    )
}

/// The price for `model`: the config's, else the provider's list.
pub fn price_for(cfg: &ProviderConfig, model: &str, listed: Option<&ModelInfo>) -> Option<Price> {
    cfg.prices.get(model).copied().or_else(|| {
        listed.and_then(|m| m.price).map(|p| Price {
            input: p.input,
            output: p.output,
            cache_read: None,
            cache_write: None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_uses_cache_prices_when_given() {
        let usage = Usage {
            input: 1_000_000,
            output: 500_000,
            cache_read: 2_000_000,
            cache_write: 0,
        };
        let plain = Price {
            input: 3.0,
            output: 15.0,
            cache_read: None,
            cache_write: None,
        };
        assert!((usage.cost(&plain) - (3.0 + 7.5 + 6.0)).abs() < 1e-9);
        let cached = Price {
            cache_read: Some(0.3),
            ..plain
        };
        assert!((usage.cost(&cached) - (3.0 + 7.5 + 0.6)).abs() < 1e-9);
    }

    #[test]
    fn who_makes_a_model_keeps_its_marks_apart() {
        for (kind, address, reads) in [
            (ProviderKind::Anthropic, None, false),
            (
                ProviderKind::Anthropic,
                Some("https://api.anthropic.com/"),
                false,
            ),
            (ProviderKind::Kimi, None, false),
            (ProviderKind::Openai, None, false),
            (
                ProviderKind::Openai,
                Some("https://eu.api.openai.com/v1"),
                false,
            ),
            // The same API from another server.
            (ProviderKind::Openai, Some("http://127.0.0.1:8080/v1"), true),
            (ProviderKind::Anthropic, Some("http://127.0.0.1:8080"), true),
            (
                ProviderKind::OpenaiCompatible,
                Some("https://lab.example/v1"),
                true,
            ),
            (ProviderKind::Local, None, true),
        ] {
            let cfg = ProviderConfig {
                base_url: address.map(str::to_owned),
                ..ProviderConfig::new(kind)
            };
            assert_eq!(reads_marks(&cfg), reads, "{kind:?} {address:?}");
        }
    }

    /// What TermOS adds goes to the model with the user's words, and is never
    /// taken for them.
    #[test]
    fn what_termos_adds_is_sent_and_is_nobodys_words() {
        let text = |t: &str| Block::Text { text: t.into() };
        let m = Message {
            role: Role::User,
            content: vec![
                Block::Context {
                    name: "Rules: AGENTS.md".into(),
                    text: "Use tabs.".into(),
                },
                text("Fix it."),
                // After an answer that was cancelled.
                text("And the tests."),
            ],
        };
        assert_eq!(m.text(), "Fix it.\n\nAnd the tests.");
        let req = ChatRequest {
            model: "fixture-model".into(),
            messages: Arc::new(vec![m.clone()]),
            ..ChatRequest::default()
        };
        for kind in [
            ProviderKind::Openai,
            ProviderKind::Kimi,
            ProviderKind::Local,
        ] {
            let body = openai::request_body(&req, kind, None);
            assert_eq!(
                body["messages"],
                json!([{"role": "user", "content": "Use tabs.\n\nFix it.\n\nAnd the tests."}])
            );
        }
        let body = anthropic::request_body(&req, 100);
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [
                {"type": "text", "text": "Use tabs."},
                {"type": "text", "text": "Fix it."},
                {"type": "text", "text": "And the tests."},
            ]}])
        );
        let saved = serde_json::to_value(&m).expect("json");
        assert_eq!(saved["content"][0]["type"], "context");
        assert_eq!(serde_json::from_value::<Message>(saved).expect("back"), m);
        // The pieces of an answer belong together.
        let answer = Message {
            role: Role::Assistant,
            content: vec![text("Do"), text("ne.")],
        };
        assert_eq!(answer.text(), "Done.");
    }

    /// The model has used the tools, so they are named also when it may call
    /// none; and nothing is said of it otherwise.
    #[test]
    fn no_calls_is_said_in_each_api() {
        let tool = ToolSpec {
            name: "list_dir".into(),
            description: "List a folder".into(),
            schema: json!({"type": "object"}),
        };
        let req = |no_calls, tools: Vec<ToolSpec>| ChatRequest {
            messages: Arc::new(vec![Message::user_text("hi")]),
            tools: Arc::new(tools),
            no_calls,
            ..ChatRequest::default()
        };
        let bodies = |req: &ChatRequest| {
            [
                anthropic::request_body(req, 100),
                openai::request_body(req, ProviderKind::Local, None),
                responses::plain_body(req),
            ]
        };
        let none = json!({"type": "none"});
        let with = bodies(&req(true, vec![tool.clone()]));
        assert_eq!(
            with.clone().map(|b| b["tool_choice"].clone()),
            [none, json!("none"), json!("none")]
        );
        let without = bodies(&req(false, vec![tool]));
        for (mut with, without) in with.into_iter().zip(without) {
            assert!(without["tool_choice"].is_null());
            with.as_object_mut().expect("object").remove("tool_choice");
            assert_eq!(with, without, "all else is the same");
        }
        // Without tools the field is refused.
        for body in bodies(&req(true, Vec::new())) {
            assert!(body["tool_choice"].is_null());
        }
    }

    #[test]
    fn openais_own_address_gets_responses() {
        let chosen = |kind, base: Option<&str>, api| {
            let mut cfg = ProviderConfig::new(kind);
            cfg.api = api;
            cfg.base_url = base.map(str::to_owned);
            check_api("lab", &cfg).map(|()| uses_responses(&cfg))
        };
        let own = ProviderKind::Openai;
        for base in [
            None,
            Some("https://api.openai.com/v1"),
            Some("https://API.OpenAI.com"),
            Some("https://eu.api.openai.com/v1"),
            Some("https://api.openai.com:443/v1/"),
        ] {
            assert_eq!(chosen(own, base, None), Ok(true), "{base:?}");
            assert_eq!(chosen(own, base, Some(OpenaiApi::Chat)), Ok(false));
        }
        for base in [
            "https://proxy.example/v1",
            "https://name.openai.azure.com/openai/v1",
            "https://api.openai.com.example/v1",
            "https://api.openai.com@box/v1",
            "https://box/api.openai.com/v1",
            "https://notapi.openai.com/v1",
        ] {
            assert_eq!(chosen(own, Some(base), None), Ok(false), "{base}");
            let said = chosen(own, Some(base), Some(OpenaiApi::Responses));
            assert_eq!(said, Ok(true), "{base}");
        }
        for kind in [ProviderKind::OpenaiCompatible, ProviderKind::Kimi] {
            let openais = Some("https://api.openai.com/v1");
            assert_eq!(chosen(kind, openais, None), Ok(false));
            assert_eq!(chosen(kind, None, Some(OpenaiApi::Responses)), Ok(true));
        }
        for (kind, api) in [
            (ProviderKind::Anthropic, OpenaiApi::Chat),
            (ProviderKind::Anthropic, OpenaiApi::Responses),
            (ProviderKind::Local, OpenaiApi::Responses),
        ] {
            let e = chosen(kind, None, Some(api)).expect_err("no such API");
            assert_eq!(e.kind, ErrorKind::Config);
            assert!(e.message.contains("[agents.providers.lab]"), "{e}");
        }
        assert_eq!(chosen(ProviderKind::Anthropic, None, None), Ok(false));
        assert_eq!(chosen(ProviderKind::Local, None, None), Ok(false));
        assert_eq!(
            chosen(ProviderKind::Local, None, Some(OpenaiApi::Chat)),
            Ok(false)
        );
    }

    #[test]
    fn other_tools_have_another_hash() {
        let tool = |description: &str| ToolSpec {
            name: "list_dir".into(),
            description: description.into(),
            schema: json!({"type": "object"}),
        };
        let one = tools_hash(&[tool("List a folder")]);
        assert_eq!(one, tools_hash(&[tool("List a folder")]));
        assert_eq!(one.len(), 32);
        assert_ne!(one, tools_hash(&[tool("List a directory")]));
        assert_ne!(one, tools_hash(&[]));
    }

    #[test]
    fn history_round_trips_through_json() {
        let m = Message {
            role: Role::Assistant,
            content: vec![
                Block::Opaque {
                    provider: "anthropic".into(),
                    raw: serde_json::json!({"type": "thinking", "thinking": "", "signature": "sig"}),
                    shown: None,
                },
                Block::Text { text: "hi".into() },
                Block::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({"path": "a"}),
                },
            ],
        };
        let json = serde_json::to_string(&m).expect("json");
        assert_eq!(serde_json::from_str::<Message>(&json).expect("back"), m);
    }
}
