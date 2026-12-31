// SPDX-License-Identifier: GPL-3.0-or-later
//! Codex on `codex app-server`: JSON-RPC, a message in each line (without its
//! `jsonrpc` member), as 0.180.0 does it. Only what is not marked experimental in
//! its protocol is used.
//!
//! - **`cwd` is never named.** With it in `thread/start` Codex writes into the
//!   user's settings that the project is trusted. It works in the folder that it
//!   is started in.
//! - **The user is named as the one who decides.** Codex can have its own model do
//!   that by default, and what is allowed runs outside of its sandbox. Where it
//!   does not confirm that, the talk ends before it began.
//! - Whatever else it asks for is refused.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{Value, json};

use super::{MessageId, Shown, Step, Wish, as_line};
use crate::events::{Event, Failure, Tokens, masked_line};

/// What it is started with.
pub const ARGS: &[&str] = &["app-server"];

/// How TermOS names itself. In its records a session of ours has this name.
pub const CLIENT: &str = "termos_harness";

/// What a session is to be like.
#[derive(Clone, Default)]
pub struct Wanted {
    pub prompt: String,
    pub model: Option<String>,
    /// It may change files in the project; else it only reads.
    pub writes: bool,
    /// The user can be asked. Only where it writes: what is allowed runs outside
    /// of its sandbox.
    pub asks: bool,
    /// Go on in this session.
    pub resume: Option<String>,
}

/// What a request of ours was for.
#[derive(Debug, Clone, PartialEq)]
enum Sent {
    Initialize,
    Thread,
    Turn(Option<MessageId>),
    Steer(MessageId),
    Interrupt,
}

pub struct Talk {
    wanted: Wanted,
    next: u64,
    sent: BTreeMap<u64, Sent>,
    thread: Option<String>,
    /// The turn at work.
    turn: Option<String>,
    /// A turn was asked for and has not begun.
    starting: bool,
    /// Messages for the next turn.
    queue: VecDeque<(MessageId, String)>,
    /// Given to the turn at work, and not read yet.
    steered: Vec<(MessageId, String)>,
    /// Requests of Codex's that wait for the user: their ids.
    open: BTreeMap<String, Value>,
    /// The files of a change and what changes in them, by the change's id.
    changes: BTreeMap<String, Vec<Change>>,
    text: String,
    /// When the windows of the plan's limit that are used up reset.
    resets: Option<i64>,
    stopping: bool,
    over: bool,
}

/// When the limits that `p` (`account/rateLimits/updated`) says are used up have
/// all reset (Unix seconds).
fn resets(p: &Value) -> Option<i64> {
    let windows = ["primary", "secondary"].map(|w| &p["rateLimits"][w]);
    let full = windows.iter().filter(|w| {
        let used = w["usedPercent"].as_f64();
        used.is_some_and(|u| u >= 100.0)
    });
    full.filter_map(|w| w["resetsAt"].as_i64()).max()
}

/// The most changes that are remembered: each can be asked about only while it is
/// the latest.
const CHANGES: usize = 64;

fn str_of<'a>(v: &'a Value, at: &str) -> Option<&'a str> {
    v.pointer(at).and_then(Value::as_str)
}

/// `codexErrorInfo`: a word, or an object with one.
fn failure(error: &Value) -> Failure {
    let info = &error["codexErrorInfo"];
    let word = info
        .as_str()
        .or_else(|| info.as_object()?.keys().next().map(String::as_str));
    match word.unwrap_or_default() {
        "usageLimitExceeded" => Failure::Limit,
        "rateLimitExceeded"
        | "serverOverloaded"
        | "flexUnavailable"
        | "internalServerError"
        | "policyCapacityUnavailable"
        | "httpConnectionFailed"
        | "responseStreamConnectionFailed"
        | "responseStreamDisconnected"
        | "responseTooManyFailedAttempts" => Failure::Busy,
        "unauthorized" => Failure::SignedOut,
        "apiKeySpendLimitExceeded"
        | "projectSpendLimitExceeded"
        | "organizationSpendLimitExceeded"
        | "gatewaySpendLimitExceeded" => Failure::Billing,
        _ => Failure::Task,
    }
}

impl Talk {
    pub fn new(wanted: Wanted) -> Self {
        Self {
            wanted,
            next: 0,
            sent: BTreeMap::new(),
            thread: None,
            turn: None,
            starting: false,
            queue: VecDeque::new(),
            steered: Vec::new(),
            open: BTreeMap::new(),
            changes: BTreeMap::new(),
            text: String::new(),
            resets: None,
            stopping: false,
            over: false,
        }
    }

    fn call(&mut self, what: Sent, method: &str, params: &Value) -> String {
        self.next += 1;
        self.sent.insert(self.next, what);
        as_line(&json!({ "method": method, "id": self.next, "params": params }))
    }

    pub fn begin(&mut self) -> String {
        let params = json!({
            "clientInfo": {
                "name": CLIENT,
                "title": "TermOS",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        self.call(Sent::Initialize, "initialize", &params)
    }

    fn start_thread(&mut self) -> String {
        let w = &self.wanted;
        let mut params = json!({
            "sandbox": if w.writes { "workspace-write" } else { "read-only" },
            "approvalPolicy": if w.asks { "on-request" } else { "never" },
            "approvalsReviewer": "user",
        });
        if let Some(m) = &w.model {
            params["model"] = m.as_str().into();
        }
        match w.resume.clone() {
            Some(id) => {
                params["threadId"] = id.into();
                self.call(Sent::Thread, "thread/resume", &params)
            }
            None => self.call(Sent::Thread, "thread/start", &params),
        }
    }

    fn start_turn(&mut self, id: Option<MessageId>, text: &str) -> String {
        self.starting = true;
        let mut params = json!({
            "threadId": self.thread,
            "input": [{ "type": "text", "text": text }],
        });
        if let Some(id) = id {
            params["clientUserMessageId"] = name_of(id).into();
        }
        self.call(Sent::Turn(id), "turn/start", &params)
    }

    pub fn say(&mut self, id: MessageId, text: &str) -> Vec<String> {
        if self.over || self.stopping {
            return Vec::new();
        }
        let Some(turn) = self.turn.clone() else {
            // The first or the next turn is about to begin.
            self.queue.push_back((id, text.to_owned()));
            return Vec::new();
        };
        self.steered.push((id, text.to_owned()));
        let params = json!({
            "threadId": self.thread,
            "expectedTurnId": turn,
            "clientUserMessageId": name_of(id),
            "input": [{ "type": "text", "text": text }],
        });
        vec![self.call(Sent::Steer(id), "turn/steer", &params)]
    }

    pub fn answer(&mut self, key: &str, allow: bool) -> Vec<String> {
        let Some(id) = self.open.remove(key) else {
            return Vec::new();
        };
        let decision = if allow { "accept" } else { "decline" };
        vec![as_line(
            &json!({ "id": id, "result": { "decision": decision } }),
        )]
    }

    pub fn interrupt(&mut self) -> Vec<String> {
        if self.over || std::mem::replace(&mut self.stopping, true) {
            return Vec::new();
        }
        let (Some(thread), Some(turn)) = (&self.thread, &self.turn) else {
            return Vec::new();
        };
        let params = json!({ "threadId": thread, "turnId": turn });
        vec![self.call(Sent::Interrupt, "turn/interrupt", &params)]
    }

    pub fn line(&mut self, line: &str) -> Step {
        let mut step = Step::default();
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return step;
        };
        match (v["method"].as_str(), v.get("id")) {
            (Some(method), Some(id)) => self.asked(method, id, &v["params"], &mut step),
            (Some(method), None) => self.told(method, &v["params"], &mut step),
            (None, Some(id)) => {
                let ours = id.as_u64().and_then(|n| self.sent.remove(&n));
                if let Some(what) = ours {
                    self.answered(&what, &v, &mut step);
                }
            }
            (None, None) => {}
        }
        step
    }

    /// The answer to a request of ours.
    fn answered(&mut self, what: &Sent, v: &Value, step: &mut Step) {
        let error = v.get("error").map(|e| {
            let said = e["message"].as_str().unwrap_or("it refused");
            masked_line(said, 300)
        });
        match (what, error) {
            (Sent::Initialize, None) => {
                step.send.push(as_line(&json!({ "method": "initialized" })));
                step.send.push(self.start_thread());
            }
            (Sent::Initialize, Some(why)) => self.cannot(why, step),
            (Sent::Thread, None) => {
                let r = &v["result"];
                let Some(id) = str_of(r, "/thread/id") else {
                    return self.cannot("it names no session".into(), step);
                };
                if self.wanted.asks && r["approvalsReviewer"] != "user" {
                    let why = "it does not leave the decisions to the user";
                    return self.cannot(why.into(), step);
                }
                self.thread = Some(id.to_owned());
                step.events.push(Event::Started {
                    session: Some(id.to_owned()),
                    model: r["model"].as_str().map(str::to_owned),
                });
                let prompt = std::mem::take(&mut self.wanted.prompt);
                step.send.push(self.start_turn(None, &prompt));
            }
            // A session that is not there: as with `codex exec`, the caller
            // begins a new one.
            (Sent::Thread, Some(why)) if self.wanted.resume.is_some() => {
                step.events.push(Event::Failed(why));
                step.lost = true;
                self.end(step);
            }
            (Sent::Thread, Some(why)) => self.cannot(why, step),
            (Sent::Turn(_), None) => {
                if let Some(id) = str_of(v, "/result/turn/id") {
                    self.begins(id, step);
                }
            }
            (Sent::Turn(_), Some(why)) => {
                self.starting = false;
                self.result(Some((why, Failure::Task)), step);
            }
            // The turn ended meanwhile: the next one begins with it.
            (Sent::Steer(id), Some(_)) => {
                if let Some(at) = self.steered.iter().position(|(i, _)| i == id) {
                    self.queue.push_back(self.steered.remove(at));
                }
                self.next_turn(step);
            }
            (Sent::Steer(_) | Sent::Interrupt, _) => {}
        }
    }

    /// It does not speak what is needed.
    fn cannot(&mut self, why: String, step: &mut Step) {
        self.over = true;
        step.cannot = Some(why);
        step.over = true;
    }

    fn end(&mut self, step: &mut Step) {
        self.over = true;
        step.over = true;
        step.gone.extend(std::mem::take(&mut self.open).into_keys());
    }

    fn begins(&mut self, turn: &str, step: &mut Step) {
        if !self.starting {
            return;
        }
        self.starting = false;
        self.turn = Some(turn.to_owned());
        // What came before there was a turn.
        for (id, text) in std::mem::take(&mut self.queue) {
            step.send.extend(self.say(id, &text));
        }
        if self.stopping {
            self.stopping = false;
            step.send.extend(self.interrupt());
        }
    }

    /// Begins another turn with what is left to say, when none is at work.
    fn next_turn(&mut self, step: &mut Step) {
        if self.over || self.stopping || self.turn.is_some() || self.starting {
            return;
        }
        if let Some((id, text)) = self.queue.pop_front() {
            step.send.push(self.start_turn(Some(id), &text));
        }
    }

    /// A turn is over: with its answer, or for this reason.
    fn result(&mut self, failed: Option<(String, Failure)>, step: &mut Step) {
        self.turn = None;
        let text = std::mem::take(&mut self.text);
        let error = failed.is_some();
        let text = match failed {
            Some((why, kind)) => {
                step.events.push(Event::Failed(why.clone()));
                step.events.push(Event::Problem(kind));
                why
            }
            None => text,
        };
        step.events.push(Event::Result {
            text,
            error,
            cost: None,
            // They are told for the whole session (`Event::Usage`).
            tokens: Tokens::default(),
            denied: Vec::new(),
        });
        // What it was given and did not come to: for the next turn.
        let left = std::mem::take(&mut self.steered);
        self.queue.extend(left);
        if !error {
            self.next_turn(step);
        }
        if !self.starting {
            self.end(step);
        }
    }

    /// It told something.
    fn told(&mut self, method: &str, p: &Value, step: &mut Step) {
        // Its agents have sessions of their own; what they do is shown, but how
        // they end is not how the task ends.
        let ours = p["threadId"]
            .as_str()
            .is_some_and(|t| Some(t) == self.thread.as_deref());
        match method {
            "turn/started" if ours => {
                if let Some(id) = str_of(p, "/turn/id") {
                    let id = id.to_owned();
                    self.begins(&id, step);
                }
            }
            "item/started" => self.item(&p["item"], false, ours, step),
            "item/completed" => self.item(&p["item"], true, ours, step),
            "thread/tokenUsage/updated" if ours => {
                let u = &p["tokenUsage"]["total"];
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                let cached = n("cachedInputTokens");
                step.events.push(Event::Usage(Tokens {
                    // Codex counts cached input inside its input tokens.
                    input: n("inputTokens").saturating_sub(cached),
                    output: n("outputTokens"),
                    cache_read: cached,
                    cache_write: 0,
                }));
            }
            // Of the plan, not of a thread.
            "account/rateLimits/updated" => self.resets = resets(p),
            "turn/completed" if ours => {
                let turn = &p["turn"];
                // Of a turn that is not at work any more.
                let id = turn["id"].as_str();
                if self.turn.is_some() && id != self.turn.as_deref() {
                    return;
                }
                let failed = match turn["status"].as_str() {
                    Some("completed") => None,
                    Some("interrupted") => Some(("interrupted".to_owned(), Failure::Task)),
                    _ => {
                        let e = &turn["error"];
                        let why = e["message"].as_str().unwrap_or("the turn failed");
                        Some((why.to_owned(), failure(e)))
                    }
                };
                if matches!(failed, Some((_, Failure::Limit))) {
                    step.events.extend(self.resets.map(Event::Resets));
                }
                self.starting = false;
                self.result(failed, step);
            }
            "serverRequest/resolved" => {
                let key = p["requestId"].to_string();
                if self.open.remove(&key).is_some() {
                    step.gone.push(key);
                }
            }
            "warning" | "configWarning" => {
                let said = p["message"].as_str().or_else(|| p["summary"].as_str());
                step.events.extend(said.map(|m| Event::Tool {
                    name: "warning".into(),
                    detail: masked_line(m, 200),
                }));
            }
            _ => {}
        }
    }

    fn item(&mut self, item: &Value, done: bool, ours: bool, step: &mut Step) {
        let of = |k: &str| item[k].as_str().unwrap_or_default();
        let tool = |name: &str, detail: &str| Event::Tool {
            name: name.to_owned(),
            detail: masked_line(detail, 100),
        };
        let event = match (of("type"), done) {
            ("userMessage", true) => {
                let id = of("clientId")
                    .strip_prefix(NAME)
                    .and_then(|n| n.parse().ok());
                if let Some(id) = id {
                    self.steered.retain(|(i, _)| *i != id);
                    step.read.push(id);
                }
                return;
            }
            ("agentMessage", true) if !of("text").is_empty() => {
                if ours {
                    self.text = of("text").to_owned();
                }
                Event::Text(of("text").to_owned())
            }
            ("commandExecution", false) => tool("command", of("command")),
            ("fileChange", false) => {
                let all = item["changes"].as_array().into_iter().flatten();
                let files = all.map(Change::of).collect();
                if self.changes.len() >= CHANGES {
                    self.changes.pop_first();
                }
                self.changes.insert(of("id").to_owned(), files);
                return;
            }
            ("fileChange", true) => {
                let files = self.changes.remove(of("id")).unwrap_or_default();
                let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
                tool("edit", &names.join(", "))
            }
            ("mcpToolCall", false) => tool("mcp tool call", of("tool")),
            ("webSearch", false) => tool("web search", of("query")),
            _ => return,
        };
        step.events.push(event);
    }

    /// It asks for something.
    fn asked(&mut self, method: &str, id: &Value, p: &Value, step: &mut Step) {
        let shown = match method {
            _ if !self.wanted.asks || self.stopping => None,
            "item/commandExecution/requestApproval" => Some(command(p)),
            "item/fileChange/requestApproval" => {
                let files = p["itemId"].as_str().and_then(|i| self.changes.get(i));
                Some(files.and_then(|f| change(f, p)))
            }
            _ => None,
        };
        let Some(shown) = shown else {
            // In the form of an answer where it has one: to an error it can say
            // more to the model than "no".
            step.send.push(as_line(&match method {
                "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                    json!({ "id": id, "result": { "decision": "decline" } })
                }
                "mcpServer/elicitation/request" => {
                    json!({ "id": id, "result": { "action": "decline" } })
                }
                _ => json!({ "id": id, "error": {
                    "code": -32601, "message": "TermOS does not answer this",
                }}),
            }));
            return;
        };
        let key = id.to_string();
        self.open.insert(key.clone(), id.clone());
        step.wishes.push(Wish { key, shown });
    }
}

/// How a message of the user's is named there.
const NAME: &str = "termos-";

fn name_of(id: MessageId) -> String {
    format!("{NAME}{id}")
}

/// What it would run, `None` when that is not all of it.
fn command(p: &Value) -> Option<Shown> {
    // Another kind (what is typed into a running program) shows less than it
    // does. And one that wants the network names the host, not the command.
    if p["kind"].as_str().is_some_and(|k| k != "command") {
        return None;
    }
    let text = p["command"].as_str().filter(|c| !c.trim().is_empty())?;
    let mut more = vec![("runs outside of Codex's sandbox".to_owned(), String::new())];
    if let Some(why) = p["reason"].as_str().filter(|r| !r.trim().is_empty()) {
        more.push(("the agent says why".to_owned(), why.to_owned()));
    }
    if let Some(folder) = p["cwd"].as_str() {
        more.push(("in".to_owned(), folder.to_owned()));
    }
    Some(Shown {
        text: text.to_owned(),
        more,
    })
}

/// One file of a change.
struct Change {
    path: String,
    diff: String,
    kind: Option<Kind>,
}

enum Kind {
    Create,
    Delete,
    Change,
    MoveTo(String),
}

impl Change {
    fn of(c: &Value) -> Self {
        let part = |k: &str| c[k].as_str().unwrap_or_default().to_owned();
        let to = |k: &str| str_of(&c["kind"], k).map(str::to_owned);
        Self {
            path: part("path"),
            diff: part("diff"),
            kind: match c["kind"]["type"].as_str() {
                Some("add") => Some(Kind::Create),
                Some("delete") => Some(Kind::Delete),
                Some("update") => Some(
                    to("/move_path")
                        .or_else(|| to("/movePath"))
                        .map_or(Kind::Change, Kind::MoveTo),
                ),
                _ => None,
            },
        }
    }

    /// What it does to the file; `None`: nobody could tell.
    fn shown(&self) -> Option<String> {
        let (path, diff) = (&self.path, &self.diff);
        if path.is_empty() {
            return None;
        }
        // Its text alone looks the same whether it comes or goes.
        let each = |sign: char| {
            let lines = diff.lines().map(|l| format!("\n{sign} {l}"));
            lines.collect::<String>()
        };
        Some(match self.kind.as_ref()? {
            Kind::Create => format!("create {path}{}", each('+')),
            Kind::Delete => format!("DELETE {path}{}", each('-')),
            Kind::Change if diff.is_empty() => return None,
            Kind::Change => format!("change {path}\n{diff}"),
            Kind::MoveTo(to) => format!("move {path}\nto {to}\n{diff}"),
        })
    }
}

/// A change that its sandbox does not allow. `None`: nobody could see all of what
/// a yes means.
fn change(files: &[Change], p: &Value) -> Option<Shown> {
    // A whole folder from then on, not this change.
    let more_than_this = p["grantRoot"].is_string();
    let all: Option<Vec<String>> = files.iter().map(Change::shown).collect();
    let all = all.filter(|a| !a.is_empty() && !more_than_this)?;
    let mut more = vec![("outside of what Codex may change".to_owned(), String::new())];
    if let Some(why) = p["reason"].as_str().filter(|r| !r.trim().is_empty()) {
        more.push(("the agent says why".to_owned(), why.to_owned()));
    }
    Some(Shown {
        text: all.join("\n"),
        more,
    })
}

/// Prompts, the user's messages and what an agent wrote: for no log.
impl std::fmt::Debug for Talk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Talk")
            .field("thread", &self.thread)
            .field("turn", &self.turn)
            .field("over", &self.over)
            .finish_non_exhaustive()
    }
}
