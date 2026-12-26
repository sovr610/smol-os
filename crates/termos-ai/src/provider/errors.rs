// SPDX-License-Identifier: GPL-3.0-or-later
//! What went wrong talking to a provider, and what the user can do about it.
//!
//! The APIs name their errors in different places (`code`, `type`,
//! `metadata.error_type`…), some only in words, and in a refusal or in the
//! middle of a stream. All of them are read here, the names first. Fuzzed by
//! `fuzz/fuzz_targets/provider_errors.rs`.

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use reqwest::header::HeaderMap;
use serde_json::Value;
use termos_core::config::agents::{OpenaiApi, ProviderConfig, ProviderKind};

/// The longest a server is waited for. When it asks for more, the user is
/// told when to come back.
pub const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// The most of a server's own words that is shown.
const SHOWN: usize = 500;

const ROUTERS_LOG: &str = "Its log is in TermOS's log folder (`models.log`).";

/// What went wrong talking to a provider. Its text is cut, as some servers
/// send back all they were sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", cut(.message))]
pub struct ProviderError {
    pub kind: ErrorKind,
    /// The API's own words, after its HTTP status where it refused. Whole,
    /// until the key is taken out of it.
    pub message: String,
    /// The HTTP status, also one that was given inside a stream.
    pub status: Option<u16>,
    /// The API's own name for it (`context_length_exceeded`).
    pub code: Option<String>,
    /// How long the server wants us to wait.
    pub retry_after: Option<Duration>,
    /// The server says that trying again is of no use.
    pub final_word: bool,
    /// The sizes, for [`ErrorKind::TooLong`].
    pub too_long: Option<TooLong>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The key is missing, refused, or may not do this (401/403).
    Auth,
    /// The account has no credit left, or is at its spending limit.
    NoCredit,
    /// Too many requests, or the service is overloaded: try later.
    RateLimited,
    /// The provider failed (5xx).
    Server,
    /// The conversation does not fit into the model's window.
    TooLong,
    /// The request was refused (4xx): a bad model name, a setting…
    Request,
    /// Could not connect, or the connection broke.
    Network,
    /// The answer was not what the API documents.
    Protocol,
    /// Not configured well enough to talk to the provider.
    Config,
}

/// How long a refused conversation was, as far as the server said it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TooLong {
    /// Tokens sent.
    pub sent: Option<u64>,
    /// Tokens the model takes, conversation and reply together.
    pub limit: Option<u32>,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
            code: None,
            retry_after: None,
            final_word: false,
            too_long: None,
        }
    }

    /// Worth trying the same request again after a pause.
    pub fn retryable(&self) -> bool {
        !self.final_word
            && matches!(
                self.kind,
                ErrorKind::RateLimited | ErrorKind::Server | ErrorKind::Network
            )
    }

    /// Something that a model had read before it thought has changed since,
    /// and Anthropic's API does not take that thinking back. It has no code
    /// for it: its documents say to look for these words.
    pub fn thinking_is_bound(&self) -> bool {
        self.message.contains("bound to a different conversation")
    }

    /// How long to wait before the same request is sent again: what the
    /// server says, else `planned`. `None`: it is not sent again.
    pub fn wait(&self, planned: Duration) -> Option<Duration> {
        if !self.retryable() {
            return None;
        }
        match self.retry_after {
            Some(w) => (w <= LONGEST_WAIT).then_some(w),
            None => Some(planned),
        }
    }

    /// What the user reads in a conversation with the provider `name`: what
    /// is wrong, and what to do.
    pub fn for_user(&self, name: &str, cfg: &ProviderConfig) -> String {
        self.with_advice(name, cfg, true)
    }

    /// The same where nobody can go on with the conversation: `termos agent
    /// ask`, a task of the harness.
    pub fn for_asker(&self, name: &str, cfg: &ProviderConfig) -> String {
        self.with_advice(name, cfg, false)
    }

    fn with_advice(&self, name: &str, cfg: &ProviderConfig, window: bool) -> String {
        let later = self.retry_after.filter(|w| *w > LONGEST_WAIT);
        let other_api = |api: &str| {
            let again = if window {
                ", then open the conversation again"
            } else {
                ""
            };
            format!("`api = \"{api}\"` in [agents.providers.{name}]{again}.")
        };
        let then = match (self.kind, later) {
            (ErrorKind::RateLimited, Some(w)) => {
                format!("It takes requests again in {}.", in_words(w))
            }
            (ErrorKind::TooLong, _) => {
                let more = if super::uses_router(cfg) {
                    ", or give it more room (`[models] context` in config.toml)"
                } else if own_server(cfg) {
                    ", or give the model a larger context on its server"
                } else {
                    ""
                };
                // Whoever says it has left out what may be.
                let less = if window {
                    "send `n` to start a new one"
                } else {
                    "ask for less at once"
                };
                format!("Nothing more of it can be left out: {less}{more}.")
            }
            (ErrorKind::Request, _) if self.names_the_other_api(cfg) => {
                let newer = super::uses_responses(cfg);
                let other = other_api(if newer { "chat" } else { "responses" });
                format!("Set {other}")
            }
            _ if self.may_be_the_api(cfg) => {
                let other = other_api("chat");
                format!("If {name} does not have OpenAI's Responses API, set {other}")
            }
            (ErrorKind::Request, _) if self.status == Some(403) => {
                "Say it in other words, or use another model.".to_owned()
            }
            (ErrorKind::Request, _) if self.status == Some(404) => {
                let how = if window {
                    "; open the agent again to use one"
                } else {
                    ""
                };
                format!("`termos agent models {name}` lists its models{how}.")
            }
            _ if !window => String::new(),
            (ErrorKind::Auth, _) if super::uses_router(cfg) => {
                "Open the conversation again.".to_owned()
            }
            (ErrorKind::Auth, _) => "Then open the conversation again.".to_owned(),
            (ErrorKind::NoCredit, _) => "Then send a message to go on.".to_owned(),
            (ErrorKind::RateLimited, None) => {
                "Wait a little, then send a message to go on.".to_owned()
            }
            (ErrorKind::Server | ErrorKind::Network, _) => {
                "Send a message to try again.".to_owned()
            }
            (ErrorKind::Request, _) => "If it stays that way, start a new conversation.".to_owned(),
            (ErrorKind::Protocol | ErrorKind::Config, _) => String::new(),
        };
        format!("{} {then}", self.what(name, cfg))
            .trim_end()
            .to_owned()
    }

    /// What the user reads when the provider `name` could not say which
    /// models it has.
    pub fn while_listing(&self, name: &str, cfg: &ProviderConfig) -> String {
        match self.kind {
            // Not every server has such a list.
            ErrorKind::Request => format!("{name} does not list its models ({self})."),
            _ if self.status == Some(404) => format!(
                "{name} does not list its models ({self}). {}",
                who_answered(name, cfg)
            ),
            _ => self.what(name, cfg),
        }
    }

    fn what(&self, name: &str, cfg: &ProviderConfig) -> String {
        match self.kind {
            ErrorKind::Auth => match &cfg.key {
                _ if super::uses_router(cfg) => {
                    format!("The model router was started again ({self}).")
                }
                None => format!(
                    "{name} wants an API key ({self}): store it with `termos secret set {name}` \
                     and add `key = \"keyring:{name}\"` to [agents.providers.{name}]."
                ),
                Some(k) if self.status == Some(403) => format!(
                    "{name} does not let this key do that ({self}): look up at the provider what \
                     it may do, or store another with `termos secret set {}`.",
                    k.name()
                ),
                Some(k) => format!(
                    "{name} refused the API key ({self}): store the right one with \
                     `termos secret set {}`.",
                    k.name()
                ),
            },
            ErrorKind::NoCredit => format!(
                "The account at {name} has no credit left, or is at its spending limit ({self}): \
                 add credit or raise the limit there."
            ),
            ErrorKind::RateLimited if self.overloaded() => {
                format!("{name} is overloaded ({self}).")
            }
            ErrorKind::RateLimited => format!("{name} had too many requests ({self})."),
            ErrorKind::Server => format!("{name} failed ({self})."),
            ErrorKind::TooLong => {
                format!("The conversation is too long for the model ({self}).")
            }
            ErrorKind::Request => format!("{name} refused the request ({self})."),
            ErrorKind::Network => {
                let check = if super::uses_router(cfg) {
                    ROUTERS_LOG
                } else if own_server(cfg) {
                    "Is its server running?"
                } else {
                    "Is this computer online?"
                };
                format!("The connection to {name} failed ({self}). {check}")
            }
            ErrorKind::Protocol => format!(
                "{name} gave an answer that TermOS does not understand ({self}). {}",
                who_answered(name, cfg)
            ),
            ErrorKind::Config => self.message.clone(),
        }
    }

    /// OpenAI, asked by one of its APIs for what only the other one does, says
    /// where to go.
    fn names_the_other_api(&self, cfg: &ProviderConfig) -> bool {
        let other = if super::uses_responses(cfg) {
            "v1/chat/completions"
        } else {
            "v1/responses"
        };
        !matches!(cfg.kind, ProviderKind::Anthropic | ProviderKind::Local)
            && self.message.contains(other)
    }

    /// Whether the server may not have the API that the config says it has.
    fn may_be_the_api(&self, cfg: &ProviderConfig) -> bool {
        let no_address = matches!(self.status, Some(404 | 405 | 501));
        let of_the_model = self.message.to_lowercase().contains("model");
        cfg.api == Some(OpenaiApi::Responses)
            && match self.kind {
                ErrorKind::Protocol => true,
                ErrorKind::Request => no_address && !of_the_model,
                _ => false,
            }
    }

    fn overloaded(&self) -> bool {
        matches!(self.status, Some(503 | 529))
            || self
                .code
                .as_deref()
                .is_some_and(|c| c.contains("overloaded"))
    }
}

fn cut(message: &str) -> std::borrow::Cow<'_, str> {
    match message.char_indices().nth(SHOWN) {
        Some((end, _)) => format!("{}…", &message[..end]).into(),
        None => message.into(),
    }
}

/// Where to look when what answers has no such API.
fn who_answered(name: &str, cfg: &ProviderConfig) -> String {
    if super::uses_router(cfg) {
        ROUTERS_LOG.to_owned()
    } else if cfg.base_url.is_some() {
        format!("Is the `base-url` in [agents.providers.{name}] right?")
    } else {
        "Did something else answer: a proxy, or a network that wants you to sign in?".to_owned()
    }
}

/// A server of the user's own, which they can start and set up. Nobody sells
/// models without TLS.
fn own_server(cfg: &ProviderConfig) -> bool {
    let plain = |u: &str| u.starts_with("http://");
    cfg.kind == ProviderKind::Local || cfg.base_url.as_deref().is_some_and(plain)
}

fn in_words(d: Duration) -> String {
    match d.as_secs().div_ceil(60) {
        0..=1 => "a minute".to_owned(),
        m @ 2..=119 => format!("{m} minutes"),
        m @ 120..=2880 => format!("{} hours", m.div_ceil(60)),
        m => format!("{} days", m.div_ceil(24 * 60)),
    }
}

/// The error of a request that was refused with `status`.
pub(crate) fn refused(status: u16, headers: &HeaderMap, body: &str) -> ProviderError {
    let page = web_page(body);
    let json = match &page {
        Some(page) => page.as_str().into(),
        None => serde_json::from_str::<Value>(body).unwrap_or_else(|_| body.into()),
    };
    let mut e = read(Some(status), &json);
    // Whoever wrote it knows nothing of keys and models.
    if page.is_some() && (e.kind == ErrorKind::Request || status == 403) {
        e.kind = ErrorKind::Protocol;
    }
    let header = |name: &str| headers.get(name)?.to_str().ok().map(str::to_owned);
    if let Some(wait) = told_to_wait(&header) {
        e.retry_after = Some(wait);
    }
    e.final_word = header("x-should-retry").as_deref() == Some("false");
    e.message = format!("HTTP {status}: {}", e.message)
        .trim_end()
        .to_owned();
    e
}

/// What is said of `body` where it is a page for people: a proxy wrote it, or
/// a server that has its API at another address.
pub(super) fn web_page(body: &str) -> Option<String> {
    static HTML: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^\s*(?:<!doctype html|<html)").expect("a fixed pattern"));
    static TITLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>([^<]*)").expect("a fixed pattern"));
    if !HTML.is_match(body) {
        return None;
    }
    let title = TITLE.captures(body).map(|c| {
        let words: Vec<&str> = c[1].split_whitespace().collect();
        words.join(" ")
    });
    Some(match title.filter(|t| !t.is_empty()) {
        Some(t) => format!("a web page, \"{t}\""),
        None => "a web page".to_owned(),
    })
}

/// The error in an event of a stream: `event` is its JSON, or the part of it
/// that has the `error`.
pub fn in_stream(event: &Value) -> ProviderError {
    read(None, event)
}

fn text(v: Option<&Value>) -> Option<&str> {
    Some(v?.as_str()?.trim()).filter(|t| !t.is_empty())
}

/// What an API says of an error, in any of the forms they use.
fn read(status: Option<u16>, body: &Value) -> ProviderError {
    // Gemini puts it into a list.
    let body = body.as_array().and_then(|a| a.first()).unwrap_or(body);
    let error = body.get("error").filter(|e| !e.is_null()).unwrap_or(body);
    let at = |path: &str| error.pointer(path).filter(|v| !v.is_null());
    // OpenRouter hands on what the model's own provider said.
    let theirs = at("/metadata/raw").map(|raw| match raw.as_str() {
        Some(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| s.into()),
        None => raw.clone(),
    });
    let theirs = theirs.map(|raw| Box::new(read(None, &raw)));
    // The most exact name first. A flat event says `"type": "error"`.
    let names: Vec<&str> = [
        at("/metadata/error_type"),
        at("/error_type"),
        body.get("error_type"),
        at("/details/error_code"),
        at("/code"),
        at("/type"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .filter(|n| *n != "error" && !n.is_empty() && n.parse::<u16>().is_err())
    .collect();
    let status = status.filter(|s| *s >= 400).or_else(|| {
        [at("/code"), body.get("status")]
            .into_iter()
            .flatten()
            .find_map(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| (400..600).contains(n))
    });
    let said = text(at("/message"))
        .or_else(|| text(Some(error)))
        .or_else(|| text(body.get("detail")))
        .or_else(|| names.first().copied());
    let mut said = match said {
        Some(s) => s.to_owned(),
        // Not all of an answer whose `error` is empty.
        None if error.as_object().is_some_and(|o| !o.is_empty())
            && body.get("error").is_none_or(|e| !e.is_null()) =>
        {
            error.to_string()
        }
        None => "the server gave no reason".to_owned(),
    };
    if let Some(t) = theirs.as_ref().filter(|t| !said.contains(&t.message)) {
        said = format!("{said}: {}", t.message);
    }
    // Written by the server: nothing in it may act on a terminal.
    let message = termos_core::trust::visible(&said);
    let words = said.to_lowercase();
    let kind = match theirs.as_ref().map(|t| t.kind) {
        Some(k @ (ErrorKind::TooLong | ErrorKind::NoCredit)) => k,
        _ => kind(status, &names, &words, error),
    };
    let mut e = ProviderError::new(kind, message);
    e.status = status;
    e.code = names
        .first()
        .map(|n| (*n).to_owned())
        .or_else(|| theirs.as_ref()?.code.clone());
    if kind == ErrorKind::TooLong {
        e.too_long = Some(sizes(error, &said));
    }
    if kind == ErrorKind::RateLimited {
        let headers = at("/headers")
            .or_else(|| at("/metadata/headers"))
            .or_else(|| body.get("headers"))
            .and_then(Value::as_object);
        let header = |name: &str| {
            let (_, v) = headers?
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))?;
            Some(v.as_str().map_or_else(|| v.to_string(), str::to_owned))
        };
        e.retry_after = told_to_wait(&header).or_else(|| wait_in_words(&words));
    }
    e
}

fn kind(status: Option<u16>, names: &[&str], words: &str, error: &Value) -> ErrorKind {
    let named = |wanted: &[&str]| names.iter().any(|n| wanted.contains(n));
    let says = |phrases: &[&str]| phrases.iter().any(|p| words.contains(p));
    if named(&[
        "context_length_exceeded",
        "exceed_context_size_error",
        "request_too_large",
    ]) || status == Some(413)
        // OpenAI, for more than the account may send in a minute: called a
        // rate limit, but it does not pass later either.
        || says(&["request too large"])
    {
        return ErrorKind::TooLong;
    }
    if status == Some(402)
        || named(&[
            "insufficient_quota",
            "credit_balance_exhausted",
            "billing_error",
            "billing_hard_limit_reached",
            "billing_not_active",
            "enforced_spend_limit_reached",
            "exceeded_current_quota_error",
        ])
        || names.iter().any(|n| n.ends_with("_spend_limit_exceeded"))
        // Anthropic (a 400 for a limit the user has set), OpenRouter (a 403
        // for a key's own limit).
        || says(&[
            "credit balance is too low",
            "api usage limits",
            "key limit exceeded",
        ])
    {
        return ErrorKind::NoCredit;
    }
    let busy = named(&[
        "rate_limit_error",
        "rate_limit_exceeded",
        "rate_limit_reached_error",
        "slow_down",
        "server_is_overloaded",
        "overloaded_error",
        "engine_overloaded_error",
    ]);
    // LM Studio, with a status of 200.
    if says(&["unexpected endpoint or method"]) {
        return ErrorKind::Protocol;
    }
    match status {
        Some(401) => return ErrorKind::Auth,
        Some(403) => {
            // OpenRouter uses it for what a model's moderation refused.
            let moderated = error
                .pointer("/metadata")
                .is_some_and(|m| m.get("reasons").is_some() || m.get("flagged_input").is_some());
            return if moderated || says(&["moderation"]) {
                ErrorKind::Request
            } else {
                ErrorKind::Auth
            };
        }
        // Of the address, not of a model: `/v1` is missing in it, mostly.
        Some(404)
            if named(&["unknown_url"])
                || ["not found", "file not found", "404 page not found"].contains(&words)
                || words.starts_with("invalid url") =>
        {
            return ErrorKind::Protocol;
        }
        Some(404) => return ErrorKind::Request,
        Some(429 | 529) => return ErrorKind::RateLimited,
        // It took too long, or something else was in the way: like a failure,
        // another try can pass.
        Some(408 | 409) => return ErrorKind::Server,
        _ if busy => return ErrorKind::RateLimited,
        _ => {}
    }
    if says_too_long(status, words) {
        return ErrorKind::TooLong;
    }
    // Gemini and xAI answer 400.
    if matches!(status, None | Some(400))
        && says(&["api key not valid", "invalid api key", "incorrect api key"])
    {
        return ErrorKind::Auth;
    }
    match status {
        // "Not supported" does not change by asking again.
        Some(501) => ErrorKind::Request,
        Some(500..) => ErrorKind::Server,
        Some(_) => ErrorKind::Request,
        None if named(&[
            "authentication_error",
            "invalid_authentication_error",
            "invalid_api_key",
            "permission_error",
            "permission_denied_error",
        ]) =>
        {
            ErrorKind::Auth
        }
        None if names.iter().any(|n| {
            n.starts_with("invalid_")
                || n.starts_with("unsupported_")
                || n.contains("policy")
                || [
                    "BadRequestError",
                    "NotFoundError",
                    "not_found_error",
                    "model_not_found",
                    "not_supported_error",
                    "content_filter",
                    "data_residency_mismatch",
                ]
                .contains(n)
        }) =>
        {
            ErrorKind::Request
        }
        // What breaks off an answer is mostly the server's own trouble.
        None => ErrorKind::Server,
    }
}

/// Whether the words say so, for the servers that have no name for it.
fn says_too_long(status: Option<u16>, words: &str) -> bool {
    // llama.cpp, when the conversations of all its users together have no
    // more room: this one is not too long.
    if status.is_some_and(|s| s >= 500) && words.contains("context size has been exceeded") {
        return false;
    }
    // About the reply, which is a setting (vLLM, and output limits).
    if words.contains("max_tokens") && words.contains("is too large")
        || words.contains("output token limit")
    {
        return false;
    }
    let says = |all: &[&str]| all.iter().any(|p| words.contains(p));
    says(&[
        "prompt is too long",
        "prompt too long",
        "input is too long",
        "token length too long",
        "context the overflows",
        "maximum prompt length",
        "reduce the length of the messages",
    ]) || says(&[
        "context length",
        "context size",
        "context window",
        "context limit",
        "token limit",
        "token count",
    ]) && says(&[
        "exceed",
        "maximum",
        "too long",
        "too large",
        "larger than",
        "greater than",
    ])
}

/// What the server took and what it got: from its fields, else its words.
fn sizes(error: &Value, said: &str) -> TooLong {
    static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:maximum (?:context|prompt) length (?:is|of)|context size \(|token limit:|context window (?:is|of)|tokens allowed \(|exceeds the limit of|>)\s*([\d,]+)|([\d,]+) maximum context length|limit ([\d,]+), requested",
        )
        .expect("a fixed pattern")
    });
    // Not what is counted in characters.
    static SENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)requested: ([\d,]+)|context limit: ([\d,]+)|token count (?:of |\()([\d,]+)|limit [\d,]+, requested ([\d,]+)|(?:too long: |contains (?:at least )?|resulted in |requested |request \(|input \(|request has )([\d,]+) (?:input )?tokens",
        )
        .expect("a fixed pattern")
    });
    // Of "you requested 5000 tokens (4000 in the messages, …)" the part that
    // is the conversation.
    static OF_IT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\(([\d,]+) (?:in (?:the|your) (?:messages|prompt)|of text input)")
            .expect("a fixed pattern")
    });
    let field = |name: &str| error.get(name).and_then(Value::as_u64);
    // A request's size in bytes says nothing about its tokens.
    let of_tokens = said.to_lowercase().contains("token");
    let found = |r: &Regex| {
        let all = r.captures(said).filter(|_| of_tokens)?;
        let n = all.iter().skip(1).flatten().next()?;
        n.as_str().replace(',', "").parse::<u64>().ok()
    };
    TooLong {
        sent: field("n_prompt_tokens")
            .or_else(|| found(&OF_IT))
            .or_else(|| found(&SENT)),
        limit: field("n_ctx")
            .or_else(|| found(&LIMIT))
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0),
    }
}

/// `seconds` as a server says them. `None` for what is no time to wait: with
/// "now", all tries would be gone at once.
fn a_while(seconds: f64) -> Option<Duration> {
    (seconds.is_finite() && seconds > 0.0)
        .then(|| Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
}

/// `retry-after-ms`, else `Retry-After`: seconds, or a date.
fn told_to_wait(header: &dyn Fn(&str) -> Option<String>) -> Option<Duration> {
    let number = |name: &str| header(name)?.trim().parse::<f64>().ok();
    if let Some(ms) = number("retry-after-ms").and_then(|ms| a_while(ms / 1000.0)) {
        return Some(ms);
    }
    if let Some(s) = number("retry-after") {
        return a_while(s);
    }
    let date = header("retry-after")?;
    let at = jiff::fmt::rfc2822::parse(date.trim()).ok()?.timestamp();
    a_while(at.duration_since(jiff::Timestamp::now()).as_secs_f64())
}

/// "Please try again in 6m0s": inside a stream there are no headers.
fn wait_in_words(words: &str) -> Option<Duration> {
    static START: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:try again|retry) (?:in|after) ").expect("a fixed pattern")
    });
    static PART: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([\d.]+) ?(ms|milli|s|m|h)").expect("a fixed pattern"));
    let mut rest = &words[START.find(words)?.end()..];
    let mut all = 0.0;
    while let Some(c) = PART.captures(rest) {
        let unit = match &c[2] {
            "ms" | "milli" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            _ => 3600.0,
        };
        all += c[1].parse::<f64>().ok()? * unit;
        rest = &rest[c[0].len()..];
    }
    a_while(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;
    use termos_core::config::agents::SecretRef;

    fn no_headers() -> HeaderMap {
        HeaderMap::new()
    }

    fn headers(all: &[(&'static str, &str)]) -> HeaderMap {
        all.iter()
            .map(|(k, v)| {
                let v = reqwest::header::HeaderValue::from_str(v).expect("a value");
                (reqwest::header::HeaderName::from_static(k), v)
            })
            .collect()
    }

    /// Each server's own way to say that a conversation is too long, as a
    /// refusal and inside a stream.
    #[test]
    fn a_conversation_that_is_too_long_is_known_by_name_or_words() {
        let too_long = |status, body: &str, sent: Option<u64>, limit: Option<u32>| {
            let e = refused(status, &no_headers(), body);
            assert_eq!(e.kind, ErrorKind::TooLong, "{body}");
            assert_eq!(e.too_long, Some(TooLong { sent, limit }), "{body}");
            assert!(!e.retryable() && e.wait(Duration::ZERO).is_none(), "{body}");
            let v: Value = serde_json::from_str(body).expect("json");
            let e = in_stream(&v);
            assert_eq!(e.kind, ErrorKind::TooLong, "in a stream: {body}");
            assert_eq!(e.too_long, Some(TooLong { sent, limit }), "{body}");
        };
        // llama.cpp.
        too_long(
            400,
            r#"{"error":{"code":400,"type":"exceed_context_size_error","message":"request (14290 tokens) exceeds the available context size (8192 tokens), try increasing it","n_prompt_tokens":14290,"n_ctx":8192}}"#,
            Some(14290),
            Some(8192),
        );
        // The same where only the words came through.
        too_long(
            400,
            r#"{"error":"request (14290 tokens) exceeds the available context size (8192 tokens), try increasing it"}"#,
            Some(14290),
            Some(8192),
        );
        // Anthropic.
        too_long(
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 215000 tokens > 200000 maximum"}}"#,
            Some(215_000),
            Some(200_000),
        );
        too_long(
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 197000 + 8192 > 200000, decrease input length or `max_tokens` and try again"}}"#,
            Some(197_000),
            Some(200_000),
        );
        // OpenAI, by name and with nothing but words.
        too_long(
            400,
            r#"{"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.","type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}"#,
            None,
            None,
        );
        too_long(
            400,
            r#"{"error":{"message":"This model's maximum context length is 128,000 tokens. However, your messages resulted in 130,412 tokens. Please reduce the length of the messages.","type":"invalid_request_error","param":"messages","code":null}}"#,
            Some(130_412),
            Some(128_000),
        );
        // vLLM: tokens, characters, and an older one without `error`.
        too_long(
            400,
            r#"{"error":{"message":"This model's maximum context length is 4096 tokens. However, your prompt contains at least 5120 input tokens.","type":"BadRequestError","param":"input_tokens","code":400}}"#,
            Some(5120),
            Some(4096),
        );
        too_long(
            400,
            r#"{"error":{"message":"This model's maximum context length is 4096 tokens. However, your prompt contains 999999 characters.","type":"BadRequestError","param":"input_text","code":400}}"#,
            None,
            Some(4096),
        );
        too_long(
            400,
            r#"{"object":"error","message":"This model's maximum context length is 4096 tokens. However, you requested 5120 tokens (4500 in the messages, 620 in the completion). Please reduce the length of the messages or completion.","type":"BadRequestError","param":null,"code":400}"#,
            Some(4500),
            Some(4096),
        );
        // Moonshot.
        too_long(
            400,
            r#"{"error":{"message":"Invalid request: Your request exceeded model token limit: 262144 (requested: 269178)","type":"invalid_request_error"}}"#,
            Some(269_178),
            Some(262_144),
        );
        too_long(
            400,
            r#"{"error":{"message":"Input token length too long","type":"invalid_request_error"}}"#,
            None,
            None,
        );
        // OpenRouter, by name, and with what the model's provider said.
        too_long(
            400,
            r#"{"error":{"message":"This endpoint cannot take it","code":400,"metadata":{"error_type":"context_length_exceeded"}}}"#,
            None,
            None,
        );
        too_long(
            400,
            r#"{"error":{"message":"Provider returned error","code":400,"metadata":{"provider_name":"X","raw":"{\"error\":{\"message\":\"prompt is too long: 9000 tokens > 8192 maximum\"}}"}}}"#,
            Some(9000),
            Some(8192),
        );
        too_long(
            400,
            r#"{"error":{"code":"invalid_prompt","message":"Too much"},"error_type":"context_length_exceeded"}"#,
            None,
            None,
        );
        too_long(
            400,
            r#"{"error":{"message":"This endpoint's maximum context length is 131072 tokens. However, you requested about 140000 tokens (139000 of text input, 1000 in the output). Please reduce the length of either one.","code":400}}"#,
            Some(139_000),
            Some(131_072),
        );
        // More servers that people use with TermOS: xAI, Gemini, Mistral,
        // Copilot, Bedrock.
        too_long(
            400,
            r#"{"code":"Client specified an invalid argument","error":"This model's maximum prompt length is 131072 but the request contains 537812 tokens."}"#,
            Some(537_812),
            Some(131_072),
        );
        too_long(
            400,
            r#"[{"error":{"code":400,"message":"The input token count (1196265) exceeds the maximum number of tokens allowed (1048575).","status":"INVALID_ARGUMENT"}}]"#,
            Some(1_196_265),
            Some(1_048_575),
        );
        too_long(
            400,
            r#"{"object":"error","message":"Prompt contains 40000 tokens and 0 draft tokens, too large for model with 32768 maximum context length","type":"invalid_request_error","param":null,"code":"3051"}"#,
            Some(40_000),
            Some(32_768),
        );
        too_long(
            400,
            r#"{"error":{"message":"prompt token count of 140000 exceeds the limit of 128000"}}"#,
            Some(140_000),
            Some(128_000),
        );
        too_long(
            400,
            r#"{"message":"Input is too long for requested model."}"#,
            None,
            None,
        );
        // More than fits into a minute never passes, however long one waits
        // (OpenAI; Groq says 413).
        for status in [429, 413] {
            too_long(
                status,
                r#"{"error":{"message":"Request too large for a-model in organization org on tokens per min (TPM): Limit 30000, Requested 45000. The input or output tokens must be reduced in order to run successfully.","type":"tokens","param":null,"code":"rate_limit_exceeded"}}"#,
                Some(45_000),
                Some(30_000),
            );
        }
        // LM Studio, and Ollama where it does not cut by itself.
        too_long(
            400,
            r#"{"error":"The number of tokens to keep from the initial prompt is greater than the context length. Try to load the model with a larger context length."}"#,
            None,
            None,
        );
        too_long(
            400,
            r#"{"error":{"message":"prompt too long; exceeded max context length by 40 tokens"}}"#,
            None,
            None,
        );
        too_long(
            400,
            r#"{"error":"Trying to keep the first 6135 tokens when context the overflows. However, the model is loaded with context length of only 4096 tokens"}"#,
            None,
            None,
        );
        too_long(
            400,
            r#"{"error":{"message":"the input length exceeds the context length","type":"invalid_request_error","param":null,"code":null}}"#,
            None,
            None,
        );
        // Too many bytes.
        let e = refused(413, &no_headers(), "Payload Too Large");
        assert_eq!(e.kind, ErrorKind::TooLong);
        assert_eq!(e.message, "HTTP 413: Payload Too Large");
    }

    #[test]
    fn what_only_sounds_like_it_is_not_too_long() {
        let kind = |status, body: &str| refused(status, &no_headers(), body).kind;
        // The room of all of llama.cpp's users together: later it works.
        let shared = r#"{"error":{"code":500,"message":"Context size has been exceeded.","type":"server_error"}}"#;
        assert_eq!(kind(500, shared), ErrorKind::Server);
        let v: Value = serde_json::from_str(shared).expect("json");
        assert_eq!(in_stream(&v).kind, ErrorKind::Server);
        // Settings.
        for body in [
            r#"{"error":{"message":"'max_tokens' or 'max_completion_tokens' is too large: 5000. This model's maximum context length is 4096 tokens and your request has 100 input tokens (5000 > 4096 - 100).","type":"BadRequestError","param":"max_tokens","code":400}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 100000 > 64000, which is the maximum allowed number of output tokens for this model"}}"#,
        ] {
            assert_eq!(kind(400, body), ErrorKind::Request, "{body}");
        }
        // Too many tokens in a minute.
        let busy = r#"{"error":{"message":"Rate limit reached: exceeds the token limit of 30000 a minute","type":"tokens","code":"rate_limit_exceeded"}}"#;
        assert_eq!(kind(429, busy), ErrorKind::RateLimited);
        let busy = r#"{"error":{"message":"Rate limit reached for a-model on tokens per min (TPM): Limit 30000, Used 20000, Requested 15000. Please try again in 10s.","type":"tokens","code":"rate_limit_exceeded"}}"#;
        assert_eq!(kind(429, busy), ErrorKind::RateLimited);
        // A number of bytes is no window.
        let e = refused(
            413,
            &no_headers(),
            r#"{"error":{"type":"request_too_large","message":"Request size 35000000 > 32000000 bytes"}}"#,
        );
        assert_eq!(e.too_long, Some(TooLong::default()));
    }

    #[test]
    fn an_account_without_credit_is_not_asked_again() {
        for (status, body) in [
            (
                429,
                r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#,
            ),
            (
                429,
                r#"{"error":{"message":"Stop","type":"requests","code":"project_spend_limit_exceeded"}}"#,
            ),
            (
                429,
                r#"{"error":{"message":"Stop","type":"requests","code":"credit_balance_exhausted"}}"#,
            ),
            (
                402,
                r#"{"error":{"message":"This request requires more credits, or fewer max_tokens.","code":402}}"#,
            ),
            (
                403,
                r#"{"error":{"message":"Key limit exceeded (total limit).","code":403}}"#,
            ),
            (
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the API."}}"#,
            ),
            (
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified workspace API usage limits. You will regain access on 2027-01-01 at 00:00 UTC."}}"#,
            ),
            (
                429,
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"Stop","details":{"error_code":"enforced_spend_limit_reached"}}}"#,
            ),
            (
                429,
                r#"{"error":{"message":"Your account is suspended, please check your plan and billing details","type":"exceeded_current_quota_error"}}"#,
            ),
        ] {
            let e = refused(status, &headers(&[("retry-after", "1")]), body);
            assert_eq!(e.kind, ErrorKind::NoCredit, "{body}");
            assert_eq!(e.wait(Duration::ZERO), None, "{body}");
            let v: Value = serde_json::from_str(body).expect("json");
            assert_eq!(
                in_stream(&v).kind,
                ErrorKind::NoCredit,
                "in a stream: {body}"
            );
        }
        let e = refused(
            429,
            &no_headers(),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"Stop","details":{"error_code":"enforced_spend_limit_reached"}}}"#,
        );
        assert_eq!(e.code.as_deref(), Some("enforced_spend_limit_reached"));
    }

    #[test]
    fn other_refusals_by_status_and_in_a_stream_by_name() {
        use ErrorKind::{Auth, Protocol, RateLimited, Request, Server};
        for (status, body, kind) in [
            (401, r#"{"error":{"message":"no"}}"#, Auth),
            (
                403,
                r#"{"error":{"type":"permission_error","message":"no"}}"#,
                Auth,
            ),
            (
                403,
                r#"{"error":{"message":"The model requires moderation","code":403,"metadata":{"reasons":["violence"],"flagged_input":"x"}}}"#,
                Request,
            ),
            (
                404,
                r#"{"error":{"message":"no such model","code":"model_not_found"}}"#,
                Request,
            ),
            // Nothing is at this address: mostly a `base-url` without `/v1`.
            (404, r#"{"detail":"Not Found"}"#, Protocol),
            (404, "404 page not found", Protocol),
            (
                404,
                r#"{"error":{"code":404,"message":"File Not Found","type":"not_found_error"}}"#,
                Protocol,
            ),
            (
                404,
                r#"{"error":{"message":"Invalid URL (POST /responses)","type":"invalid_request_error","param":null,"code":null}}"#,
                Protocol,
            ),
            (
                404,
                r#"{"error":{"message":"Unknown request URL: POST /chat/completions.","type":"invalid_request_error","code":"unknown_url"}}"#,
                Protocol,
            ),
            (429, r#"{"error":{"message":"slow down"}}"#, RateLimited),
            (408, r#"{"error":{"message":"Request timeout"}}"#, Server),
            (409, r#"{"error":{"message":"Conflict"}}"#, Server),
            (
                529,
                r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                RateLimited,
            ),
            (
                503,
                r#"{"error":{"code":"server_is_overloaded","message":"later"}}"#,
                RateLimited,
            ),
            (
                503,
                r#"{"error":{"message":"Loading model","type":"unavailable_error","code":503}}"#,
                Server,
            ),
            (502, "", Server),
            (
                501,
                r#"{"error":{"message":"no tools here","type":"not_supported_error","code":501}}"#,
                Request,
            ),
            (
                400,
                r#"{"error":{"message":"what?","type":"invalid_request_error"}}"#,
                Request,
            ),
        ] {
            assert_eq!(refused(status, &no_headers(), body).kind, kind, "{body}");
        }
        for (event, kind, status) in [
            (
                r#"{"type":"error","error":{"type":"authentication_error","message":"no"}}"#,
                Auth,
                None,
            ),
            (
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                RateLimited,
                None,
            ),
            (
                r#"{"type":"error","error":{"type":"api_error","message":"oops"}}"#,
                Server,
                None,
            ),
            (
                r#"{"type":"error","code":"rate_limit_exceeded","message":"later","param":null}"#,
                RateLimited,
                None,
            ),
            (
                r#"{"error":{"message":"what?","type":"BadRequestError","code":400}}"#,
                Request,
                Some(400),
            ),
            (
                r#"{"error":{"message":"busy","code":429}}"#,
                RateLimited,
                Some(429),
            ),
            (
                r#"{"error":{"message":"busy","code":"429"}}"#,
                RateLimited,
                Some(429),
            ),
            (
                r#"{"error":{"code":"invalid_prompt","message":"no"}}"#,
                Request,
                None,
            ),
            (
                r#"{"error":{"code":"cyber_policy_violation","message":"no"}}"#,
                Request,
                None,
            ),
            (
                r#"{"error":{"code":"server_error","message":"Provider disconnected"},"choices":[]}"#,
                Server,
                None,
            ),
            (r#"{"error":{"message":"model not loaded"}}"#, Server, None),
            (r#"{"error":"model not loaded"}"#, Server, None),
        ] {
            let e = in_stream(&serde_json::from_str(event).expect("json"));
            assert_eq!((e.kind, e.status), (kind, status), "{event}");
        }
        let e = refused(502, &no_headers(), "");
        assert_eq!(e.message, "HTTP 502: the server gave no reason");
    }

    #[test]
    fn a_server_is_waited_for_as_long_as_it_says() {
        let planned = Duration::from_secs(2);
        let body = r#"{"error":{"message":"later","type":"rate_limit_error"}}"#;
        let wait = |status, all: &[(&'static str, &str)]| {
            refused(status, &headers(all), body).wait(planned)
        };
        let ms = |n| Some(Duration::from_millis(n));
        assert_eq!(wait(429, &[]), Some(planned));
        assert_eq!(wait(429, &[("retry-after", "7")]), ms(7000));
        assert_eq!(wait(503, &[("retry-after", "0.25")]), ms(250));
        assert_eq!(
            wait(429, &[("retry-after", "7"), ("retry-after-ms", "1500")]),
            ms(1500)
        );
        assert_eq!(wait(429, &[("retry-after", "60")]), ms(60_000));
        assert_eq!(wait(429, &[("retry-after", "61")]), None);
        assert_eq!(wait(429, &[("retry-after", "-3")]), Some(planned));
        assert_eq!(wait(429, &[("retry-after", "soon")]), Some(planned));
        assert_eq!(wait(401, &[("retry-after", "7")]), None);
        assert_eq!(wait(500, &[("x-should-retry", "false")]), None);
        assert_eq!(wait(500, &[("x-should-retry", "true")]), Some(planned));
        // A date.
        let at = |secs: i64| {
            let t = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(secs);
            jiff::fmt::rfc2822::DateTimePrinter::new()
                .timestamp_to_rfc9110_string(&t)
                .expect("a date")
        };
        let soon = wait(429, &[("retry-after", &at(30))]).expect("within a minute");
        assert!((28..=30).contains(&soon.as_secs()), "{soon:?}");
        assert_eq!(wait(429, &[("retry-after", &at(3600))]), None);
        // "Now" is no time: all tries would be gone at once.
        assert_eq!(wait(429, &[("retry-after", &at(-60))]), Some(planned));
        assert_eq!(wait(429, &[("retry-after", "0")]), Some(planned));
        assert_eq!(
            wait(429, &[("retry-after-ms", "0"), ("retry-after", "7")]),
            ms(7000)
        );
        // More than can be counted is long.
        assert_eq!(wait(429, &[("retry-after", "99999999999999999999")]), None);
        assert_eq!(wait(429, &[("retry-after", "inf")]), Some(planned));

        // Inside a stream: in the event, or only in words.
        let said = |event: Value| in_stream(&event).retry_after;
        let error = |message: &str| serde_json::json!({"error": {"code": "rate_limit_exceeded", "message": message}});
        assert_eq!(said(error("Please try again in 11.054s.")), ms(11_054));
        assert_eq!(said(error("Please try again in 20ms. Visit…")), ms(20));
        assert_eq!(said(error("Please try again in 6m0s.")), ms(360_000));
        assert_eq!(said(error("Please try again in 1h2m3s")), ms(3_723_000));
        assert_eq!(said(error("Please try again in a while")), None);
        assert_eq!(
            said(serde_json::json!({"error": {"code": 429, "message": "x",
                "metadata": {"headers": {"Retry-After": 5}}}})),
            ms(5000)
        );
        assert_eq!(
            said(serde_json::json!({"type": "error", "status": 429,
                "error": {"message": "x", "headers": {"retry-after-ms": "900"}}})),
            ms(900)
        );
    }

    /// Gemini's OpenAI-compatible address puts its errors into a list, and
    /// names a wrong key only in words.
    #[test]
    fn geminis_errors_are_read() {
        let key = r#"[{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}]"#;
        let e = refused(400, &no_headers(), key);
        assert_eq!(e.kind, ErrorKind::Auth);
        assert_eq!(
            e.message,
            "HTTP 400: API key not valid. Please pass a valid API key."
        );
        let busy = r#"[{"error":{"code":429,"message":"You exceeded your current quota, please check your plan. Please retry in 42.5s.","status":"RESOURCE_EXHAUSTED"}}]"#;
        let e = refused(429, &no_headers(), busy);
        assert_eq!(e.kind, ErrorKind::RateLimited);
        assert_eq!(e.retry_after, Some(Duration::from_millis(42_500)));
    }

    /// What has no message in the usual places is shown as it came.
    #[test]
    fn an_unknown_form_is_shown_as_it_is() {
        for (body, shown) in [
            (
                r#"{"detail":[{"loc":["body","model"],"msg":"field required"}]}"#,
                r#"{"detail":[{"loc":["body","model"],"msg":"field required"}]}"#,
            ),
            (
                r#"{"error":{"message":{"why":"nested"}}}"#,
                r#"{"message":{"why":"nested"}}"#,
            ),
            (
                r#"{"id":"resp_1","status":"failed","error":null}"#,
                "the server gave no reason",
            ),
            ("{}", "the server gave no reason"),
            ("null", "the server gave no reason"),
            ("[]", "the server gave no reason"),
        ] {
            let e = refused(422, &no_headers(), body);
            assert_eq!(e.message, format!("HTTP 422: {shown}"));
        }
    }

    /// A proxy or a wrong address answers with a page for people.
    #[test]
    fn a_web_page_is_not_an_answer() {
        const PAGE: &str = "\n<!DOCTYPE html>\n<html><head>\n<title>\n Access  denied\n</title><style>a{}</style></head><body>Ray ID 1</body></html>";
        let said = |status, page: &str| {
            let e = refused(status, &no_headers(), page);
            (e.kind, e.message)
        };
        for (status, kind) in [
            (403, ErrorKind::Protocol),
            (404, ErrorKind::Protocol),
            (407, ErrorKind::Protocol),
            (401, ErrorKind::Auth),
            (429, ErrorKind::RateLimited),
            (502, ErrorKind::Server),
        ] {
            let message = format!("HTTP {status}: a web page, \"Access denied\"");
            assert_eq!(said(status, PAGE), (kind, message));
        }
        assert_eq!(said(502, "<html>oops</html>").1, "HTTP 502: a web page");
        // Too many bytes for a server in between.
        let nginx = "<html><head><title>413 Request Entity Too Large</title></head></html>";
        assert_eq!(said(413, nginx).0, ErrorKind::TooLong);
    }

    #[test]
    fn a_flagged_account_is_not_a_matter_of_words() {
        let body = r#"{"error":{"message":"Your account has been flagged for abuse","code":"account_flagged"}}"#;
        assert_eq!(refused(403, &no_headers(), body).kind, ErrorKind::Auth);
    }

    /// The words come from outside.
    #[test]
    fn a_servers_words_do_nothing_and_have_an_end() {
        let e = in_stream(&serde_json::json!({"error": {
            "message": format!("a\u{1b}[2J\nb{}", "x".repeat(5000))
        }}));
        let shown = e.to_string();
        assert!(shown.starts_with("a\\u{1b}[2J ⏎ bxxx"), "{shown}");
        assert_eq!(shown.chars().count(), SHOWN + 1);
    }

    /// LM Studio answers 200, and would do so each time.
    #[test]
    fn an_address_nobody_has_is_not_tried_again() {
        let e = in_stream(&serde_json::json!({
            "error": "Unexpected endpoint or method. (POST /v1/responses)"
        }));
        assert_eq!(e.kind, ErrorKind::Protocol);
    }

    /// Every kind says what to do.
    #[test]
    fn what_the_user_reads() {
        let mut cloud = ProviderConfig::new(ProviderKind::Openai);
        cloud.key = SecretRef::parse("keyring:work").ok();
        cloud.context = NonZeroU32::new(8192);
        let mut own = ProviderConfig::new(ProviderKind::OpenaiCompatible);
        own.base_url = Some("http://192.168.1.5:8080/v1".into());
        let router = ProviderConfig::new(ProviderKind::Local);
        let mut proxy = ProviderConfig::new(ProviderKind::Openai);
        proxy.base_url = Some("https://proxy.example/v1".into());
        let mut newer = proxy.clone();
        newer.api = Some(OpenaiApi::Responses);
        let with = |status: u16, all: &[(&'static str, &str)], body: &str| {
            refused(status, &headers(all), body)
        };
        let cut = || {
            ProviderError::new(
                ErrorKind::Network,
                "the reply stopped before it was complete",
            )
        };
        let long = r#"{"error":{"code":400,"type":"exceed_context_size_error","message":"request (14290 tokens) exceeds the available context size (8192 tokens), try increasing it","n_prompt_tokens":14290,"n_ctx":8192}}"#;
        let all = [
            (
                "a wrong key",
                &cloud,
                with(401, &[], r#"{"error":{"message":"Incorrect API key"}}"#),
            ),
            (
                "no key",
                &own,
                with(401, &[], r#"{"error":{"message":"Invalid API Key"}}"#),
            ),
            (
                "the router's key",
                &router,
                with(
                    401,
                    &[],
                    r#"{"error":{"message":"a valid router token is required"}}"#,
                ),
            ),
            (
                "not allowed",
                &cloud,
                with(
                    403,
                    &[],
                    r#"{"error":{"message":"no access to this model"}}"#,
                ),
            ),
            (
                "moderated",
                &cloud,
                with(
                    403,
                    &[],
                    r#"{"error":{"message":"flagged: violence","code":403,"metadata":{"reasons":["violence"]}}}"#,
                ),
            ),
            (
                "no credit",
                &cloud,
                with(
                    429,
                    &[],
                    r#"{"error":{"message":"You exceeded your current quota","code":"insufficient_quota"}}"#,
                ),
            ),
            (
                "busy",
                &cloud,
                with(429, &[], r#"{"error":{"message":"Rate limit reached"}}"#),
            ),
            (
                "busy for long",
                &cloud,
                with(
                    429,
                    &[("retry-after", "1500")],
                    r#"{"error":{"message":"Rate limit reached"}}"#,
                ),
            ),
            (
                "busy for hours",
                &cloud,
                with(
                    429,
                    &[("retry-after", "18000")],
                    r#"{"error":{"message":"Rate limit reached"}}"#,
                ),
            ),
            (
                "busy for weeks",
                &cloud,
                with(
                    429,
                    &[("retry-after", "2000000")],
                    r#"{"error":{"message":"Rate limit reached"}}"#,
                ),
            ),
            (
                "overloaded",
                &cloud,
                with(529, &[], r#"{"error":{"message":"Overloaded"}}"#),
            ),
            (
                "it failed",
                &cloud,
                with(500, &[], r#"{"error":{"message":"oops"}}"#),
            ),
            ("too long", &cloud, with(400, &[], long)),
            ("too long, own server", &own, with(400, &[], long)),
            ("too long, router", &router, with(400, &[], long)),
            (
                "no such model",
                &cloud,
                with(
                    404,
                    &[],
                    r#"{"error":{"message":"The model does not exist"}}"#,
                ),
            ),
            (
                "a bad request",
                &cloud,
                with(
                    400,
                    &[],
                    r#"{"error":{"message":"Invalid value: tools[0]"}}"#,
                ),
            ),
            (
                "a wrong address",
                &own,
                with(404, &[], "404 page not found"),
            ),
            ("offline", &cloud, cut()),
            ("offline, own server", &own, cut()),
            ("offline, router", &router, cut()),
            (
                "not an API",
                &own,
                ProviderError::new(ErrorKind::Protocol, "model list without `data`"),
            ),
            (
                "a page",
                &cloud,
                with(403, &[], "<html><title>Sign in</title></html>"),
            ),
            ("a page, router", &router, with(404, &[], "<html></html>")),
            (
                "the older API",
                &proxy,
                with(
                    400,
                    &[],
                    r#"{"error":{"message":"Function tools with reasoning_effort are not supported for fixture-model in /v1/chat/completions. To use function tools, use /v1/responses."}}"#,
                ),
            ),
            (
                "only in the older API",
                &cloud,
                with(
                    400,
                    &[],
                    r#"{"error":{"message":"This model is only supported in v1/chat/completions and not in v1/responses."}}"#,
                ),
            ),
            (
                "no such API",
                &newer,
                with(404, &[], r#"{"error":{"message":"Not Found"}}"#),
            ),
            (
                "no such API, in other words",
                &newer,
                with(
                    404,
                    &[],
                    r#"{"error":{"code":"404","message":"Resource not found"}}"#,
                ),
            ),
            (
                "no such method",
                &newer,
                with(405, &[], r#"{"detail":"Method Not Allowed"}"#),
            ),
            (
                "no such model, newer API",
                &newer,
                with(
                    404,
                    &[],
                    r#"{"error":{"message":"The model does not exist"}}"#,
                ),
            ),
            (
                "set up wrong",
                &own,
                ProviderError::new(ErrorKind::Config, "provider lab needs `base-url`"),
            ),
        ];
        let lines: Vec<String> = all
            .iter()
            .map(|(what, cfg, e)| {
                format!(
                    "{what}:\n  {}\n  no window: {}\n  listing: {}",
                    e.for_user("lab", cfg),
                    e.for_asker("lab", cfg),
                    e.while_listing("lab", cfg)
                )
            })
            .collect();
        insta::assert_snapshot!(lines.join("\n"));
    }
}
