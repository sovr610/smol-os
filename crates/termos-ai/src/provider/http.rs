// SPDX-License-Identifier: GPL-3.0-or-later
//! The HTTP client every provider, `fetch_url` and MCP share.
//!
//! - TLS is rustls with ring, installed once (the `tls` feature, D-058).
//!   reqwest has no crypto provider of its own, so without that feature
//!   no client can be built at all; such builds exist only for
//!   cross-target checks, and the error says so (D-065 corrects D-058).
//! - No idle connections are pooled: hyper's pool would keep a timer
//!   ticking while nothing happens (ARCHITECTURE.md §5.5). A turn costs a
//!   new connection instead.
//! - Requests and headers are never logged: they carry keys.

use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt as _;
use serde_json::Value;

use super::{ErrorKind, ProviderError, errors};
use crate::sse::{SseEvent, SseParser};

/// The most that is kept of an answer that should have been a stream.
const PLAIN: usize = 64 * 1024;
/// The most that is read of a refusal: some servers send back all they were
/// sent.
const REFUSAL: usize = 1024 * 1024;
/// The most that is read of a list of models. The longest known are a few MB.
const LIST: usize = 32 * 1024 * 1024;
/// How long a list may take: somebody waits for it.
const LISTING: Duration = Duration::from_secs(60);

/// Whether this build can make HTTPS requests.
pub(crate) fn tls_available() -> bool {
    cfg!(feature = "tls")
}

/// The shared client.
pub(crate) fn client() -> Result<&'static reqwest::Client, ProviderError> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            if !cfg!(feature = "tls") {
                return Err("this build of TermOS has no TLS support (the `tls` feature)".into());
            }
            #[cfg(feature = "tls")]
            {
                // Fails only if another provider is already installed,
                // which is just as good.
                let _ = rustls::crypto::ring::default_provider().install_default();
            }
            reqwest::Client::builder()
                .user_agent(concat!("termos/", env!("CARGO_PKG_VERSION")))
                .pool_max_idle_per_host(0)
                .connect_timeout(Duration::from_secs(20))
                // Providers send keep-alive pings while a model thinks.
                .read_timeout(Duration::from_secs(300))
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| ProviderError::new(ErrorKind::Config, format!("cannot set up HTTP: {e}")))
}

/// Maps a transport error.
pub(crate) fn network(e: &reqwest::Error) -> ProviderError {
    // reqwest's text names the URL but never headers or bodies.
    let mut message = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        message.push_str(": ");
        message.push_str(&s.to_string());
        source = s.source();
    }
    ProviderError::new(ErrorKind::Network, message)
}

/// Adds what comes of `resp` to `body`, up to `most` bytes. Whether that was
/// all of it.
async fn read(
    resp: reqwest::Response,
    most: usize,
    body: &mut Vec<u8>,
) -> Result<bool, ProviderError> {
    let mut chunks = resp.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| network(&e))?;
        let room = most - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if chunk.len() > room {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Asks for a list and reads it.
pub(crate) async fn get_json(req: reqwest::RequestBuilder) -> Result<Value, ProviderError> {
    let resp = req.timeout(LISTING).send().await.map_err(|e| network(&e))?;
    if !resp.status().is_success() {
        return Err(status_error(resp).await);
    }
    let mut body = Vec::new();
    if !read(resp, LIST, &mut body).await? {
        return Err(ProviderError::new(
            ErrorKind::Protocol,
            format!("a list longer than {} MB", LIST >> 20),
        ));
    }
    serde_json::from_slice(&body).map_err(|e| {
        let page = errors::web_page(&String::from_utf8_lossy(&body));
        ProviderError::new(ErrorKind::Protocol, page.unwrap_or_else(|| e.to_string()))
    })
}

/// The error of a refused request, with what its body and headers say.
pub(crate) async fn status_error(resp: reqwest::Response) -> ProviderError {
    let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
    let mut body = Vec::new();
    // A refusal that breaks off is still one.
    let _ = read(resp, REFUSAL, &mut body).await;
    errors::refused(status, &headers, &String::from_utf8_lossy(&body))
}

/// Reads a response body as server-sent events, handing each to `on`
/// until it returns `false` or the stream ends.
pub(crate) async fn for_each_event(
    resp: reqwest::Response,
    mut on: impl FnMut(SseEvent) -> Result<bool, ProviderError>,
) -> Result<(), ProviderError> {
    let mut parser = SseParser::new();
    let mut body = resp.bytes_stream();
    // What came before any event: some answer 200, and then with an error in
    // place of a stream (OpenRouter), or with a page.
    let mut plain = Some(Vec::new());
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| network(&e))?;
        let events = parser
            .feed(&chunk)
            .map_err(|e| ProviderError::new(ErrorKind::Protocol, e.to_string()))?;
        if !events.is_empty() {
            plain = None;
        } else if let Some(p) = plain.as_mut().filter(|p| p.len() < PLAIN) {
            p.extend_from_slice(&chunk);
        }
        for ev in events {
            if !on(ev)? {
                return Ok(());
            }
        }
    }
    let Some(plain) = plain else { return Ok(()) };
    let plain = String::from_utf8_lossy(&plain);
    let protocol = |what: String| Err(ProviderError::new(ErrorKind::Protocol, what));
    if let Ok(v) = serde_json::from_str::<Value>(&plain) {
        let error = v.get("error").or_else(|| v.pointer("/0/error"));
        return match error.filter(|e| !e.is_null()) {
            Some(_) => Err(errors::in_stream(&v)),
            None => protocol("an answer in one piece, not a stream".into()),
        };
    }
    // Nothing, comments, or an event that broke off: whoever reads the events
    // knows that the end is missing.
    errors::web_page(&plain).map_or(Ok(()), protocol)
}
