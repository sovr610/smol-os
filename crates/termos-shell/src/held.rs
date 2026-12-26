// SPDX-License-Identifier: GPL-3.0-or-later
//! Control requests that are answered later (`pane.wait`).
//!
//! The server keeps such a request as a [`Wait`] and answers it when what it
//! waits for happens, at its limit, or when the server stops: no polling, and
//! no timer of its own. When the client goes away, so does the wait. Another
//! kind of wait is another [`On`], answered where that happens with
//! [`Waits::answer`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_core::ids::PaneId;
use termos_core::wire::{Request, Response, RpcError, codes};
use tokio::sync::oneshot;

/// The most waits at once: more are refused.
pub(crate) const MOST: usize = 64;

/// One request of a client, to know it by when the client goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caller(u64);

impl Caller {
    pub(crate) fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The way back to who sent a request.
#[derive(Debug)]
pub(crate) struct Reply {
    caller: Caller,
    /// `None`: a notification, which gets no answer.
    id: Option<Value>,
    tx: oneshot::Sender<Option<Response>>,
}

impl Reply {
    pub(crate) fn new(
        caller: Caller,
        req: &Request,
        tx: oneshot::Sender<Option<Response>>,
    ) -> Self {
        Self {
            caller,
            id: req.id.clone(),
            tx,
        }
    }

    pub(crate) fn send(self, result: Result<Value, RpcError>) {
        let _ = self.tx.send(self.id.map(|id| match result {
            Ok(v) => Response::ok(id, v),
            Err(e) => Response::err(id, e),
        }));
    }
}

/// What a held request waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum On {
    /// The pane's program ends.
    Exit(PaneId),
}

impl On {
    pub(crate) fn pane(&self) -> PaneId {
        match self {
            On::Exit(pane) => *pane,
        }
    }
}

/// A request that waits.
#[derive(Debug)]
pub(crate) struct Wait {
    pub(crate) on: On,
    since: Instant,
    until: Option<Instant>,
    reply: Reply,
}

impl Wait {
    pub(crate) fn is_due(&self, now: Instant) -> bool {
        self.until.is_some_and(|u| u <= now)
    }

    /// The answer in one word, and how long it took.
    pub(crate) fn ended(&self, state: &str) -> Value {
        let ran = (self.since.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        json!({ "state": state, "pane": self.on.pane().0, "seconds": ran })
    }
}

/// The requests that wait.
#[derive(Debug, Default)]
pub(crate) struct Waits(Vec<Wait>);

impl Waits {
    /// Keeps a request, for `limit` at most.
    pub(crate) fn add(&mut self, on: On, limit: Option<Duration>, reply: Reply) {
        if self.0.len() >= MOST {
            reply.send(Err(RpcError::new(
                codes::INTERNAL_ERROR,
                format!("{MOST} requests wait already"),
            )));
            return;
        }
        // Nobody would hear the answer to a notification.
        if reply.id.is_none() {
            return;
        }
        let since = Instant::now();
        self.0.push(Wait {
            on,
            since,
            // Longer than time goes is no limit.
            until: limit.and_then(|l| since.checked_add(l)),
            reply,
        });
    }

    /// Ends every wait that `f` has an answer for.
    pub(crate) fn answer(&mut self, mut f: impl FnMut(&Wait) -> Option<Result<Value, RpcError>>) {
        for wait in std::mem::take(&mut self.0) {
            if wait.reply.tx.is_closed() {
                continue;
            }
            match f(&wait) {
                Some(result) => wait.reply.send(result),
                None => self.0.push(wait),
            }
        }
    }

    /// Nobody waits for this request any more. A client that only closed its
    /// sending side still hears why.
    pub(crate) fn left(&mut self, caller: Caller) {
        let of = |w: &mut Wait| w.reply.caller == caller;
        for wait in self.0.extract_if(.., of) {
            wait.reply.send(Err(RpcError::new(
                codes::INVALID_REQUEST,
                "the connection was closed, or too many requests came behind this one",
            )));
        }
    }

    /// When the first of them reaches its limit.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.0.iter().filter_map(|w| w.until).min()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
