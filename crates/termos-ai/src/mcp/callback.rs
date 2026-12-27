// SPDX-License-Identifier: GPL-3.0-or-later
//! The browser comes back from a sign-in (D-161): the port on this computer
//! that waits for it, and what its address says.
//!
//! Every program here can reach the port, and a browser opens connections it
//! says nothing on. Only the answer to this sign-in ends the waiting: the one
//! with its `state`.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use secrecy::{ExposeSecret, SecretString};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

/// The longest request or address that is read.
const MOST: usize = 8 * 1024;
/// Where the browser comes back to.
pub(super) const PATH: &str = "/callback";
/// How long one connection may take to say what it wants.
const SLOW: Duration = Duration::from_secs(10);

/// What the address says to which the browser came back.
#[derive(Clone)]
pub struct Callback {
    pub state: SecretString,
    pub answer: Answer,
    /// Who says so (RFC 9207).
    pub issuer: Option<String>,
}

#[derive(Clone)]
pub enum Answer {
    /// Good for one exchange.
    Code(SecretString),
    /// The service's word for it (`access_denied`), and its explanation.
    Refused {
        error: String,
        about: Option<String>,
    },
}

impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.answer {
            Answer::Code(_) => "Callback(a code)",
            Answer::Refused { .. } => "Callback(a refusal)",
        })
    }
}

/// Why an address is no answer to a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Bad {
    #[error("That is no address of a sign-in")]
    NoAddress,
    #[error("That address is too long")]
    TooLong,
    #[error("That address says something twice")]
    Twice,
    #[error("That address has neither a code nor a refusal in it")]
    Nothing,
}

/// Reads the address the browser came back to: a whole one, or the target of
/// a request (`/callback?code=…`).
pub fn parse(text: &str) -> Result<Callback, Bad> {
    let text = text.trim();
    if text.len() > MOST {
        return Err(Bad::TooLong);
    }
    let here = Url::parse("http://localhost/").map_err(|_| Bad::NoAddress)?;
    let url = match text.starts_with('/') {
        true => here.join(text),
        false => Url::parse(text),
    };
    let url = url.map_err(|_| Bad::NoAddress)?;
    if url.path() != PATH {
        return Err(Bad::NoAddress);
    }
    let (mut code, mut state, mut issuer, mut error, mut about) = (None, None, None, None, None);
    for (key, value) in url.query_pairs() {
        let slot = match key.as_ref() {
            "code" => &mut code,
            "state" => &mut state,
            "iss" => &mut issuer,
            "error" => &mut error,
            "error_description" => &mut about,
            _ => continue,
        };
        // Which of them would count?
        if slot.replace(value.into_owned()).is_some() {
            return Err(Bad::Twice);
        }
    }
    let answer = match (error, code) {
        (Some(error), _) => Answer::Refused { error, about },
        (None, Some(code)) => Answer::Code(code.into()),
        (None, None) => return Err(Bad::Nothing),
    };
    Ok(Callback {
        state: state.ok_or(Bad::Nothing)?.into(),
        answer,
        issuer,
    })
}

/// The port that waits for the browser.
#[derive(Debug)]
pub(super) struct Listener {
    pub port: u16,
    at: Vec<TcpListener>,
}

impl Listener {
    /// Waits at `port`, or at any that is free. The browser is sent to
    /// `localhost`, which can be either of two addresses: a program that
    /// waited at the other one would get the code.
    pub(super) async fn open(port: Option<u16>) -> Result<Self, String> {
        const TRIES: usize = 20;
        let mut why = String::new();
        for _ in 0..if port.is_some() { 1 } else { TRIES } {
            match Self::both(port.unwrap_or(0)).await {
                Ok(l) => return Ok(l),
                Err(e) => why = e.to_string(),
            }
        }
        Err(match port {
            Some(p) => format!("port {p} on this computer is not free ({why})"),
            None => format!("no port on this computer is free ({why})"),
        })
    }

    async fn both(port: u16) -> std::io::Result<Self> {
        let v4 = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
        let port = v4.local_addr()?.port();
        let mut at = vec![v4];
        match TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await {
            Ok(v6) => at.push(v6),
            Err(e) if matches!(e.kind(), ErrorKind::AddrInUse | ErrorKind::PermissionDenied) => {
                return Err(e);
            }
            // A computer without IPv6.
            Err(e) => tracing::debug!("no sign-in over IPv6: {e}"),
        }
        Ok(Self { port, at })
    }

    /// Waits for the answer with this `state`.
    pub(super) async fn answer(self, state: SecretString) -> Option<Callback> {
        let (tx, mut rx) = mpsc::channel(1);
        let state = Arc::new(state);
        // All of it ends with this function.
        let mut waiting = JoinSet::new();
        for listener in self.at {
            let (tx, state) = (tx.clone(), Arc::clone(&state));
            waiting.spawn(async move {
                let mut talks = JoinSet::new();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        // Too many open files, say: others may end soon.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    };
                    while talks.try_join_next().is_some() {}
                    let (tx, state) = (tx.clone(), Arc::clone(&state));
                    talks.spawn(async move {
                        let one = talk(stream, &state);
                        if let Ok(Some(c)) = tokio::time::timeout(SLOW, one).await {
                            let _ = tx.send(c).await;
                        }
                    });
                }
            });
        }
        drop(tx);
        rx.recv().await
    }
}

pub(super) fn is_the_answer(callback: &Callback, state: &SecretString) -> bool {
    callback.state.expose_secret() == state.expose_secret()
}

const PAGE: &str = "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>TermOS</title>\
    <p>TermOS has the answer. You can close this page and go back to it.</p></html>";

/// One connection: the answer, if it brings it.
async fn talk(mut stream: TcpStream, state: &SecretString) -> Option<Callback> {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 || head.len() + n > MOST {
            return None;
        }
        head.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&head);
    let target = head.strip_prefix("GET ").and_then(|h| h.split(' ').next());
    let found = target
        .and_then(|t| parse(t).ok())
        .filter(|c| is_the_answer(c, state));
    let (status, body) = match found {
        Some(_) => ("200 OK", PAGE),
        None => ("404 Not Found", ""),
    };
    // The address has the code in it: no other page gets to know it.
    let reply = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\
         cache-control: no-store\r\nreferrer-policy: no-referrer\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(text: &str) -> Result<(String, String, Option<String>), Bad> {
        let c = parse(text)?;
        let Answer::Code(code) = &c.answer else {
            panic!("a refusal: {text}")
        };
        let plain = |s: &SecretString| s.expose_secret().to_owned();
        Ok((plain(code), plain(&c.state), c.issuer.clone()))
    }

    #[test]
    fn a_target_and_a_whole_address_say_the_same() {
        let issuer = Some("https://a.example".to_owned());
        let is = Ok(("a b".to_owned(), "s".to_owned(), issuer));
        let query = "/callback?code=a%20b&state=s&iss=https%3A%2F%2Fa.example&more=1#_=_";
        assert_eq!(code(query), is);
        assert_eq!(code(&format!("  http://localhost:3118{query}\n")), is);
        assert_eq!(code(&format!("http://127.0.0.1:1{query}")), is);
    }

    #[test]
    fn what_is_no_answer_is_said() {
        for (text, why) in [
            ("", Bad::NoAddress),
            ("abc", Bad::NoAddress),
            ("/", Bad::NoAddress),
            ("/favicon.ico", Bad::NoAddress),
            ("/callback", Bad::Nothing),
            ("/callback?code=a", Bad::Nothing),
            ("/callback?state=a", Bad::Nothing),
            ("/callback?code=a&code=b&state=s", Bad::Twice),
            ("/callback?code=a&state=s&state=t", Bad::Twice),
            ("/callback?code=a&state=s&iss=x&iss=y", Bad::Twice),
        ] {
            assert_eq!(parse(text).expect_err(text), why, "{text}");
        }
        let long = format!("/callback?code={}&state=s", "a".repeat(MOST));
        assert_eq!(parse(&long).expect_err("long"), Bad::TooLong);
    }

    #[test]
    fn a_refusal_counts_more_than_a_code() {
        let c = parse("/callback?error=access_denied&error_description=No+way&code=a&state=s");
        let c = c.expect("an answer");
        assert!(!format!("{c:?}").contains("code"), "{c:?}");
        match c.answer {
            Answer::Refused { error, about } => {
                assert_eq!(error, "access_denied");
                assert_eq!(about.as_deref(), Some("No way"));
            }
            Answer::Code(_) => panic!("a code"),
        }
    }

    #[tokio::test]
    async fn a_port_that_is_taken_is_said() {
        let first = Listener::open(None).await.expect("a port");
        let why = Listener::open(Some(first.port)).await.expect_err("taken");
        assert!(why.contains(&first.port.to_string()), "{why}");
        // Another program at the other address of `localhost` counts, too.
        if first.at.len() == 2 {
            let port = first.port;
            let v6 = first.at.into_iter().nth(1).expect("the second");
            assert!(Listener::open(Some(port)).await.is_err());
            drop(v6);
            Listener::open(Some(port)).await.expect("free again");
        }
    }
}
