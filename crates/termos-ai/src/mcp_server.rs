// SPDX-License-Identifier: GPL-3.0-or-later
//! TermOS's own MCP server (`termos mcp serve`, D-094): Claude Code, Codex
//! CLI and any other MCP client see and use TermOS's windows.
//!
//! It speaks MCP over stdio (JSON-RPC, one message per line) and reaches
//! TermOS through its control socket, as the pane the agent runs in
//! (`$TERMOS`, `$TERMOS_PANE`). Whether the user is asked before a call is up
//! to the agent's CLI, which goes by its own rules and by what each tool says
//! of itself. On top of that, `[agents.termos-mcp]` denies tools and commands,
//! and every call is written to a tamper-evident audit log (arguments
//! redacted) and to the command center's history (tool names and
//! decisions only).
//!
//! Calls go side by side: several chats of one agent can share a connection.
//! A thread reads the lines. Quick tools run one after another, in the order
//! they came; each call that waits ([`waits`]) goes on beside them with a
//! connection of its own to TermOS, until its end, its limit, or until the
//! client takes it back.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufRead, Read as _, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use futures_util::future::AbortHandle;
use futures_util::stream::FuturesUnordered;
use serde_json::{Value, json};
use termos_core::config::agents::{AgentsConfig, TermosMcpConfig};
use termos_core::journal::{self, Journal};
use termos_core::runs::{LineMask, RunLogs};
use tokio::sync::mpsc;

use crate::audit::{self, AuditLog, Event};
use crate::redact::Redactor;

mod helpers;
mod protocol;
mod tasks;
mod waits;

use protocol::{
    Asked, Fault, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, SUBSCRIPTION,
};
pub use protocol::{PROTOCOL_VERSIONS, STATELESS_VERSIONS};
use tasks::Tasks;
use waits::{News, Terms, Waited};

/// The most a tool's text argument may hold.
const MAX_TEXT: usize = 64 * 1024;
/// The most lines `read_pane` returns.
const MAX_LINES: usize = 2000;
/// So many more are looked at when a pane is read: a private key is known by
/// its header, which can be above what is shown.
const ABOVE: usize = 200;

/// How long TermOS may take for what it does at once.
const QUICK: Duration = Duration::from_secs(10);
/// The most calls that wait at the same time.
const MOST_WAITS: usize = 16;
/// The most calls that are read before their turn.
const MOST_QUEUED: usize = 64;
/// The longest message: more than any tool takes.
const LONGEST: usize = 1024 * 1024;
/// A call that takes longer becomes a task where the client knows them. What
/// ends sooner is answered at once: to come back for it would take longer.
const HAND_OVER: Duration = Duration::from_secs(5);

/// A pane's last command (from `pane.read`) as text for the agent.
fn last_command_text(last: Option<&Value>) -> String {
    let Some(b) = last.filter(|v| !v.is_null()) else {
        return "(no command found: the pane's shell does not mark its commands)".into();
    };
    let mut out = format!(
        "$ {}\n",
        b.get("command").and_then(Value::as_str).unwrap_or_default()
    );
    for l in b
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        out.push_str(l);
        out.push('\n');
    }
    out.push_str(&match (
        b.get("state").and_then(Value::as_str),
        b.get("exit").and_then(Value::as_i64),
    ) {
        (Some("running"), _) => "(still running)".to_owned(),
        (_, Some(code)) => format!("(exit status {code})"),
        _ => "(exit status unknown)".to_owned(),
    });
    out
}

/// What TermOS will answer.
pub type Answer<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + 'a>>;

/// The TermOS server, through its control API.
pub trait Control {
    /// Asks for something that takes `limit` at most. Dropping the answer
    /// takes the question back.
    fn call<'a>(&'a self, method: &'a str, params: Value, limit: Duration) -> Answer<'a>;
}

/// The control socket of a running TermOS. Each call has a connection of its
/// own, so none waits for another.
pub struct Socket {
    path: PathBuf,
}

impl Socket {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Control for Socket {
    fn call<'a>(&'a self, method: &'a str, params: Value, limit: Duration) -> Answer<'a> {
        use termos_core::transport::{ConnectError, control_call};
        Box::pin(async move {
            let call = control_call(&self.path, method, Some(params));
            match tokio::time::timeout(limit, call).await {
                Ok(Ok(v)) => Ok(v),
                Ok(Err(ConnectError::Rpc(e))) => Err(e.message),
                Ok(Err(e)) => Err(format!(
                    "cannot reach TermOS ({e}); is it running? Start it with `termos`"
                )),
                Err(_) => Err(format!(
                    "TermOS did not answer within {} seconds",
                    limit.as_secs()
                )),
            }
        })
    }
}

/// Where the agent runs.
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// Its pane (`$TERMOS_PANE`).
    pub pane: Option<u64>,
    /// Its session (`$<id>` from `$TERMOS`).
    pub session: Option<String>,
    /// Its folder: relative paths are read from here.
    pub cwd: PathBuf,
}

/// What every call has at hand.
struct Desk {
    control: Box<dyn Control>,
    context: Context,
    redactor: Redactor,
    /// The outputs of runs (`read_output`).
    logs: Option<RunLogs>,
}

/// Who a request came from, and how its answer goes back.
#[derive(Clone)]
struct To {
    id: Value,
    /// It is of a version without an opening ([`protocol`]).
    stateless: bool,
    /// It came in a batch, and is answered in one.
    batch: Option<u64>,
}

/// The requests of one line, which older versions of MCP allowed.
struct Batch {
    /// So many are not answered yet.
    left: usize,
    replies: Vec<Value>,
}

/// A call of a tool that has not ended.
struct Call {
    to: To,
    tool: &'static str,
    /// The request's id, and the arguments without secrets: for the log.
    id: String,
    args: Value,
    /// Ends a wait, not what it waits for.
    stop: Option<AbortHandle>,
    /// Its client fetches the result with this.
    task: Option<String>,
    /// Nobody wants the answer any more.
    dropped: bool,
    /// The window of a command that this call started.
    pane: Option<u64>,
}

/// How a call ended.
enum End {
    Quick(Result<String, String>),
    Waited(Waited),
}

/// A call, by its number.
type Work = Pin<Box<dyn Future<Output = (u64, End)>>>;

/// One MCP connection.
pub struct Server {
    desk: Rc<Desk>,
    rules: TermosMcpConfig,
    /// Claude Code asks before every call that can start a program.
    ask_each_run: bool,
    audit: Option<AuditLog>,
    /// The log cannot be written, as in the sandbox: what an agent does here
    /// would leave no trace, so it may only read (D-137).
    unrecorded: bool,
    journal: Option<Arc<Journal>>,
    id: String,
    /// The first client's name (`claude-code`, …), once it said hello.
    client: Option<String>,
    calls: BTreeMap<u64, Call>,
    /// The number of the last call or batch.
    last: u64,
    /// Quick calls whose turn has not come.
    queue: VecDeque<(u64, Work)>,
    /// One of them is running.
    busy: bool,
    work: FuturesUnordered<Work>,
    /// What calls say before they end.
    say: mpsc::UnboundedSender<(u64, News)>,
    news: mpsc::UnboundedReceiver<(u64, News)>,
    tasks: Tasks,
    hand_over: Duration,
    batches: BTreeMap<u64, Batch>,
    /// Messages that are not written yet.
    out: Vec<Value>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("id", &self.id)
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl Server {
    /// A server for one connection; `state_dir` holds its audit log.
    pub fn new(
        control: Box<dyn Control>,
        context: Context,
        config: &AgentsConfig,
        state_dir: Option<&Path>,
        journal: Option<Arc<Journal>>,
    ) -> Self {
        let id = format!("mcp-{}", crate::history::new_id());
        let mut unrecorded = false;
        let audit = state_dir.and_then(|d| match AuditLog::open(&audit::dir(d), &id) {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!("cannot open the audit log: {e}");
                unrecorded = true;
                None
            }
        });
        let (say, news) = mpsc::unbounded_channel();
        Self {
            desk: Rc::new(Desk {
                control,
                context,
                redactor: Redactor::new(),
                logs: state_dir.map(RunLogs::new),
            }),
            rules: config.termos_mcp.clone(),
            ask_each_run: config.ask_each_run,
            audit,
            unrecorded,
            journal,
            id,
            client: None,
            calls: BTreeMap::new(),
            last: 0,
            queue: VecDeque::new(),
            busy: false,
            work: FuturesUnordered::new(),
            say,
            news,
            tasks: Tasks::default(),
            hand_over: HAND_OVER,
            batches: BTreeMap::new(),
            out: Vec::new(),
        }
    }

    /// This connection's audit log and history id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Serves until the client closes `input`. What is quick is still done
    /// and answered then; who waited waits no more.
    pub fn serve(
        &mut self,
        mut input: impl BufRead + Send + 'static,
        output: &mut dyn Write,
    ) -> io::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (tx, mut lines) = mpsc::channel(MOST_QUEUED);
        std::thread::Builder::new()
            .name("mcp-read".into())
            .spawn(move || {
                while let Some(line) = next_line(&mut input).transpose() {
                    let failed = line.is_err();
                    if tx.blocking_send(line).is_err() || failed {
                        break;
                    }
                }
            })?;
        let served = rt.block_on(self.exchange(&mut lines, output));
        self.work.clear();
        self.end();
        served
    }

    async fn exchange(
        &mut self,
        lines: &mut mpsc::Receiver<io::Result<Vec<u8>>>,
        output: &mut dyn Write,
    ) -> io::Result<()> {
        let mut open = true;
        while open || self.busy {
            if let Some(line) = self.next(lines, open).await {
                match line.transpose()? {
                    Some(line) => self.take(&line),
                    None => open = false,
                }
            }
            for message in self.out.drain(..) {
                writeln!(output, "{message}")?;
                output.flush()?;
            }
        }
        Ok(())
    }

    /// The next thing that happens: a line, which it gives back (or that
    /// there are no more), or what a call says.
    async fn next(
        &mut self,
        lines: &mut mpsc::Receiver<io::Result<Vec<u8>>>,
        open: bool,
    ) -> Option<Option<io::Result<Vec<u8>>>> {
        tokio::select! {
            // A call's news come before its end.
            biased;
            Some((key, news)) = self.news.recv() => self.hear(key, news),
            Some((key, end)) = self.work.next(), if !self.work.is_empty() => {
                self.ended(key, end);
            }
            line = lines.recv(), if open && self.queue.len() < MOST_QUEUED => return Some(line),
        }
        None
    }

    /// One line from the client.
    fn take(&mut self, line: &[u8]) {
        if line.trim_ascii().is_empty() {
            return;
        }
        match serde_json::from_slice(line) {
            Err(e) => {
                let fault = Fault::new(PARSE_ERROR, e.to_string());
                self.out
                    .push(protocol::response(&Value::Null, false, Err(fault)));
            }
            Ok(Value::Array(messages)) => {
                self.last += 1;
                let batch = self.last;
                // One more than there are, until all have been looked at.
                let begun = Batch {
                    left: 1,
                    replies: Vec::new(),
                };
                self.batches.insert(batch, begun);
                for m in messages {
                    self.message(&m, Some(batch));
                }
                self.settle(batch, None);
            }
            Ok(m) => self.message(&m, None),
        }
    }

    fn message(&mut self, msg: &Value, batch: Option<u64>) {
        let mut to = msg.get("id").map(|id| To {
            id: id.clone(),
            stateless: false,
            batch,
        });
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            // A reply to a request (this server sends none), or junk.
            let is_reply = msg.get("result").is_some() || msg.get("error").is_some();
            if let Some(to) = to.filter(|_| !is_reply) {
                self.expect(&to);
                self.answer(&to, Err(Fault::new(INVALID_REQUEST, "no method")));
            }
            return;
        };
        let params = msg.get("params").unwrap_or(&Value::Null);
        let Some(to) = &mut to else {
            // Notifications need no reply.
            if method == "notifications/cancelled"
                && let Some(id) = params.get("requestId")
            {
                self.take_back(id);
            }
            return;
        };
        self.expect(to);
        let result = match Asked::of(method, params) {
            Err(fault) => Some(Err(fault)),
            Ok(asked) if asked.stateless && batch.is_some() => Some(Err(Fault::new(
                INVALID_REQUEST,
                "this version of MCP has no batches",
            ))),
            Ok(asked) => {
                to.stateless = asked.stateless;
                self.request(method, params, to, &asked)
            }
        };
        if let Some(result) = result {
            self.answer(to, result);
        }
    }

    /// What a request is answered with; `None`: later, or never.
    fn request(
        &mut self,
        method: &str,
        params: &Value,
        to: &To,
        asked: &Asked,
    ) -> Option<Result<Value, Fault>> {
        if asked.stateless {
            self.begin(asked.client.as_deref().unwrap_or("unknown"));
        }
        Some(match (method, asked.stateless) {
            ("initialize", false) => {
                let client = params.pointer("/clientInfo/name").and_then(Value::as_str);
                self.begin(client.unwrap_or("unknown"));
                Ok(protocol::initialized(params, INSTRUCTIONS))
            }
            ("ping", false) => Ok(json!({})),
            ("server/discover", true) => Ok(protocol::discovered(INSTRUCTIONS)),
            ("tools/list", stateless) => Ok(protocol::listed(&self.tool_list(), stateless)),
            ("tools/call", _) => return self.call_tool(params, to, asked),
            ("tasks/get" | "tasks/update" | "tasks/cancel", true) => {
                self.task(method, params, asked)
            }
            ("subscriptions/listen", true) => return self.listen(params, to, asked).map(Err),
            (other, _) => Err(Fault::new(METHOD_NOT_FOUND, format!("no method `{other}`"))),
        })
    }

    /// What the client does with a call that became a task.
    fn task(&mut self, method: &str, params: &Value, asked: &Asked) -> Result<Value, Fault> {
        if !asked.tasks {
            return Err(Fault::needs_tasks());
        }
        let id = params.get("taskId").and_then(Value::as_str).unwrap_or("");
        let task = self.tasks.get(id, Instant::now()).ok_or_else(|| {
            Fault::new(
                INVALID_PARAMS,
                "there is no such task: its result may have been kept long enough",
            )
        })?;
        match method {
            "tasks/get" => return Ok(task),
            "tasks/cancel" => {
                self.tasks.cancel(id);
                let of_it = |c: &&mut Call| c.task.as_deref() == Some(id);
                if let Some(call) = self.calls.values_mut().find(of_it) {
                    call.take_back();
                }
            }
            // These tasks ask the client for nothing, so whatever an update
            // brings is for no question.
            _ => {}
        }
        Ok(json!({}))
    }

    /// A stream of changes, of which there are none here: the tools stay as
    /// they are, and who has a task asks for it.
    fn listen(&mut self, params: &Value, to: &To, asked: &Asked) -> Option<Fault> {
        let wants_tasks = params.pointer("/notifications/taskIds").is_some();
        if wants_tasks && !asked.tasks {
            return Some(Fault::needs_tasks());
        }
        self.out.push(json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": { "_meta": { SUBSCRIPTION: to.id }, "notifications": {} },
        }));
        None
    }

    /// `to` is owed an answer.
    fn expect(&mut self, to: &To) {
        if let Some(b) = to.batch.and_then(|b| self.batches.get_mut(&b)) {
            b.left += 1;
        }
    }

    fn answer(&mut self, to: &To, result: Result<Value, Fault>) {
        let reply = protocol::response(&to.id, to.stateless, result);
        match to.batch {
            None => self.out.push(reply),
            Some(batch) => self.settle(batch, Some(reply)),
        }
    }

    /// One request of a batch is done with. The last one sends all replies.
    fn settle(&mut self, batch: u64, reply: Option<Value>) {
        let Some(b) = self.batches.get_mut(&batch) else {
            return;
        };
        b.left -= 1;
        b.replies.extend(reply);
        if b.left == 0
            && let Some(b) = self.batches.remove(&batch)
            && !b.replies.is_empty()
        {
            self.out.push(Value::Array(b.replies));
        }
    }

    /// The client does not want the answer to this request any more. Another
    /// request goes on, and so does a command in a window.
    fn take_back(&mut self, id: &Value) {
        let of_it = |c: &&mut Call| c.to.id == *id && c.task.is_none() && !c.dropped;
        let Some(call) = self.calls.values_mut().find(of_it) else {
            return;
        };
        call.take_back();
        if let Some(batch) = call.to.batch {
            self.settle(batch, None);
        }
    }

    fn begin(&mut self, client: &str) {
        if self.client.is_some() {
            return;
        }
        let client = client_name(client);
        self.audit(Event::Session {
            profile: "termos-mcp".into(),
            provider: client.clone(),
            model: String::new(),
            workspace: self.desk.context.cwd.display().to_string(),
            sandbox: "the agent's own".into(),
        });
        if let Some(j) = &self.journal {
            j.record(journal::Event::Session {
                session: self.id.clone(),
                profile: "termos-mcp".into(),
                provider: client.clone(),
                model: String::new(),
                state: "started".into(),
            });
        }
        self.client = Some(client);
    }

    fn end(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        for call in std::mem::take(&mut self.calls).into_values() {
            let left = call.left("the connection ended");
            self.audit(left);
        }
        self.audit(Event::Note {
            text: "the connection ended".into(),
        });
        if let Some(j) = &self.journal {
            j.record(journal::Event::Session {
                session: self.id.clone(),
                profile: "termos-mcp".into(),
                provider: client,
                model: String::new(),
                state: "ended".into(),
            });
        }
    }

    fn audit(&mut self, event: Event) {
        if let (Some(j), Event::Tool { tool, decision, .. }) = (&self.journal, &event) {
            j.record(journal::Event::Tool {
                session: self.id.clone(),
                tool: tool.clone(),
                decision: decision.clone(),
            });
        }
        if let Some(a) = &mut self.audit
            && let Err(e) = a.append(event)
        {
            tracing::warn!("cannot write the audit log: {e}");
            self.audit = None;
            self.unrecorded = true;
        }
    }

    /// The tools agents may use (the denied ones are left out).
    fn tool_list(&self) -> Vec<Value> {
        TOOLS
            .iter()
            .filter(|t| self.rules.denied_by(t.name).is_none())
            .map(|t| {
                let mut tool = json!({
                    "name": t.name,
                    "title": t.title,
                    "description": t.description,
                    "inputSchema": (t.schema)(),
                    "annotations": {
                        "title": t.title,
                        "readOnlyHint": t.read_only,
                        "destructiveHint": t.destructive,
                        "idempotentHint": t.read_only,
                        "openWorldHint": t.runs_programs,
                    },
                });
                if self.ask_each_run && t.runs_programs {
                    // Claude Code asks each time then, whatever was allowed
                    // before; the others do not know it.
                    tool["_meta"] = json!({ "anthropic/requiresUserInteraction": true });
                }
                tool
            })
            .collect()
    }

    /// Checks a call and starts it. What it is answered with now, or `None`.
    fn call_tool(
        &mut self,
        params: &Value,
        to: &To,
        asked: &Asked,
    ) -> Option<Result<Value, Fault>> {
        let fault = |why: String| Some(Err(Fault::new(INVALID_PARAMS, why)));
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return fault("`name` is required".into());
        };
        let Some(tool) = TOOLS.iter().find(|t| t.name == name) else {
            return fault(format!("no tool `{name}`"));
        };
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if self.client.is_none() {
            self.begin("unknown");
        }
        let call_id = match &to.id {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let call = Call {
            to: to.clone(),
            tool: tool.name,
            id: call_id,
            args: self.desk.redactor.value(&args),
            stop: None,
            task: None,
            dropped: false,
            pane: None,
        };
        let refused = |why: &str| Some(Ok(tool_result(why, true)));
        if let Some(rule) = self.rules.denied_by(name) {
            let also = if rule == name {
                String::new()
            } else {
                format!(", as they deny `{rule}`")
            };
            let why =
                format!("TermOS's settings do not allow `{name}` ([agents.termos-mcp] deny){also}");
            self.audit(call.event("denied", "[agents.termos-mcp] deny", None));
            return refused(&why);
        }
        if self.unrecorded && !tool.read_only {
            return refused(
                "TermOS cannot write its audit log here (an agent in the sandbox cannot), so only the tools that read work.",
            );
        }
        if name == "run_command" {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            if !self.rules.command_allowed(command) {
                let why = format!(
                    "TermOS's settings do not allow the command `{}` ([agents.termos-mcp] deny-commands)",
                    command.split_whitespace().next().unwrap_or("")
                );
                self.audit(call.event("denied", "[agents.termos-mcp] deny-commands", None));
                return refused(&why);
            }
        }
        self.last += 1;
        let key = self.last;
        if tool.waits() {
            let terms = match Terms::of(&args, asked.tasks.then_some(self.hand_over)) {
                Ok(terms) => terms,
                Err(why) => {
                    self.audit(call.event("denied", why, None));
                    return refused(why);
                }
            };
            let waiting = self.calls.values().filter(|c| c.stop.is_some()).count();
            if waiting >= MOST_WAITS && !terms.limit.is_zero() {
                self.audit(call.event("denied", "too many calls wait already", None));
                return refused(&format!(
                    "{MOST_WAITS} calls wait already: only one with wait_seconds 0 can be made now"
                ));
            }
            // Before it starts: if the agent's end cuts it off, this is there.
            self.audit(call.event("allowed", ALLOWED, None));
            if self.unrecorded && !tool.read_only {
                return refused("TermOS cannot write its audit log, so this was not started");
            }
            self.start_wait(key, call, args, terms);
        } else {
            let desk = Rc::clone(&self.desk);
            let name = asked.client.as_deref().map(client_name);
            let who = title_of(name.as_deref().or(self.client.as_deref()));
            let tool = tool.name;
            self.calls.insert(key, call);
            let work = async move { (key, End::Quick(desk.run(tool, &args, &who).await)) };
            self.queue.push_back((key, Box::pin(work)));
            self.start_quick();
        }
        None
    }

    /// The next quick call, if none is running.
    fn start_quick(&mut self) {
        while !self.busy
            && let Some((key, work)) = self.queue.pop_front()
        {
            // One that was taken back before its turn does nothing.
            if self.calls.get(&key).is_some_and(|c| c.dropped) {
                self.calls.remove(&key);
            } else {
                self.busy = true;
                self.work.push(work);
            }
        }
    }

    fn start_wait(&mut self, key: u64, mut call: Call, args: Value, terms: Terms) {
        let (stop, stopped) = AbortHandle::new_pair();
        call.stop = Some(stop);
        let tool = call.tool;
        self.calls.insert(key, call);
        let desk = Rc::clone(&self.desk);
        let news = self.say.clone();
        self.work.push(Box::pin(async move {
            let say = |n| {
                let _ = news.send((key, n));
            };
            let end = match tool {
                "run_in_pane" => waits::run_in_pane(&desk, &args, &terms, stopped, &say).await,
                "delegate_task" => {
                    helpers::delegate_task(&desk, &args, &terms, stopped, &say).await
                }
                "wait_for_task" => {
                    helpers::wait_for_task(&desk, &args, &terms, stopped, &say).await
                }
                _ => waits::wait_for_pane(&desk, &args, &terms, stopped, &say).await,
            };
            (key, End::Waited(end))
        }));
    }

    fn hear(&mut self, key: u64, news: News) {
        let Some(call) = self.calls.get_mut(&key) else {
            return;
        };
        match news {
            News::Runs { pane, run } => {
                call.pane = Some(pane);
                let run = run.map(|r| format!(", run {r}")).unwrap_or_default();
                let text = format!("{}: started in pane {pane}{run}", call.name());
                self.audit(Event::Note { text });
            }
            News::Longer { says, limit } => {
                // Without a random id it is answered at its end, as for
                // clients that know no tasks.
                if !call.dropped
                    && let Some((id, task)) = self.tasks.begin(says, limit, Instant::now())
                {
                    call.task = Some(id);
                    let to = call.to.clone();
                    self.answer(&to, Ok(task));
                }
            }
        }
    }

    /// A call has ended: the log and the client hear how.
    fn ended(&mut self, key: u64, end: End) {
        let quick = matches!(end, End::Quick(_));
        if quick {
            self.busy = false;
            self.start_quick();
        }
        let Some(call) = self.calls.remove(&key) else {
            return;
        };
        let result = match end {
            End::Quick(result) => {
                let first = result.as_ref().map(|t| t.lines().next().unwrap_or(""));
                let first = first.unwrap_or_else(|e| e);
                let summary: String = self.desk.redactor.text(first).chars().take(120).collect();
                let said = Some((summary, result.is_ok()));
                self.audit(call.event("allowed", ALLOWED, said));
                result
            }
            End::Waited(Waited::Dropped) => {
                let left = call.left("cancelled");
                self.audit(left);
                return;
            }
            End::Waited(Waited::Told(result)) => {
                let how = match &result {
                    Ok(report) => report.summary(),
                    Err(e) => format!("failed: {}", self.desk.redactor.text(e)),
                };
                let text = format!("{}: {how}", call.name());
                self.audit(Event::Note { text });
                result.map(|report| report.text())
            }
        };
        if call.dropped {
            return;
        }
        let result = match &result {
            Ok(text) => tool_result(text, false),
            Err(e) => tool_result(e, true),
        };
        match &call.task {
            Some(id) => {
                let mut result = result;
                result["resultType"] = Value::from("complete");
                self.tasks.complete(id, result);
            }
            None => self.answer(&call.to, Ok(result)),
        }
    }
}

/// The next line, or its start when it is too long: that is no message, and
/// is answered as such. `None`: there are no more.
fn next_line(input: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    input.take(LONGEST as u64).read_until(b'\n', &mut line)?;
    if line.len() == LONGEST && !line.ends_with(b"\n") {
        input.skip_until(b'\n')?;
    }
    Ok(Some(line).filter(|l| !l.is_empty()))
}

/// Whether the CLI asked the user first is not known here.
const ALLOWED: &str = "TermOS's settings allow it";

impl Call {
    /// Its client does not want the answer.
    fn take_back(&mut self) {
        self.dropped = true;
        if let Some(stop) = &self.stop {
            stop.abort();
        }
    }

    fn event(&self, decision: &str, reason: &str, said: Option<(String, bool)>) -> Event {
        let (result, ok) = said.unzip();
        Event::Tool {
            id: self.id.clone(),
            tool: self.tool.to_owned(),
            args: self.args.clone(),
            decision: decision.to_owned(),
            reason: reason.to_owned(),
            result,
            ok,
        }
    }

    /// For what the log says of it later.
    fn name(&self) -> String {
        format!("{} (call {})", self.tool, self.id)
    }

    /// Nobody waits for it any more, for this reason.
    fn left(&self, why: &str) -> Event {
        let goes_on = match self.pane {
            Some(pane) => format!("; the command goes on in pane {pane}"),
            None => String::new(),
        };
        Event::Note {
            text: format!("{}: {why}{goes_on}", self.name()),
        }
    }
}

fn text_arg(args: &Value, key: &str) -> Result<String, String> {
    let t = args
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{key}` is required"))?;
    if t.len() > MAX_TEXT {
        return Err(format!("`{key}` is longer than {MAX_TEXT} bytes"));
    }
    Ok(t.to_owned())
}

fn pane_arg(args: &Value) -> Result<u64, String> {
    args.get("pane")
        .and_then(Value::as_u64)
        .ok_or_else(|| "`pane` (a pane id from list_panes) is required".to_owned())
}

impl Desk {
    fn with_session(&self, mut params: Value) -> Value {
        if let (Some(s), Value::Object(m)) = (&self.context.session, &mut params) {
            m.insert("session".into(), Value::from(s.clone()));
        }
        params
    }

    async fn ask(&self, method: &str, params: Value) -> Result<Value, String> {
        self.control.call(method, params, QUICK).await
    }

    /// The folder a call names, or the agent's.
    fn folder(&self, args: &Value) -> PathBuf {
        let cwd = &self.context.cwd;
        args.get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| cwd.clone(), |c| cwd.join(c))
    }

    /// Runs a TermOS command as the agent's pane.
    async fn command(&self, command: &str) -> Result<Value, String> {
        match self.context.pane {
            Some(pane) => {
                let params = json!({ "command": command, "pane": pane });
                self.ask("pane.command", params).await
            }
            None => {
                let params = self.with_session(json!({ "command": command }));
                self.ask("command.run", params).await
            }
        }
    }

    /// The last lines a pane shows. Keys it happens to show do not leave the
    /// machine.
    async fn last_lines(&self, pane: u64, lines: usize) -> Result<String, String> {
        let params = json!({ "pane": pane, "lines": lines + ABOVE });
        let got = self.ask("pane.read", params).await?;
        let mut masked = Vec::new();
        let mut mask = LineMask::new(self.redactor.clone());
        let shown = got.get("lines").and_then(Value::as_array);
        for l in shown.into_iter().flatten().filter_map(Value::as_str) {
            mask.line(l, &mut |l, _| masked.push(l));
        }
        mask.finish(&mut |l, _| masked.push(l));
        // Some secrets go over the end of a line.
        let text = self.redactor.text(&masked.join("\n"));
        let skip = text.lines().count().saturating_sub(lines);
        Ok(text.lines().skip(skip).collect::<Vec<_>>().join("\n"))
    }

    async fn run(&self, name: &str, args: &Value, who: &str) -> Result<String, String> {
        match name {
            "list_panes" => {
                let mut panes = self.ask("pane.list", json!({})).await?;
                if let (Some(own), Some(list)) = (self.context.pane, panes.as_array_mut()) {
                    for p in list {
                        if p.get("id").and_then(Value::as_u64) == Some(own)
                            && let Value::Object(m) = p
                        {
                            m.insert("this".into(), Value::Bool(true));
                        }
                    }
                }
                serde_json::to_string_pretty(&panes).map_err(|e| e.to_string())
            }
            "read_pane" => {
                let pane = pane_arg(args)?;
                let lines = args.get("lines").and_then(Value::as_u64).unwrap_or(100);
                let lines = usize::try_from(lines)
                    .unwrap_or(MAX_LINES)
                    .clamp(1, MAX_LINES);
                let command = args.get("last_command").and_then(Value::as_bool);
                if command == Some(true) {
                    let params = json!({
                        "pane": pane,
                        "lines": lines,
                        "command": true,
                        // An agent reading its own pane: its newest
                        // command is still running.
                        "finished": Some(pane) == self.context.pane,
                    });
                    let got = self.ask("pane.read", params).await?;
                    let text = last_command_text(got.get("last_command"));
                    return Ok(self.redactor.text(&text));
                }
                let text = self.last_lines(pane, lines).await?;
                Ok(if text.is_empty() {
                    format!("(pane {pane} shows no text)")
                } else {
                    text
                })
            }
            "read_output" => {
                let (id, query) = crate::tools::output_query(args)?;
                self.logs
                    .as_ref()
                    .ok_or("no outputs are kept here")?
                    .read(&id, &query)
            }
            "send_to_pane" => {
                let pane = pane_arg(args)?;
                if Some(pane) == self.context.pane {
                    return Err("that is your own pane".into());
                }
                let mut text = text_arg(args, "text")?;
                let enter = args.get("enter").and_then(Value::as_bool) == Some(true);
                if enter {
                    text.push('\r');
                }
                let params = json!({ "pane": pane, "text": text });
                let got = self.ask("pane.send-text", params).await?;
                let typed = format!("typed {} characters into pane {pane}", text.chars().count());
                let is_break = |c| matches!(c, '\r' | '\n');
                // A shell takes each line as a command of its own.
                let which = if text.trim_end_matches(is_break).contains(is_break) {
                    "the first of these commands: type one line at a time, or join them with &&"
                } else {
                    "this command"
                };
                Ok(match got.get("block").and_then(Value::as_u64) {
                    Some(block) if text.ends_with(is_break) => format!(
                        "{typed}; wait_for_pane with pane {pane} and block {block} waits for the end of {which}"
                    ),
                    _ => typed,
                })
            }
            "open_pane" => {
                let argv: Vec<String> = args
                    .get("command")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if argv.is_empty() {
                    return Err("`command` (the program and its arguments) is required".into());
                }
                let place = args.get("place").and_then(Value::as_str).unwrap_or("auto");
                let mut params = json!({
                    "argv": argv,
                    "where": place,
                    "cwd": self.folder(args),
                    // What the user types meanwhile is not for this program.
                    "focus": false,
                });
                if let Some(own) = self.context.pane {
                    params["pane"] = Value::from(own);
                }
                let got = self.ask("pane.open", self.with_session(params)).await?;
                let id = got.get("pane").and_then(Value::as_u64).unwrap_or_default();
                let line = self.redactor.command(&argv.join(" "));
                Ok(format!("opened pane {id} running {line}"))
            }
            "open_file" => {
                let path = self.context.cwd.join(text_arg(args, "path")?);
                if !path.exists() {
                    return Err(format!("{} does not exist", path.display()));
                }
                self.command(&format!("file.open {}", path.display()))
                    .await?;
                Ok(format!("opened {}", path.display()))
            }
            "run_command" => {
                let command = text_arg(args, "command")?;
                self.command(&command).await?;
                Ok(format!("ran `{command}`"))
            }
            "notify" => {
                let text: String = text_arg(args, "text")?.chars().take(500).collect();
                let level = args.get("level").and_then(Value::as_str).unwrap_or("info");
                let params = json!({ "text": format!("{who}: {text}"), "level": level });
                self.ask("notify.send", self.with_session(params)).await?;
                Ok("posted".into())
            }
            "copy_to_clipboard" => {
                let text = text_arg(args, "text")?;
                let params = self.with_session(json!({ "text": text }));
                self.ask("clipboard.copy", params).await?;
                Ok(format!("copied {} characters", text.chars().count()))
            }
            other => Err(format!("no tool `{other}`")),
        }
    }
}

/// A client's name as it is shown and written down.
fn client_name(said: &str) -> String {
    let name: String = said
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
        .take(40)
        .collect();
    if name.is_empty() {
        "unknown".into()
    } else {
        name
    }
}

fn title_of(client: Option<&str>) -> String {
    let c = client.unwrap_or("an agent");
    if c.contains("claude") {
        "Claude Code".into()
    } else if c.contains("codex") {
        "Codex".into()
    } else {
        c.to_owned()
    }
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

const INSTRUCTIONS: &str = "You run inside TermOS, a terminal desktop. These tools see and use \
its windows (panes): list them, read a pane's text, type into one, run a command in one and wait \
for its end, wait for a text or another agent, open programs and files, \
run TermOS commands, post notifications and copy to its clipboard. Your own pane is marked \
`\"this\": true` in list_panes. TermOS also installs skills with the details. Read `termos` to \
start dev servers, watchers and REPLs in windows the user sees, show files, or use the desktop \
from a shell with `tos`. Read `termos-dev` to install a language or its language server, make a \
project, or build, run and test one with `termos task`. Read `termos-agents` to ask TermOS's own \
agent or a local model, or to see the user's AI accounts and limits.";

struct Tool {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    read_only: bool,
    destructive: bool,
    /// It can start any program, outside the sandbox the CLI has for its own
    /// commands. Codex asks before a call only when a tool says that it is
    /// destructive or reaches further than TermOS.
    runs_programs: bool,
    schema: fn() -> Value,
}

impl Tool {
    /// It goes on beside the others ([`waits`]).
    fn waits(&self) -> bool {
        matches!(
            self.name,
            "run_in_pane" | "wait_for_pane" | "delegate_task" | "wait_for_task"
        )
    }
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "list_panes",
        title: "List TermOS windows",
        description: "Every TermOS pane (window): id, session, workspace, title, program kind, \
                      folder, size, whether it floats or has focus, how an agent there stands, \
                      and how its program ended if the pane has stayed. Yours has \"this\": true.",
        read_only: true,
        destructive: false,
        runs_programs: false,
        schema: || json!({ "type": "object", "properties": {} }),
    },
    Tool {
        name: "read_pane",
        title: "Read a TermOS window",
        description: "The last lines of a terminal pane's text (its scrollback and screen), \
                      e.g. a build's or server's output. With last_command, only the last \
                      command run in its shell: the command line, its output and exit status. \
                      Keys and passwords it shows are masked.",
        read_only: true,
        destructive: false,
        runs_programs: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "pane": { "type": "integer", "description": "The pane's id (list_panes)" },
                    "lines": { "type": "integer", "minimum": 1, "maximum": MAX_LINES, "description": "How many lines, from the end (default 100)" },
                    "last_command": { "type": "boolean", "description": "Only the last command: its line, output and exit status (shells in TermOS mark their commands)" },
                },
                "required": ["pane"],
            })
        },
    },
    Tool {
        name: "read_output",
        title: "Read the output of a run",
        description: crate::tools::READ_OUTPUT,
        read_only: true,
        destructive: false,
        runs_programs: false,
        schema: crate::tools::read_output_schema,
    },
    Tool {
        name: "send_to_pane",
        title: "Type into a TermOS window",
        description: "Types text into another terminal pane, as if pasted; with enter, presses \
                      Enter after it (runs a command in a shell).",
        read_only: false,
        destructive: true,
        runs_programs: true,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "pane": { "type": "integer", "description": "The pane's id (list_panes)" },
                    "text": { "type": "string" },
                    "enter": { "type": "boolean", "description": "Press Enter after the text" },
                },
                "required": ["pane", "text"],
            })
        },
    },
    Tool {
        name: "open_pane",
        title: "Open a TermOS window",
        description: "Runs a program in a new pane beside yours (a dev server, a watcher, a \
                      REPL), so the user sees it and you can read it with read_pane. The pane \
                      closes when the program ends: for a command that ends, use run_in_pane. It \
                      runs outside your sandbox, with the user's rights.",
        read_only: false,
        destructive: true,
        runs_programs: true,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "The program and its arguments" },
                    "cwd": { "type": "string", "description": "Its folder (default: yours)" },
                    "place": { "type": "string", "enum": ["auto", "right", "down", "float"], "description": "Where (default auto)" },
                },
                "required": ["command"],
            })
        },
    },
    Tool {
        name: "run_in_pane",
        title: "Run a command in a TermOS window, outside the sandbox",
        description: "Runs a command line in a window beside yours, where the user sees it, and \
                      waits for its end: a build, a test run, a deployment, anything long or \
                      that may ask the user for a password. Says how it stands (`exited`, \
                      `still running`, `needs input` or `closed`), its exit status and its last \
                      lines. It runs outside your sandbox, with the user's rights and \
                      environment, in sh (Windows: cmd). For a server or a watcher, and for \
                      several commands at once, give wait_seconds 0, then use wait_for_pane. \
                      Never put & at the end: what is left in the background dies with the \
                      command.",
        read_only: false,
        destructive: true,
        runs_programs: true,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The command line, e.g. make test" },
                    "cwd": { "type": "string", "description": "Its folder (default: yours)" },
                    "wait_seconds": waits::seconds_schema(),
                },
                "required": ["command"],
            })
        },
    },
    Tool {
        name: "wait_for_pane",
        title: "Wait for a TermOS window",
        description: "Waits until something happens in another pane, instead of reading it again \
                      and again: the end of its command, a text it prints (a server's `listening \
                      on`), or the end of another agent's turn. Says how it stands, an exit \
                      status and the last lines. When the time is up it says `still running`: \
                      call it again.",
        read_only: true,
        destructive: false,
        runs_programs: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "pane": { "type": "integer", "description": "The pane's id (run_in_pane, open_pane or list_panes)" },
                    "for": { "type": "string", "enum": ["command", "exit", "agent"], "description": "command (default): the command that runs there, or ran last; exit: the pane's program itself; agent: the turn of the agent there" },
                    "text": { "type": "string", "description": "Instead of `for`: a regular expression for a line, e.g. (?i)listening on" },
                    "block": { "type": "integer", "description": "With send_to_pane's block: the command that was typed, not an older one" },
                    "wait_seconds": waits::seconds_schema(),
                },
                "required": ["pane"],
            })
        },
    },
    Tool {
        name: "delegate_task",
        title: "Hand a task to another agent",
        description: "Lets another agent CLI on this computer (Codex for Claude Code, and the \
                      other way round) do a task and tells its answer: a review of your work by \
                      somebody else, a second opinion, a search, or a change that you can go on \
                      without. The user has to say yes to each in TermOS, and it uses up their \
                      plan: ask for one only when it is worth that, or when the user wants it. \
                      It knows nothing of your conversation: write all that it needs into \
                      `task`. Kinds that only read work in your folder; those that change \
                      files work in a copy made from the last commit, which the user reviews.",
        read_only: false,
        destructive: false,
        // TermOS asks the user itself, for each: once is enough.
        runs_programs: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "All it needs to know: what to do, where, and what to answer" },
                    "kind": { "type": "string", "enum": ["review", "search", "planning", "coding", "tests", "small-edits", "docs"], "description": "review (default), search and planning only read; the others change files" },
                    "to": { "type": "string", "enum": ["claude", "codex"], "description": "Who (default: the one that you are not)" },
                    "title": { "type": "string", "maxLength": 100, "description": "In a few words, for the user" },
                    "wait_seconds": waits::seconds_schema(),
                },
                "required": ["task"],
            })
        },
    },
    Tool {
        name: "wait_for_task",
        title: "Wait for a task of another agent",
        description: "Waits for a task that delegate_task started, and tells its answer. When \
                      the time is up it says how it stands: call it again.",
        read_only: true,
        destructive: false,
        runs_programs: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "What delegate_task called it" },
                    "wait_seconds": waits::seconds_schema(),
                },
                "required": ["task"],
            })
        },
    },
    Tool {
        name: "open_file",
        title: "Show a file in TermOS",
        description: "Opens a file in TermOS's viewer for its type: images, Markdown, text.",
        read_only: false,
        destructive: false,
        runs_programs: false,
        schema: || {
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
            })
        },
    },
    Tool {
        name: "run_command",
        title: "Run a TermOS command",
        description: "Runs a TermOS command as from its palette, e.g. `layout.select tiled`, \
                      `monitor.open`, `pane.split-right`, `markdown.open README.md`, \
                      `task.test`. Some are not allowed: quitting, closing, power and \
                      lock, typing into several panes, recording, layout files and \
                      saved commands.",
        read_only: false,
        destructive: true,
        runs_programs: true,
        schema: || {
            json!({
                "type": "object",
                "properties": { "command": { "type": "string", "description": "The command and its argument" } },
                "required": ["command"],
            })
        },
    },
    Tool {
        name: "notify",
        title: "Notify the user",
        description: "Posts a short notification on the TermOS desktop (e.g. a long task is done).",
        read_only: false,
        destructive: false,
        runs_programs: false,
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "maxLength": 500 },
                    "level": { "type": "string", "enum": ["info", "warn", "error"] },
                },
                "required": ["text"],
            })
        },
    },
    Tool {
        name: "copy_to_clipboard",
        title: "Copy to the clipboard",
        description: "Puts text on TermOS's clipboard (and the terminal's), for the user to paste.",
        read_only: false,
        destructive: false,
        runs_programs: false,
        schema: || {
            json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
            })
        },
    },
];

#[cfg(test)]
mod tests;
