// SPDX-License-Identifier: GPL-3.0-or-later
//! What stands between a Codex window and the router (D-160), with a server
//! in the router's place that says one thing.

// The client needs TLS support compiled in (D-065).
#![cfg(feature = "tls")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use secrecy::SecretString;
use termos_models::relay::{Upstream, serve};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const LONG: Duration = Duration::from_mins(1);

/// A server in the router's place.
struct Standin {
    url: String,
    /// The questions it got, whole.
    asked: mpsc::UnboundedReceiver<String>,
    /// One for each connection that the other side closed.
    left: mpsc::UnboundedReceiver<()>,
    task: tokio::task::JoinHandle<()>,
}

/// Reads one question.
async fn question(s: &mut TcpStream) -> String {
    let mut got = Vec::new();
    loop {
        let text = String::from_utf8_lossy(&got).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head.to_ascii_lowercase();
            let length = length
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok());
            if body.len() >= length.unwrap_or(0) {
                return text;
            }
        }
        let mut piece = [0; 4096];
        let n = s.read(&mut piece).await.expect("read");
        assert!(n > 0, "it closed after {text:?}");
        got.extend_from_slice(&piece[..n]);
    }
}

async fn router(answer: &'static str) -> Standin {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}/v1", listener.local_addr().expect("address"));
    let (tell, asked) = mpsc::unbounded_channel();
    let (tell_left, left) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.expect("accept");
            let _ = tell.send(question(&mut s).await);
            s.write_all(answer.as_bytes()).await.expect("write");
            if answer.contains("connection: close") {
                continue;
            }
            // More would come, for whoever waits.
            let mut rest = [0; 16];
            while s.read(&mut rest).await.is_ok_and(|n| n > 0) {}
            let _ = tell_left.send(());
        }
    });
    Standin {
        url,
        asked,
        left,
        task,
    }
}

/// The relay's address; what it finds is `Ok` with an address and a token.
async fn relay(found: Arc<Mutex<Result<(String, String), String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let upstream: Upstream = Arc::new(move || {
        let now = found.lock().expect("lock").clone();
        Box::pin(async move { now.map(|(url, token)| (url, SecretString::from(token))) })
    });
    tokio::spawn(serve(listener, "window-key".into(), upstream));
    url
}

fn client() -> &'static reqwest::Client {
    termos_models::hub::client().expect("client")
}

async fn ask(url: &str, key: &str, body: &str) -> (u16, String, String) {
    let r = client()
        .post(format!("{url}/v1/responses"))
        .bearer_auth(key)
        .body(body.to_owned())
        .send()
        .await
        .expect("an answer");
    let status = r.status().as_u16();
    let kind = r.headers()["content-type"].to_str().expect("text");
    (status, kind.to_owned(), r.text().await.expect("text"))
}

fn code(text: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"));
    v["error"]["code"].as_str().expect("a code").to_owned()
}

const ONE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 8\r\n\
                   connection: close\r\n\r\ndata: 1\n";
const TWO: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n\
                   content-length: 5\r\nconnection: close\r\n\r\n{\"a\"}";

/// A window outlives the router it began with.
#[tokio::test(flavor = "current_thread")]
async fn another_router_later_is_found() {
    let mut first = router(ONE).await;
    let found = Arc::new(Mutex::new(Ok((first.url.clone(), "one".to_owned()))));
    let url = relay(Arc::clone(&found)).await;
    let (status, kind, text) = ask(&url, "window-key", "{\"n\":1}").await;
    assert_eq!(
        (status, kind.as_str(), text.as_str()),
        (200, "text/event-stream", "data: 1\n")
    );
    let asked = first.asked.recv().await.expect("a question");
    assert!(asked.starts_with("POST /v1/responses HTTP/1.1"), "{asked}");
    assert!(asked.contains("authorization: Bearer one\r\n"), "{asked}");
    assert!(asked.ends_with("\r\n\r\n{\"n\":1}"), "{asked}");
    assert!(!asked.contains("window-key"), "{asked}");
    // It ends without a word: Codex asks again after that.
    first.task.abort();
    let _ = (&mut first.task).await;
    let (status, _, text) = ask(&url, "window-key", "{}").await;
    assert_eq!((status, code(&text).as_str()), (503, "server_error"));
    let mut second = router(TWO).await;
    *found.lock().expect("lock") = Ok((second.url.clone(), "two".to_owned()));
    let (status, kind, text) = ask(&url, "window-key", "{}").await;
    // What the router says is passed on, whatever it is.
    assert_eq!(
        (status, kind.as_str(), text.as_str()),
        (400, "application/json", "{\"a\"}")
    );
    let asked = second.asked.recv().await.expect("a question");
    assert!(asked.contains("authorization: Bearer two\r\n"), "{asked}");
}

/// The router can be told to stop, and to run other models: a command that
/// Codex runs could read the window's key.
#[tokio::test(flavor = "current_thread")]
async fn only_answers_pass_the_relay() {
    let mut one = router(ONE).await;
    let found = Ok((one.url.clone(), "one".to_owned()));
    let url = relay(Arc::new(Mutex::new(found))).await;
    for key in ["", "wrong", "one"] {
        assert_eq!(ask(&url, key, "{}").await.0, 401, "{key}");
    }
    let to = |method: reqwest::Method, path: &str| {
        let r = client().request(method, format!("{url}{path}"));
        r.bearer_auth("window-key").send()
    };
    for (method, path) in [
        (reqwest::Method::POST, "/admin/stop"),
        (reqwest::Method::GET, "/v1/models"),
        (reqwest::Method::GET, "/v1/responses"),
        (reqwest::Method::POST, "/v1/chat/completions"),
    ] {
        let r = to(method, path).await.expect("an answer");
        assert_eq!(r.status().as_u16(), 404, "{path}");
    }
    assert!(one.asked.try_recv().is_err(), "the router heard of it");
}

#[tokio::test(flavor = "current_thread")]
async fn a_router_that_does_not_start_is_said_once() {
    let why = "the model router did not start: its log is in /logs";
    let url = relay(Arc::new(Mutex::new(Err(why.to_owned())))).await;
    let (status, _, text) = ask(&url, "window-key", "{}").await;
    // After any other status Codex asks again.
    assert_eq!((status, code(&text).as_str()), (400, "invalid_prompt"));
    assert!(text.contains(why), "{text}");
}

/// Esc in Codex: nobody wants the rest of the answer.
#[tokio::test(flavor = "current_thread")]
async fn a_question_that_was_taken_back_stops() {
    const NO_END: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                          transfer-encoding: chunked\r\n\r\n3\r\n:\n\n\r\n";
    // Before the first word of the answer, and in the middle of it.
    for said in ["", NO_END] {
        let mut one = router(said).await;
        let found = Ok((one.url.clone(), "one".to_owned()));
        let url = relay(Arc::new(Mutex::new(found))).await;
        let waits = tokio::spawn(async move { ask(&url, "window-key", "{}").await });
        let asked = tokio::time::timeout(LONG, one.asked.recv()).await;
        assert!(asked.expect("in time").is_some());
        waits.abort();
        let left = tokio::time::timeout(LONG, one.left.recv()).await;
        assert!(left.expect("in time").is_some());
    }
}
