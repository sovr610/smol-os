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

/// The name in `url`, or the address.
fn host(url: &reqwest::Url) -> Option<Result<std::net::IpAddr, &str>> {
    let host = url.host_str()?;
    let ip = host.trim_start_matches('[').trim_end_matches(']').parse();
    // `::ffff:127.0.0.1` is `127.0.0.1`.
    Some(ip.map_or(Err(host), |ip: std::net::IpAddr| Ok(ip.to_canonical())))
}

/// Whether `url` is on this computer: `localhost`, `127.0.0.1`, `[::1]` and
/// the like. Nobody on the way can read what goes there.
pub(crate) fn is_loopback(url: &reqwest::Url) -> bool {
    host(url).is_some_and(|h| match h {
        Ok(ip) => ip.is_loopback(),
        Err(name) => name.eq_ignore_ascii_case("localhost"),
    })
}

/// The same for who asks whether a proxy could know the way there. Some servers
/// print `0.0.0.0` as their address, and it is this computer for who connects
/// to it. Names below `localhost` are this computer's too, but a name server
/// can say otherwise: a sign-in does not rest on them.
fn is_here(url: &reqwest::Url) -> bool {
    is_loopback(url)
        || host(url).is_some_and(|h| match h {
            Ok(ip) => ip.is_unspecified(),
            Err(name) => {
                let name = name.strip_suffix('.').unwrap_or(name);
                name == "localhost" || name.ends_with(".localhost")
            }
        })
}

/// One client for other computers, and one like it for this one. A proxy that
/// the environment names is asked only by the first: it would read what never
/// has to leave this computer, keys and tokens with it, and look for the
/// server on its own machine.
pub(crate) struct Clients {
    with: fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    there: OnceLock<Result<reqwest::Client, String>>,
    here: OnceLock<Result<reqwest::Client, String>>,
}

impl Clients {
    /// `with` adds what these have of their own.
    pub(crate) const fn new(with: fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder) -> Self {
        Self {
            with,
            there: OnceLock::new(),
            here: OnceLock::new(),
        }
    }

    /// The one for `url`.
    pub(crate) fn of(&'static self, url: &str) -> Result<&'static reqwest::Client, ProviderError> {
        let is_here = reqwest::Url::parse(url).is_ok_and(|u| is_here(&u));
        let made = if is_here { &self.here } else { &self.there };
        made.get_or_init(|| self.build(is_here))
            .as_ref()
            .map_err(|e| ProviderError::new(ErrorKind::Config, format!("cannot set up HTTP: {e}")))
    }

    fn build(&self, is_here: bool) -> Result<reqwest::Client, String> {
        if !cfg!(feature = "tls") {
            return Err("this build of TermOS has no TLS support (the `tls` feature)".into());
        }
        #[cfg(feature = "tls")]
        {
            // Fails only if another provider is already installed,
            // which is just as good. Deprecated for having no post-quantum
            // key exchange; the other one has OpenSSL's license (D-183).
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let all = reqwest::Client::builder()
            .user_agent(concat!("termos/", env!("CARGO_PKG_VERSION")))
            .pool_max_idle_per_host(0);
        let all = if is_here { all.no_proxy() } else { all };
        (self.with)(all).build().map_err(|e| e.to_string())
    }
}

/// The shared client for `url`.
pub(crate) fn client(url: &str) -> Result<&'static reqwest::Client, ProviderError> {
    static CLIENTS: Clients = Clients::new(|all| {
        all.connect_timeout(Duration::from_secs(20))
            // Providers send keep-alive pings while a model thinks.
            .read_timeout(Duration::from_secs(300))
    });
    CLIENTS.of(url)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_does_not_know_this_computers_addresses() {
        let is = |f: fn(&reqwest::Url) -> bool, url: &str| {
            f(&reqwest::Url::parse(url).expect("an address"))
        };
        for url in [
            "http://localhost:8000/v1",
            "http://127.0.0.1:8000",
            "http://[::1]:8000",
            "http://[::ffff:127.0.0.1]:8000",
        ] {
            assert!(is(is_here, url) && is(is_loopback, url), "{url}");
        }
        for url in [
            "http://0.0.0.0:8000/v1",
            "http://[::]:8000",
            "http://LOCALHOST.:8000",
            "http://ai.localhost:8000",
        ] {
            assert!(is(is_here, url) && !is(is_loopback, url), "{url}");
            // By the client that has no proxy.
            if tls_available() {
                let of = |url: &str| client(url).expect("a client");
                assert!(std::ptr::eq(of(url), of("http://127.0.0.1")), "{url}");
                assert!(!std::ptr::eq(of(url), of("http://example.com")), "{url}");
            }
        }
        for url in [
            "http://192.168.0.7:8000",
            "http://notlocalhost:8000",
            "https://localhost.example.com",
        ] {
            assert!(!is(is_here, url), "{url}");
        }
    }
}
