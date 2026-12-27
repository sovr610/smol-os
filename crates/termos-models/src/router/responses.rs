// SPDX-License-Identifier: GPL-3.0-or-later
//! `POST /v1/responses`: OpenAI's Responses API, as Codex CLI speaks it, in
//! front of a model on this computer (D-160). The translation is
//! [`crate::responses`]; here is when the client hears what.

use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt as _;
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Frame;
use hyper::{Response, StatusCode};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::{Instant, Interval, interval, interval_at};

use super::{Answer, Asking, Body, MAX_BODY, Refusal, Router, event_stream, json_response};
use crate::responses::{self, Asked, Events, Trouble};

pub(super) const PATH: &str = "/v1/responses";

/// How much of an error is read.
const MAX_ERROR: usize = 64 << 10;

impl Refusal {
    /// In the words Codex knows. It asks again after any status but 400, five
    /// times, and after a 404 without this code.
    fn as_trouble(&self) -> Trouble {
        let code = match self.status.as_u16() {
            404 => "model_not_found",
            500.. => Trouble::PASSING,
            _ => Trouble::FINAL,
        };
        Trouble::new(code, self.message.clone())
    }
}

fn refuse(why: &Trouble) -> Response<Body> {
    let status = match why.code {
        "model_not_found" => StatusCode::NOT_FOUND,
        Trouble::PASSING => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    };
    json_response(status, &why.body())
}

/// What the model's server says instead of an answer.
async fn trouble_of(answer: Answer) -> Trouble {
    let status = answer.response.status().as_u16();
    let body = Limited::new(reqwest::Body::from(answer.response), MAX_ERROR)
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .unwrap_or_default();
    responses::trouble(status, &body)
}

/// An answer that has begun, or why there is none.
async fn begun(asked: Result<Answer, Refusal>) -> Result<Answer, Trouble> {
    match asked {
        Ok(a) if a.response.status().is_success() => Ok(a),
        Ok(a) => Err(trouble_of(a).await),
        Err(refusal) => Err(refusal.as_trouble()),
    }
}

/// A client that reads events.
struct Client {
    tx: mpsc::Sender<Result<Frame<Bytes>, std::io::Error>>,
    events: Events,
    /// When it has heard nothing for too long.
    tick: Interval,
}

impl Client {
    /// `None`: it is gone.
    async fn say(&mut self, text: String) -> Option<()> {
        if !text.is_empty() {
            self.tx.send(Ok(Frame::data(text.into()))).await.ok()?;
            self.tick.reset();
        }
        Some(())
    }

    /// Waits for `what`, with a sign of life now and then. `None`: the client
    /// is gone, and nobody wants it any more.
    async fn meanwhile<T>(&mut self, what: impl Future<Output = T>) -> Option<T> {
        let mut what = std::pin::pin!(what);
        loop {
            tokio::select! {
                done = &mut what => return Some(done),
                _ = self.tick.tick() => {
                    let text = self.events.waiting();
                    self.say(text).await?;
                }
                () = self.tx.closed() => return None,
            }
        }
    }

    /// Passes the answer on, also after its headers with a sign of life when
    /// the model thinks for long without a word.
    async fn read(&mut self, answer: Answer) -> Option<()> {
        self.events.set_context(answer.in_use.context);
        // The model is in use as long as this is read.
        let _in_use = answer.in_use;
        let mut body = answer.response.bytes_stream();
        while !self.events.ended() {
            // One that breaks off has ended too early as well.
            let Some(Ok(chunk)) = self.meanwhile(body.next()).await? else {
                break;
            };
            let text = self.events.feed(&chunk).concat();
            self.say(text).await?;
        }
        let last = self.events.end().unwrap_or_default();
        self.say(last).await
    }

    async fn wait_and_read(mut self, asking: Asking) -> Option<()> {
        match self.meanwhile(asking).await.map(begun)?.await {
            Ok(answer) => self.read(answer).await,
            Err(why) => {
                let last = self.events.failed(&why);
                self.say(last).await
            }
        }
    }
}

impl Router {
    pub(super) async fn respond(self: &Arc<Self>, body: &[u8]) -> Response<Body> {
        let (model, v) = match self.read(body).await {
            Ok(read) => read,
            Err(refusal) => return refuse(&refusal.as_trouble()),
        };
        let Asked {
            body: request,
            names,
            mut notes,
            summary,
        } = match responses::request(v) {
            Ok(asked) => asked,
            Err(why) => {
                tracing::info!("{}: /v1/responses: {}", model.id, why.message);
                return refuse(&why);
            }
        };
        notes.sort();
        notes.dedup();
        let tools = request
            .get("tools")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        tracing::info!(
            "{}: /v1/responses: {} bytes, {tools} tools, left out: {}",
            model.id,
            body.len(),
            if notes.is_empty() {
                "nothing".to_owned()
            } else {
                notes.join(", ")
            }
        );
        let streams = request.get("stream") == Some(&Value::Bool(true));
        let mut asking: Asking = Box::pin(Arc::clone(self).ask(model, PATH.to_owned(), request));
        if !streams {
            return match begun(asking.await).await {
                Ok(answer) => whole(answer, &names).await,
                Err(why) => refuse(&why),
            };
        }
        let patience = self.opts.patience;
        let asked = tokio::time::timeout(patience.first, &mut asking).await;
        let answer = match asked {
            Ok(asked) => match begun(asked).await {
                Ok(answer) => Some(answer),
                // What goes wrong soon has its own HTTP status.
                Err(why) => return refuse(&why),
            },
            Err(_) => None,
        };
        let (tx, rx) = mpsc::channel(8);
        let mut client = Client {
            tx,
            events: Events::new(names, None).of_a_summary(summary),
            tick: match answer {
                Some(_) => interval_at(Instant::now() + patience.every, patience.every),
                // It has waited long enough for the first one.
                None => interval(patience.every),
            },
        };
        tokio::spawn(async move {
            match answer {
                Some(answer) => client.read(answer).await,
                None => client.wait_and_read(asking).await,
            }
        });
        event_stream(rx)
    }
}

/// An answer that is not a stream.
async fn whole(answer: Answer, names: &responses::Names) -> Response<Body> {
    let Answer { response, in_use } = answer;
    let body = Limited::new(reqwest::Body::from(response), MAX_BODY)
        .collect()
        .await;
    drop(in_use);
    let read = body
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b.to_bytes()).ok());
    match read {
        Some(v) => json_response(StatusCode::OK, &responses::whole(v, names)),
        None => refuse(&Trouble::new(
            Trouble::PASSING,
            "the model's server ended before its answer did",
        )),
    }
}
