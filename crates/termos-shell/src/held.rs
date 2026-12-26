// SPDX-License-Identifier: GPL-3.0-or-later
//! Control requests that are answered later (`pane.wait`, `agent.ask`).
//!
//! The server keeps such a request as a [`Wait`] and answers it when what it
//! waits for happens, at its limit, or when the server stops: no polling, and
//! no timer of its own. When the client goes away, so does the wait. Another
//! kind of wait is another [`On`], answered with [`Waits::answer`]; those for
//! a pane are in [`crate::server`]'s `waiting`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_core::agents::QuestionId;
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

    /// A notification: nobody would hear what comes later.
    pub(crate) fn is_for_nobody(&self) -> bool {
        self.id.is_none()
    }

    pub(crate) fn send(self, result: Result<Value, RpcError>) {
        let _ = self.tx.send(self.id.map(|id| match result {
            Ok(v) => Response::ok(id, v),
            Err(e) => Response::err(id, e),
        }));
    }
}

/// What a held request waits for.
#[derive(Debug)]
pub(crate) enum On {
    /// The pane's program ends.
    Exit(PaneId),
    /// A command of its shell ends: the first from this block on.
    Command(PaneId, u64),
    /// Its agent has ended its turn, or needs the user.
    Agent(PaneId),
    /// It prints something.
    Text(PaneId, Search),
    /// The user answers this question of an agent. It is held as long as the
    /// question is there.
    Answer(QuestionId),
}

/// A text somebody waits for.
pub(crate) struct Search {
    pub(crate) pattern: regex::bytes::Regex,
    pub(crate) scope: Scope,
    /// When the command the scope begins with has ended, it will not come.
    pub(crate) ends: bool,
    /// The line it was found in.
    pub(crate) found: Option<String>,
}

impl std::fmt::Debug for Search {
    // What a pane shows can be anything: not in logs (D-017).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Search")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Which text of a pane counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    All,
    /// What the commands from this block on print.
    From(u64),
    /// What is printed from now on.
    New,
}

impl On {
    /// The pane it is over with, when that closes.
    pub(crate) fn pane(&self) -> Option<PaneId> {
        match self {
            On::Exit(pane) | On::Command(pane, _) | On::Agent(pane) | On::Text(pane, _) => {
                Some(*pane)
            }
            On::Answer(_) => None,
        }
    }

    pub(crate) fn question(&self) -> Option<QuestionId> {
        match self {
            On::Answer(id) => Some(*id),
            _ => None,
        }
    }
}

/// A request that waits.
#[derive(Debug)]
pub(crate) struct Wait {
    pub(crate) on: On,
    /// The pane's program asks for a password, which was not known before.
    pub(crate) asks: bool,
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
        let mut said = json!({ "state": state, "seconds": ran });
        if let Some(pane) = self.on.pane() {
            said["pane"] = Value::from(pane.0);
        }
        said
    }
}

/// The requests that wait.
#[derive(Debug, Default)]
pub(crate) struct Waits(Vec<Wait>);

impl Waits {
    pub(crate) fn has_room(&self) -> bool {
        self.0.len() < MOST
    }

    /// The questions whose answers are waited for.
    pub(crate) fn questions(&self) -> BTreeSet<QuestionId> {
        let open = self.0.iter().filter(|w| !w.reply.tx.is_closed());
        open.filter_map(|w| w.on.question()).collect()
    }

    /// Keeps a request, for `limit` at most.
    pub(crate) fn add(&mut self, on: On, limit: Option<Duration>, reply: Reply) {
        if !self.has_room() {
            reply.send(Err(RpcError::new(
                codes::INTERNAL_ERROR,
                format!("{MOST} requests wait already"),
            )));
            return;
        }
        if reply.is_for_nobody() {
            return;
        }
        let since = Instant::now();
        self.0.push(Wait {
            on,
            asks: false,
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

    /// The requests that wait for something in `pane`.
    pub(crate) fn of(&mut self, pane: PaneId) -> impl Iterator<Item = &mut Wait> {
        self.0.iter_mut().filter(move |w| w.on.pane() == Some(pane))
    }

    pub(crate) fn any(&self, f: impl Fn(&Wait) -> bool) -> bool {
        self.0.iter().any(f)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
