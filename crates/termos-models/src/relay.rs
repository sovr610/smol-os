// SPDX-License-Identifier: GPL-3.0-or-later
//! What stands between a Codex window on a local model and the router (D-160).
//!
//! The router has a new address and a new token at each start, and Codex keeps
//! the ones it began with: at an address where nobody listens it waits for
//! ever. So the window's own process listens at an address that lasts as long
//! as the window, with a key of its own, and looks for the router at each
//! question; where there is none it starts one. The router's token, which can
//! also stop it, stays out of the environment that Codex gives its commands.

use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;

use crate::responses::Trouble;
use crate::router::{Body, MAX_BODY, client, json_response, pass, same};

/// Finds the router, or starts one: its address (with `/v1`) and its token,
/// or why there is none, for the user to read.
pub type Upstream =
    Arc<dyn Fn() -> BoxFuture<'static, Result<(String, SecretString), String>> + Send + Sync>;

fn refuse(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response<Body> {
    json_response(status, &Trouble::new(code, message).body())
}

async fn handle(req: Request<Incoming>, key: &SecretString, upstream: &Upstream) -> Response<Body> {
    let auth = req.headers().get(hyper::header::AUTHORIZATION);
    let given = auth
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !same(given.as_bytes(), key.expose_secret().as_bytes()) {
        let why = "this address is one window's own";
        return refuse(StatusCode::UNAUTHORIZED, Trouble::FINAL, why);
    }
    if (req.method(), req.uri().path()) != (&Method::POST, "/v1/responses") {
        let why = format!("no such endpoint: {}", req.uri().path());
        return refuse(StatusCode::NOT_FOUND, Trouble::FINAL, why);
    }
    let Ok(body) = Limited::new(req.into_body(), MAX_BODY).collect().await else {
        let why = "the conversation is larger than 32 MiB";
        return refuse(StatusCode::BAD_REQUEST, Trouble::FINAL, why);
    };
    match ask(body.to_bytes(), upstream).await {
        Ok(response) => response,
        // Another try finds another router.
        Err(why) if why.is_passing() => json_response(StatusCode::SERVICE_UNAVAILABLE, &why.body()),
        Err(why) => json_response(StatusCode::BAD_REQUEST, &why.body()),
    }
}

async fn ask(body: Bytes, upstream: &Upstream) -> Result<Response<Body>, Trouble> {
    let (url, token) = upstream()
        .await
        .map_err(|why| Trouble::new(Trouble::FINAL, why))?;
    let sent = client()
        .map_err(|e| Trouble::new(Trouble::FINAL, e))?
        .post(format!("{url}/responses"))
        .bearer_auth(token.expose_secret())
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    let response = sent.map_err(|e| {
        tracing::info!("the model router was lost: {e}");
        Trouble::new(Trouble::PASSING, "TermOS's model router ended")
    })?;
    Ok(pass(response, ()))
}

/// Answers one window until it is dropped.
pub async fn serve(listener: TcpListener, key: SecretString, upstream: Upstream) {
    let key = Arc::new(key);
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let (key, upstream) = (Arc::clone(&key), Arc::clone(&upstream));
        tokio::spawn(async move {
            let service = hyper::service::service_fn(|req| async {
                Ok::<_, Infallible>(handle(req, &key, &upstream).await)
            });
            // When Codex is gone this ends, and the question to the router
            // with it.
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await;
        });
    }
}

/// A chat model that the router lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct There {
    pub id: String,
    /// The context it has, or would get now.
    pub context: Option<u64>,
    /// Whether it was made to use tools.
    pub tools: bool,
    /// What a user should know of it.
    pub note: Option<String>,
}

/// The chat models of the router at `url` (with `/v1`).
pub async fn models(url: &str, token: &SecretString) -> Result<Vec<There>, String> {
    let answer = client()?
        .get(format!("{url}/models"))
        .bearer_auth(token.expose_secret())
        // It reads the start of each file, which can lie in a slow folder.
        .timeout(std::time::Duration::from_mins(1))
        .send()
        .await;
    let answer = match answer {
        Ok(a) => a.json::<serde_json::Value>().await,
        Err(e) => Err(e),
    };
    let v = answer.map_err(|e| format!("TermOS's model router does not answer: {e}"))?;
    let one = |m: &serde_json::Value| {
        Some(There {
            id: m.get("id")?.as_str()?.to_owned(),
            context: m.get("context_length").and_then(serde_json::Value::as_u64),
            tools: m.pointer("/termos/tools") != Some(&serde_json::Value::Bool(false)),
            note: m
                .pointer("/termos/note")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        })
    };
    let all = v.get("data").and_then(serde_json::Value::as_array);
    Ok(all.into_iter().flatten().filter_map(one).collect())
}
