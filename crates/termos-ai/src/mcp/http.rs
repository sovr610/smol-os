// SPDX-License-Identifier: GPL-3.0-or-later
//! The requests of a sign-in (D-161): what rmcp asks of a service goes
//! through here.
//!
//! - Only over https, or on this computer where the MCP server is there too.
//! - No redirects by itself: a token request must not end elsewhere. (rmcp
//!   follows those of the metadata, and checks them.)
//! - Two things are put right. A renewal names the resource the tokens are
//!   for, which rmcp knows only while somebody signs in. And a refusal that
//!   comes as a success, as Slack's do, becomes a refusal.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use futures_util::StreamExt as _;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, StatusCode};
use reqwest::Url;
use rmcp::transport::auth::{OAuthHttpClient, OAuthHttpClientFuture, OAuthHttpRequest};
use serde_json::{Value, json};

use super::address;

/// The most that is read of an answer.
const MOST: usize = 1024 * 1024;
const TIME: Duration = Duration::from_secs(30);

pub(super) struct Http {
    /// The MCP server is on this computer.
    here: bool,
    /// What a request for tokens has to name.
    resource: Option<String>,
    /// The service said that it does not know TermOS.
    knows_no_client: AtomicBool,
    /// Why the last request has no answer. rmcp says only that it failed.
    trouble: Mutex<Option<String>>,
}

/// Why a request was not made or has no answer. No body and no header is in
/// it: they have codes and tokens.
#[derive(Debug, thiserror::Error)]
pub(super) enum Failed {
    #[error("{0} is no https address")]
    Open(String),
    #[error("{0} sent more than 1 MB")]
    TooLong(String),
    #[error("{0} did not answer: {1}")]
    Network(String, String),
}

/// The client for these requests, and for signing out.
pub(super) fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    let made = CLIENT.get_or_init(|| {
        // Installs what TLS needs.
        crate::provider::http::client().map_err(|e| e.message)?;
        reqwest::Client::builder()
            .user_agent(concat!("termos/", env!("CARGO_PKG_VERSION")))
            .pool_max_idle_per_host(0)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIME)
            .build()
            .map_err(|e| e.to_string())
    });
    made.as_ref().map_err(Clone::clone)
}

/// An address without what may be secret in it.
fn place(url: &Url) -> String {
    let host = address::host(url.as_str()).unwrap_or_default();
    format!("{host}{}", url.path())
}

/// Why, without the address: it can have a code in it.
fn words(e: reqwest::Error) -> String {
    crate::provider::http::network(&e.without_url()).message
}

fn is(headers: &HeaderMap, kind: &str) -> bool {
    let says = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
    says.is_some_and(|v| v.to_ascii_lowercase().starts_with(kind))
}

impl Http {
    /// For the MCP server at `url`.
    pub(super) fn new(url: &Url, resource: Option<String>) -> Self {
        Self {
            here: address::is_loopback(url),
            resource,
            knows_no_client: AtomicBool::new(false),
            trouble: Mutex::default(),
        }
    }

    /// Why the last request has no answer.
    pub(super) fn trouble(&self) -> Option<String> {
        let trouble = self.trouble.lock();
        trouble.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Whether the service refused TermOS itself, and not only what it asked:
    /// some forget the programs that registered.
    pub(super) fn knows_no_client(&self) -> bool {
        self.knows_no_client.load(Ordering::Relaxed)
    }

    /// Whether this may be asked, or opened: what a server on the internet
    /// names on this computer is none of its business.
    pub(super) fn may_ask(&self, url: &Url) -> bool {
        address::is_private(url) && (self.here || !address::is_loopback(url))
    }

    async fn ask(&self, mut asked: http::Request<Vec<u8>>) -> Result<Reply, Failed> {
        let form = is(asked.headers(), "application/x-www-form-urlencoded");
        if let (Some(resource), true) = (&self.resource, form) {
            *asked.body_mut() = with_resource(asked.body(), resource);
            asked.headers_mut().remove(CONTENT_LENGTH);
        }
        let network = |at: &str, why: String| Failed::Network(at.to_owned(), why);
        let request = reqwest::Request::try_from(asked).map_err(|e| network("it", words(e)))?;
        let at = place(request.url());
        if !self.may_ask(request.url()) {
            return Err(Failed::Open(at));
        }
        let client = client().map_err(|e| network(&at, e))?;
        let answer = client.execute(request).await;
        let answer = answer.map_err(|e| network(&at, words(e)))?;
        let mut reply = http::Response::new(Vec::new());
        *reply.status_mut() = answer.status();
        reply.headers_mut().clone_from(answer.headers());
        // The MCP server is asked for its challenge, too, and might send
        // events without an end.
        if is(answer.headers(), "text/event-stream") {
            return Ok(reply);
        }
        let mut body = answer.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| network(&at, words(e)))?;
            if reply.body().len() + chunk.len() > MOST {
                return Err(Failed::TooLong(at));
            }
            reply.body_mut().extend_from_slice(&chunk);
        }
        if form
            && reply.status().is_success()
            && let Some(refusal) = refused(reply.body())
        {
            *reply.status_mut() = StatusCode::BAD_REQUEST;
            *reply.body_mut() = refusal;
        }
        if form && !reply.status().is_success() {
            let said: Option<Value> = serde_json::from_slice(reply.body()).ok();
            let error = said.as_ref().and_then(|v| v.get("error")?.as_str());
            let unknown = matches!(error, Some("invalid_client" | "unauthorized_client"));
            self.knows_no_client.store(unknown, Ordering::Relaxed);
        }
        Ok(reply)
    }
}

type Reply = http::Response<Vec<u8>>;

impl OAuthHttpClient for Http {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let reply = self.ask(request.request).await;
            let why = reply.as_ref().err().map(ToString::to_string);
            *self.trouble.lock().unwrap_or_else(PoisonError::into_inner) = why;
            reply.map_err(|e| Box::new(e) as _)
        })
    }
}

/// The form `body` with this `resource`.
fn with_resource(body: &[u8], resource: &str) -> Vec<u8> {
    let Ok(mut form) = Url::parse("http://localhost/") else {
        return body.to_vec();
    };
    let mut right = form.clone();
    form.set_query(Some(&String::from_utf8_lossy(body)));
    {
        let mut pairs = right.query_pairs_mut();
        pairs.extend_pairs(form.query_pairs().filter(|(k, _)| k != "resource"));
        pairs.append_pair("resource", resource);
    }
    right.query().unwrap_or_default().into()
}

/// The refusal in an answer that says it is a success: `{"ok": false, "error":
/// "invalid_refresh_token"}`, as OAuth has it.
pub(super) fn refused(body: &[u8]) -> Option<Vec<u8>> {
    let said: Value = serde_json::from_slice(body).ok()?;
    if said.get("access_token").is_some() {
        return None;
    }
    let error = said.get("error")?.as_str()?;
    // Slack's words for what ends a sign-in.
    let ended = [
        "invalid_refresh_token",
        "token_expired",
        "token_revoked",
        "account_inactive",
    ];
    let known = if ended.contains(&error) {
        "invalid_grant"
    } else {
        error
    };
    let about = said.get("error_description").and_then(Value::as_str);
    let about = about.unwrap_or(error);
    serde_json::to_vec(&json!({ "error": known, "error_description": about })).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renewal_names_its_resource_once() {
        let body = b"grant_type=refresh_token&refresh_token=a%2Bb+c&resource=http%3A%2F%2Fx%2F";
        let right = with_resource(body, "https://y/mcp");
        let right = String::from_utf8(right).expect("text");
        assert_eq!(
            right,
            "grant_type=refresh_token&refresh_token=a%2Bb+c&resource=https%3A%2F%2Fy%2Fmcp"
        );
    }

    #[test]
    fn a_refusal_that_says_it_is_a_success_is_one() {
        let of = |text: &str| {
            let refusal = refused(text.as_bytes())?;
            let v: Value = serde_json::from_slice(&refusal).expect("json");
            Some(v["error"].as_str().expect("a word").to_owned())
        };
        let is = |word: &str| Some(word.to_owned());
        assert_eq!(
            of(r#"{"ok":false,"error":"invalid_refresh_token"}"#),
            is("invalid_grant")
        );
        assert_eq!(
            of(r#"{"ok":false,"error":"bad_client_secret"}"#),
            is("bad_client_secret")
        );
        assert_eq!(of(r#"{"access_token":"a","error":"x"}"#), None);
        assert_eq!(of(r#"{"ok":true}"#), None);
        assert_eq!(of("<html>"), None);
    }

    #[test]
    fn a_server_elsewhere_names_nothing_on_this_computer() {
        let url = |s: &str| Url::parse(s).expect("an address");
        let there = Http::new(&url("https://mcp.example.com/mcp"), None);
        assert!(there.may_ask(&url("https://auth.example.net/token")));
        assert!(!there.may_ask(&url("https://localhost/token")));
        assert!(!there.may_ask(&url("http://127.0.0.1:80/token")));
        assert!(!there.may_ask(&url("http://auth.example.net/token")));
        let here = Http::new(&url("http://127.0.0.1:9/mcp"), None);
        assert!(here.may_ask(&url("http://127.0.0.1:80/token")));
        assert!(here.may_ask(&url("https://auth.example.net/token")));
        assert!(!here.may_ask(&url("http://auth.example.net/token")));
    }
}
