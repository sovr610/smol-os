// SPDX-License-Identifier: GPL-3.0-or-later
//! Notifications on a phone (D-184): Web Push.
//!
//! A browser that wants them names an address at its maker's service and a key.
//! What is sent there is encrypted for that key (RFC 8291) and signed with one
//! of TermOS's own (RFC 8292), so the service learns that something came, and
//! when, and not what. They are sent to the browser makers' services only: an
//! address a page names must not make TermOS ask just any computer.

#[cfg(feature = "tls")]
use std::sync::OnceLock;
#[cfg(feature = "tls")]
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
#[cfg(feature = "tls")]
use http::StatusCode;
use serde::{Deserialize, Serialize};

/// The services of Apple, Google, Mozilla and Microsoft.
const SERVICES: [&str; 4] = [
    "web.push.apple.com",
    "fcm.googleapis.com",
    "push.services.mozilla.com",
    "notify.windows.com",
];
/// A notice nobody fetched by then is old news.
#[cfg(feature = "tls")]
const KEPT: &str = "3600";

/// Where a browser's notifications go, as its page names it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    endpoint: String,
    /// The browser's key, and a secret it shares with TermOS.
    p256dh: String,
    auth: String,
}

impl std::fmt::Debug for Subscription {
    // Who knows the address can send there.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Subscription(..)")
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PushError {
    #[error("this is not a browser's notification service")]
    Unknown,
    #[error("the browser's key is not right")]
    Key,
    #[error("the notice is too long")]
    TooLong,
    #[error("encryption failed")]
    Crypto,
    /// The browser does not want them any more.
    #[error("the browser has ended its notifications")]
    Gone,
    #[error("the notification service said {0}")]
    Refused(u16),
    #[error("the notification service cannot be reached")]
    Unreachable,
}

/// The scheme and host of an https address without a user, port or
/// backslash, as far as it is one of the services'.
fn service(endpoint: &str) -> Option<String> {
    if endpoint.len() > 2048 || !endpoint.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let rest = endpoint.strip_prefix("https://")?;
    let host = &rest[..rest.find('/')?];
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-';
    let known = SERVICES.iter().any(|s| {
        host.strip_suffix(s)
            .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
    });
    (known && host.bytes().all(plain)).then(|| format!("https://{host}"))
}

impl Subscription {
    /// As a page gives it; only what can be used.
    pub fn new(endpoint: &str, p256dh: &str, auth: &str) -> Result<Self, PushError> {
        let sub = Self {
            endpoint: endpoint.to_owned(),
            p256dh: p256dh.to_owned(),
            auth: auth.to_owned(),
        };
        service(endpoint).ok_or(PushError::Unknown)?;
        sub.keys()?;
        Ok(sub)
    }

    fn keys(&self) -> Result<([u8; 65], [u8; 16]), PushError> {
        let raw = |s: &str| {
            let s = s.trim_end_matches('=');
            URL_SAFE_NO_PAD.decode(s).map_err(|_| PushError::Key)
        };
        let key: [u8; 65] = raw(&self.p256dh)?.try_into().map_err(|_| PushError::Key)?;
        let auth: [u8; 16] = raw(&self.auth)?.try_into().map_err(|_| PushError::Key)?;
        // An uncompressed point.
        (key[0] == 4).then_some((key, auth)).ok_or(PushError::Key)
    }
}

#[cfg(feature = "tls")]
mod sealed;
#[cfg(feature = "tls")]
pub use sealed::{Signer, encrypt};

/// This build cannot encrypt.
#[cfg(not(feature = "tls"))]
#[derive(Debug)]
pub struct Signer;

#[cfg(feature = "tls")]
fn client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            // As in termos-ai (D-183).
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            reqwest::Client::builder()
                .user_agent(concat!("termos/", env!("CARGO_PKG_VERSION")))
                .pool_max_idle_per_host(0)
                .redirect(reqwest::redirect::Policy::none())
                .https_only(true)
                .timeout(Duration::from_secs(30))
                .build()
                .inspect_err(|e| tracing::warn!("no notifications: {e}"))
                .ok()
        })
        .as_ref()
}

/// Sends one notice.
#[cfg(feature = "tls")]
pub async fn send(signer: &Signer, to: &Subscription, text: &[u8]) -> Result<(), PushError> {
    let at = service(&to.endpoint).ok_or(PushError::Unknown)?;
    let body = encrypt(to, text)?;
    let auth = signer.authorization(&at, crate::auth::unix_now())?;
    let client = client().ok_or(PushError::Unreachable)?;
    post(client, &to.endpoint, auth, body).await
}

#[cfg(feature = "tls")]
async fn post(
    client: &reqwest::Client,
    url: &str,
    auth: String,
    body: Vec<u8>,
) -> Result<(), PushError> {
    let sent = client
        .post(url)
        .header("authorization", auth)
        .header("content-encoding", "aes128gcm")
        .header("content-type", "application/octet-stream")
        .header("ttl", KEPT)
        .header("urgency", "high")
        .body(body)
        .send()
        .await
        // Its words name the address.
        .map_err(|_| PushError::Unreachable)?;
    match sent.status() {
        s if s.is_success() => Ok(()),
        StatusCode::NOT_FOUND | StatusCode::GONE => Err(PushError::Gone),
        s => Err(PushError::Refused(s.as_u16())),
    }
}

#[cfg(not(feature = "tls"))]
pub async fn send(_: &Signer, _: &Subscription, _: &[u8]) -> Result<(), PushError> {
    Err(PushError::Unreachable)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A notification service that answers `status`; what it was sent.
    #[cfg(feature = "tls")]
    async fn serve(status: &str) -> (Result<(), PushError>, String) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        // reqwest asks for TLS's provider, also without TLS.
        let _ = client();
        let service = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let service = service.expect("bound");
        let url = format!("http://{}/push/abc", service.local_addr().expect("address"));
        let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
        let served = tokio::spawn(async move {
            let (mut s, _) = service.accept().await.expect("asked");
            let mut all = Vec::new();
            let mut buf = [0; 4096];
            while !all.ends_with(b"the body") {
                let n = s.read(&mut buf).await.expect("read");
                assert!(n > 0, "it ended early");
                all.extend_from_slice(&buf[..n]);
            }
            s.write_all(answer.as_bytes()).await.expect("answered");
            String::from_utf8(all).expect("text")
        });
        let plain = reqwest::Client::builder().no_proxy().build();
        let plain = plain.expect("client");
        let sent = post(&plain, &url, "vapid x".into(), b"the body".to_vec()).await;
        (sent, served.await.expect("served"))
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn a_service_gets_what_the_standards_ask_for() {
        let (sent, asked) = serve("201 Created").await;
        assert_eq!(sent, Ok(()));
        let asked = asked.to_lowercase();
        for line in [
            "post /push/abc http/1.1",
            "authorization: vapid x",
            "content-encoding: aes128gcm",
            "ttl: 3600",
            "urgency: high",
        ] {
            assert!(asked.contains(&format!("{line}\r\n")), "{line} in {asked}");
        }
        // A browser that ended it is not told again; other troubles pass.
        assert_eq!(serve("410 Gone").await.0, Err(PushError::Gone));
        assert_eq!(serve("404 Not Found").await.0, Err(PushError::Gone));
        assert_eq!(serve("429 Slow").await.0, Err(PushError::Refused(429)));
    }

    #[test]
    fn only_browser_makers_services_are_asked() {
        let key = URL_SAFE_NO_PAD.encode([&[4u8][..], &[1; 64]].concat());
        let auth = URL_SAFE_NO_PAD.encode([1u8; 16]);
        let new = |e: &str| Subscription::new(e, &key, &auth).map(|_| ());
        for good in [
            "https://web.push.apple.com/QOi",
            "https://fcm.googleapis.com/fcm/send/abc:def",
            "https://updates.push.services.mozilla.com/wpush/v2/gA",
            "https://db5p.notify.windows.com/w/?token=x%3d",
        ] {
            assert_eq!(new(good), Ok(()), "{good}");
        }
        for bad in [
            "http://web.push.apple.com/x",
            "https://127.0.0.1/x",
            "https://evilfcm.googleapis.com/x",
            "https://fcm.googleapis.com.evil.example/x",
            "https://fcm.googleapis.com:22/x",
            "https://fcm.googleapis.com@10.0.0.1/x",
            "https://10.0.0.1\\.fcm.googleapis.com/x",
            "https://fcm.googleapis.com",
            "https://fcm.googleapis.com/ x",
            "",
        ] {
            assert_eq!(new(bad), Err(PushError::Unknown), "{bad}");
        }
        let at = "https://web.push.apple.com/x";
        assert_eq!(
            Subscription::new(at, "AAAA", &auth).map(|_| ()),
            Err(PushError::Key)
        );
        assert_eq!(
            Subscription::new(at, &key, "!").map(|_| ()),
            Err(PushError::Key)
        );
    }
}
