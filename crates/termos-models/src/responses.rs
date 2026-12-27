// SPDX-License-Identifier: GPL-3.0-or-later
//! OpenAI's Responses API between Codex CLI and llama-server (D-160). Both
//! speak it, but not the same parts of it.
//!
//! To the model ([`request`]):
//! - What a client says as `system` or `developer` before the conversation
//!   becomes one text at its start, and a later one a marked message of the
//!   user: many chat templates take one system message only, and only there.
//! - A `namespace` of tools (an MCP server) becomes plain functions,
//!   `mcp__termos__read_pane`; llama-server drops it without a word. Tools
//!   that OpenAI's own servers would run are left out, and noted.
//! - An item llama-server does not know would block the conversation for good.
//!   What says nothing to a model is left out and noted; anything else is
//!   refused by its name.
//!
//! Back ([`Events`], [`whole`]):
//! - Calls get their namespace again.
//! - While the model loads or reads there are events: Codex gives up after
//!   300 s without one, and a comment does not count.
//! - What went wrong is `response.failed`, with a code Codex knows: it asks
//!   again after most of them, up to five times, and each time a model would
//!   load again.
//!
//! A plain request of another client, and its answer, stay as they are.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// The longest line of an answer. An item of it is one line.
const LONGEST_LINE: usize = 32 << 20;

/// How close to the end of its context an answer may end by itself. Where
/// llama.cpp runs out of it, it counts up to the last token or two.
const NEAR_THE_END: u64 = 2;

/// A request as llama-server takes it.
#[derive(Debug)]
pub struct Asked {
    pub body: Value,
    pub names: Names,
    /// The kinds of tools and items that were left out, for the log. Never
    /// what was in them.
    pub notes: Vec<String>,
    /// Codex wants the conversation summed up.
    pub summary: bool,
}

/// The tools that the model knows by another name than the client does: that
/// name, and the client's namespace (none: empty) and name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Names(BTreeMap<String, (String, String)>);

impl Names {
    /// The name the model knows a tool of the client by.
    fn flat(&self, space: &str, name: &str) -> String {
        let known = self.0.iter().find(|(_, (s, n))| s == space && n == name);
        known.map_or_else(|| flat(space, name), |(flat, _)| flat.clone())
    }

    /// Gives a call of the model the name the client knows.
    fn give_back(&self, item: &mut Value) {
        if item["type"] != "function_call" {
            return;
        }
        let known = item["name"].as_str().and_then(|n| self.0.get(n));
        if let Some((space, name)) = known {
            item["name"] = json!(name);
            if !space.is_empty() {
                item["namespace"] = json!(space);
            }
        }
    }
}

/// The one name of a tool in a namespace. `functions` is Codex's word for
/// none.
fn flat(space: &str, name: &str) -> String {
    match space {
        "" | "functions" => name.to_owned(),
        s if s.ends_with("__") => format!("{s}{name}"),
        s => format!("{s}__{name}"),
    }
}

/// Why there is no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trouble {
    pub code: &'static str,
    pub message: String,
}

impl Trouble {
    /// Codex asks once and shows the message.
    pub const FINAL: &'static str = "invalid_prompt";
    /// Codex asks again.
    pub const PASSING: &'static str = "server_error";
    /// Codex says it in its own words, and shortens the conversation.
    pub const FULL: &'static str = "context_length_exceeded";

    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn is_passing(&self) -> bool {
        self.code == Self::PASSING
    }

    /// As the answer to a request.
    pub fn body(&self) -> Value {
        let kind = if self.is_passing() {
            "server_error"
        } else {
            "invalid_request_error"
        };
        json!({"error": {"code": self.code, "message": self.message, "type": kind}})
    }
}

fn text_at<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The texts of a message's content.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let texts: Vec<&str> = parts.iter().map(|p| text_at(p, "text")).collect();
            texts.join("\n")
        }
        _ => String::new(),
    }
}

/// A message's content as a list of parts.
fn parts_of(content: Value) -> Vec<Value> {
    match content {
        Value::Array(parts) => parts,
        Value::String(s) => vec![json!({"type": "input_text", "text": s})],
        _ => Vec::new(),
    }
}

/// What Codex says of a request besides.
fn about(body: &Map<String, Value>) -> Value {
    let about = body
        .get("client_metadata")
        .map_or("", |m| text_at(m, "x-codex-turn-metadata"));
    serde_json::from_str(about).unwrap_or_default()
}

/// A client's request as llama-server takes it.
pub fn request(mut body: Value) -> Result<Asked, Trouble> {
    let Some(b) = body.as_object_mut() else {
        return Err(Trouble::new(Trouble::FINAL, "the body is not an object"));
    };
    let about = about(b);
    // Codex's window wants a title of the conversation, beside the first
    // question and with 30 seconds for it. A model here answers one question
    // at a time: that would come first, or take the conversation's place in
    // its memory.
    if about["thread_source"] == "thread_title" {
        return Err(Trouble::new(
            Trouble::FINAL,
            "no titles from a local model: it answers one question at a time",
        ));
    }
    let mut names = Names::default();
    let mut notes = Vec::new();
    let mut first = Vec::new();
    match b.remove("instructions") {
        Some(Value::String(s)) => first.push(s),
        None | Some(Value::Null) => {}
        Some(_) => {
            return Err(Trouble::new(
                Trouble::FINAL,
                "`instructions` must be a text",
            ));
        }
    }
    let mut spaces = Vec::new();
    if let Some(Value::Array(tools)) = b.get_mut("tools")
        && !tools.is_empty()
    {
        *tools = functions(std::mem::take(tools), &mut names, &mut spaces, &mut notes);
        if tools.is_empty() {
            b.remove("tools");
            b.remove("tool_choice");
        }
    }
    if let Some(Value::Array(items)) = b.get_mut("input") {
        *items = messages(std::mem::take(items), &names, &mut first, &mut notes)?;
    }
    first.extend(spaces);
    first.retain(|t| !t.trim().is_empty());
    if !first.is_empty() {
        b.insert("instructions".into(), json!(first.join("\n\n")));
    }
    // It means the model's own, which llama-server wants to read from nothing.
    if let Some(Value::Object(r)) = b.get_mut("reasoning")
        && r.get("effort").is_some_and(Value::is_null)
    {
        r.remove("effort");
    }
    Ok(Asked {
        body,
        names,
        notes,
        summary: about["request_kind"] == "compaction",
    })
}

/// The tools as plain functions, each with a name of its own, and a line about
/// each namespace.
fn functions(
    tools: Vec<Value>,
    names: &mut Names,
    spaces: &mut Vec<String>,
    notes: &mut Vec<String>,
) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    // Each name, and how many tools have asked for it.
    let mut taken: BTreeMap<String, u32> = BTreeMap::new();
    let mut add = |mut tool: Value, space: &str, notes: &mut Vec<String>| {
        if tool["type"] != "function" {
            let kind = text_at(&tool, "type");
            notes.push(format!("tool {kind:?}"));
            return;
        }
        let name = text_at(&tool, "name").to_owned();
        if name.is_empty() {
            // The model's server says what is wrong with it.
            out.push(tool);
            return;
        }
        let wanted = flat(space, &name);
        let mut given = wanted.clone();
        while taken.contains_key(&given) {
            let n = taken.entry(wanted.clone()).or_insert(1);
            *n += 1;
            given = format!("{wanted}_{n}");
        }
        taken.insert(given.clone(), 1);
        if given != name || !space.is_empty() {
            tool["name"] = json!(given);
            names.0.insert(given, (space.to_owned(), name));
        }
        out.push(tool);
    };
    for mut tool in tools {
        if tool["type"] != "namespace" {
            add(tool, "", notes);
            continue;
        }
        let space = text_at(&tool, "name").to_owned();
        let about = text_at(&tool, "description").trim();
        let begins = flat(&space, "");
        if !about.is_empty() && !begins.is_empty() {
            spaces.push(format!("Tools whose names begin with {begins}: {about}"));
        }
        if let Value::Array(members) = tool["tools"].take() {
            for member in members {
                add(member, &space, notes);
            }
        }
    }
    out
}

/// The conversation as llama-server takes it; what was said before it goes to
/// `first`.
fn messages(
    items: Vec<Value>,
    names: &Names,
    first: &mut Vec<String>,
    notes: &mut Vec<String>,
) -> Result<Vec<Value>, Trouble> {
    let mut out: Vec<Value> = Vec::new();
    for mut item in items {
        let kind = match item.get("type").and_then(Value::as_str) {
            Some(kind) => kind.to_owned(),
            None if item.get("role").is_some() => "message".to_owned(),
            None => String::new(),
        };
        if kind != "message"
            && let Some(other) = item.as_object_mut()
        {
            // llama-server takes everything with one for a message.
            other.remove("role");
        }
        match kind.as_str() {
            "message" => match text_at(&item, "role") {
                "system" | "developer" if out.is_empty() => first.push(text_of(&item["content"])),
                "system" | "developer" => {
                    from_the_user(&mut out, note("", &text_of(&item["content"])));
                }
                "user" => from_the_user(&mut out, item),
                _ => {
                    // Optional for a client, not for llama-server.
                    item["type"] = json!("message");
                    out.push(item);
                }
            },
            "function_call" => {
                let name = names.flat(text_at(&item, "namespace"), text_at(&item, "name"));
                item["name"] = json!(name);
                if let Some(call) = item.as_object_mut() {
                    call.remove("namespace");
                }
                // The model wrote it, perhaps wrongly, and Codex told it so.
                // Many templates want an object there, and llama-server then
                // refuses the whole conversation from now on.
                let said = text_at(&item, "arguments");
                if !serde_json::from_str::<Value>(said).is_ok_and(|v| v.is_object()) {
                    let instead = if said.trim().is_empty() {
                        json!({})
                    } else {
                        json!({"not_json": said})
                    };
                    item["arguments"] = json!(instead.to_string());
                }
                out.push(item);
            }
            // Codex says so what nobody typed (a plan the user agreed to, what
            // another program added), without a call before it. To llama-server
            // that is no kind of item.
            "function_call_output" if !item["call_id"].is_string() => {
                let from = text_at(&item, "name");
                from_the_user(&mut out, note(from, &text_of(&item["output"])));
            }
            "function_call_output" => out.push(item),
            "reasoning" => {
                // llama-server reads the first part only.
                let text = text_of(&item["content"]);
                if text.trim().is_empty() {
                    notes.push("item \"reasoning\" without a text".into());
                    continue;
                }
                item["content"] = json!([{"type": "reasoning_text", "text": text}]);
                if !item["summary"].is_array() {
                    item["summary"] = json!([]);
                }
                out.push(item);
            }
            // OpenAI's own servers made or read them.
            "web_search_call"
            | "image_generation_call"
            | "compaction"
            | "compaction_summary"
            | "context_compaction"
            | "configuration_update" => notes.push(format!("item {kind:?}")),
            _ => {
                return Err(Trouble::new(
                    Trouble::FINAL,
                    format!(
                        "TermOS's local models do not know {kind:?}, which this client sent. Update \
                         TermOS, or start a new conversation."
                    ),
                ));
            }
        }
    }
    Ok(out)
}

/// What the client says after the first words of the user, and not in the
/// user's name; `from`: where it has it from, if it says so. Without its end
/// marked, the user's words after it would look like more of it.
fn note(from: &str, text: &str) -> Value {
    let from = match from {
        "" => String::new(),
        name => format!(" ({name})"),
    };
    let text = format!(
        "[A note from the program you run in, not from the user{from}:]\n{text}\n[End of the note.]"
    );
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
}

/// Adds a message of the user. Some templates want the user and the model to
/// take turns: two in a row become one.
fn from_the_user(out: &mut Vec<Value>, mut item: Value) {
    let is_user = |i: &Value| text_at(i, "role") == "user" && i.get("content").is_some();
    match out.last_mut().filter(|last| is_user(last)) {
        Some(last) => {
            let mut parts = parts_of(last["content"].take());
            parts.extend(parts_of(item["content"].take()));
            last["content"] = Value::Array(parts);
        }
        None => out.push(item),
    }
}

/// What went wrong, from the answer of the model's server.
pub fn trouble(status: u16, body: &[u8]) -> Trouble {
    let v: Value = serde_json::from_slice(body).unwrap_or_default();
    let error = v.get("error").unwrap_or(&v);
    let message = match error {
        Value::String(s) => s.clone(),
        e => text_at(e, "message").to_owned(),
    };
    let message = if message.trim().is_empty() {
        let text = String::from_utf8_lossy(body);
        let start: String = text.trim().chars().take(2000).collect();
        format!("the model's server answered {status}: {start}")
    } else {
        message
    };
    let code = match text_at(error, "type") {
        "exceed_context_size_error" => Trouble::FULL,
        "invalid_request_error" => Trouble::FINAL,
        _ if (400..500).contains(&status) => Trouble::FINAL,
        _ => Trouble::PASSING,
    };
    Trouble::new(code, message)
}

/// An answer that is not a stream, with the client's names of the tools.
pub fn whole(mut answer: Value, names: &Names) -> Value {
    if let Some(Value::Array(items)) = answer.get_mut("output") {
        for item in items {
            names.give_back(item);
        }
    }
    answer
}

/// The events of one answer, as they come from the model's server and as the
/// client gets them.
#[derive(Debug, Default)]
pub struct Events {
    names: Names,
    context: Option<u64>,
    summary: bool,
    /// The answer's id, and whether it is ours: the client had an event before
    /// the model's server said anything.
    id: Option<String>,
    ours: bool,
    begun: bool,
    ended: bool,
    /// The line that is not whole yet, and the data of the event so far.
    line: Vec<u8>,
    data: Vec<u8>,
    /// Items that are done, until it is known that the answer is: see
    /// [`Events::event`].
    held: Vec<String>,
}

fn event(kind: &str, data: &str) -> String {
    if kind.is_empty() || kind.contains(char::is_control) {
        return format!("data: {data}\n\n");
    }
    format!("event: {kind}\ndata: {data}\n\n")
}

impl Events {
    /// `context`: the most tokens the model can have in mind.
    pub fn new(names: Names, context: Option<u64>) -> Self {
        Self {
            names,
            context,
            ..Self::default()
        }
    }

    /// Whether it is to be a summary of the conversation ([`Asked::summary`]).
    pub fn of_a_summary(mut self, summary: bool) -> Self {
        self.summary = summary;
        self
    }

    /// The model, once it is known.
    pub fn set_context(&mut self, context: Option<u64>) {
        self.context = context;
    }

    /// Whether the client has got the last event.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Takes what came from the model's server; the events that are ready.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = bytes;
        while !self.ended {
            let Some(at) = rest.iter().position(|b| *b == b'\n') else {
                self.line.extend_from_slice(rest);
                break;
            };
            self.line.extend_from_slice(&rest[..at]);
            rest = &rest[at + 1..];
            let line = std::mem::take(&mut self.line);
            self.line_of(line.strip_suffix(b"\r").unwrap_or(&line), &mut out);
        }
        if !self.ended && self.line.len().max(self.data.len()) > LONGEST_LINE {
            out.push(self.failed(&Trouble::new(
                Trouble::PASSING,
                "the model's server sent more than 32 MiB in one event",
            )));
        }
        if self.ended {
            self.line = Vec::new();
            self.data = Vec::new();
        }
        out
    }

    fn line_of(&mut self, line: &[u8], out: &mut Vec<String>) {
        if let Some(data) = line.strip_prefix(b"data:") {
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            self.data
                .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
        } else if line.is_empty() && !self.data.is_empty() {
            let data = std::mem::take(&mut self.data);
            self.event(&data, out);
        }
        // A comment, or the event's name, which its data has, too.
    }

    /// One event of the model's server. Those for finished items wait for the
    /// next one of another kind: when the model ran out of context, its last
    /// item is cut off somewhere, and nobody may take half a command for a
    /// whole one.
    fn event(&mut self, data: &[u8], out: &mut Vec<String>) {
        let Ok(mut v) = serde_json::from_slice::<Value>(data) else {
            if data != b"[DONE]" {
                tracing::debug!("an event of the model's server is not JSON");
            }
            return;
        };
        let kind = text_at(&v, "type").to_owned();
        if kind == "error" || (kind.is_empty() && v.get("error").is_some()) {
            out.push(self.failed(&trouble(500, data)));
            return;
        }
        let begun = std::mem::replace(&mut self.begun, true);
        let mut changed = false;
        if let Some(id) = v.pointer_mut("/response/id") {
            match &self.id {
                Some(ours) if self.ours => {
                    *id = json!(ours);
                    changed = true;
                }
                _ => self.id = id.as_str().map(str::to_owned),
            }
        }
        match kind.as_str() {
            "response.created" if begun => return,
            "response.output_item.added" | "response.output_item.done" => {
                self.names.give_back(&mut v["item"]);
                changed = true;
            }
            "response.completed" | "response.incomplete" => {
                if let Some(context) = self.context.filter(|c| is_full(&v["response"], *c)) {
                    out.push(self.failed(&self.full(&v["response"], context)));
                    return;
                }
                v["response"] = whole(v["response"].take(), &self.names);
                changed = true;
                self.ended = true;
            }
            "response.failed" => {
                self.held.clear();
                self.ended = true;
            }
            _ => {}
        }
        // Data on several lines would need `data:` before each.
        let lines = data.iter().any(|b| matches!(b, b'\n' | b'\r'));
        let text = if changed || lines {
            event(&kind, &v.to_string())
        } else {
            event(&kind, &String::from_utf8_lossy(data))
        };
        if kind.ends_with(".done") {
            self.held.push(text);
        } else {
            out.append(&mut self.held);
            out.push(text);
        }
    }

    /// Why the answer `response` stopped, which has used up the `context`.
    fn full(&self, response: &Value, context: u64) -> Trouble {
        // Codex then leaves out the oldest message and asks for the whole
        // summary again, as often as there are messages. That helps when the
        // conversation left no room, and not when the model does not stop:
        // it would work for hours, and nobody would see why.
        let said = response["usage"]["output_tokens"].as_u64().unwrap_or(0);
        if self.summary && said >= context / 8 {
            return Trouble::new(
                Trouble::FINAL,
                format!(
                    "the model was to sum up the conversation, and filled its context of {context} \
                     tokens without coming to an end. Start a new conversation, or take another \
                     model."
                ),
            );
        }
        Trouble::new(
            Trouble::FULL,
            format!(
                "the model ran out of its context of {context} tokens in the middle of its answer"
            ),
        )
    }

    fn id(&mut self) -> &str {
        self.id.get_or_insert_with(|| {
            self.ours = true;
            new_id()
        })
    }

    /// The events that begin an answer, where the client has got none.
    fn begin(&mut self) -> String {
        if std::mem::replace(&mut self.begun, true) {
            return String::new();
        }
        let id = self.id();
        let response = json!({"id": id, "object": "response", "status": "in_progress"});
        let v = json!({"type": "response.created", "response": response});
        event("response.created", &v.to_string())
    }

    /// A sign of life, for a client that has waited for a while.
    pub fn waiting(&mut self) -> String {
        let mut out = self.begin();
        let id = self.id();
        let response = json!({"id": id, "object": "response", "status": "in_progress"});
        let v = json!({"type": "response.in_progress", "response": response});
        out.push_str(&event("response.in_progress", &v.to_string()));
        out
    }

    /// The last event of an answer that failed.
    pub fn failed(&mut self, why: &Trouble) -> String {
        self.held.clear();
        self.ended = true;
        let mut out = self.begin();
        let id = self.id();
        let v = json!({"type": "response.failed", "response": {
            "id": id, "object": "response", "status": "failed",
            "error": {"code": why.code, "message": why.message},
        }});
        out.push_str(&event("response.failed", &v.to_string()));
        out
    }

    /// The model's server has closed its answer: the last event, unless the
    /// client has it.
    pub fn end(&mut self) -> Option<String> {
        (!self.ended).then(|| {
            self.failed(&Trouble::new(
                Trouble::PASSING,
                "the model's server ended before its answer did",
            ))
        })
    }
}

/// Whether an answer has used up the model's context. llama.cpp calls it
/// complete all the same (b13171).
fn is_full(response: &Value, context: u64) -> bool {
    let usage = &response["usage"];
    let count = |key: &str| usage.get(key).and_then(Value::as_u64);
    let both = || Some(count("input_tokens")?.saturating_add(count("output_tokens")?));
    let used = count("total_tokens").or_else(both);
    used.is_some_and(|n| n.saturating_add(NEAR_THE_END) >= context)
}

fn new_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut random = [0u8; 8];
    // It only has to be another one than the last; nothing is hidden by it.
    let _ = getrandom::fill(&mut random);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("resp_{n:08x}{:016x}", u64::from_le_bytes(random))
}

#[cfg(test)]
mod tests;
