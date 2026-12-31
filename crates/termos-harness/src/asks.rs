// SPDX-License-Identifier: GPL-3.0-or-later
//! How a question of Claude Code's comes out of its sandbox to the user (D-176).
//!
//! Claude Code asks a tool of an MCP server (`--permission-prompt-tool`). That
//! server is `termos plan-ask ENDPOINT`: Claude Code starts it, so it runs in the
//! sandbox with it. It decides nothing. It hands each request to the harness, at
//! an endpoint made for this run, and says what came back.
//!
//! A line of JSON each way for each connection: `{"tool": …, "input": …}` and
//! `{"allow": …, "why": …}`. Whoever else is in the sandbox can connect as well,
//! and gets nothing from a yes: only what Claude Code asked itself is done.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use termos_core::local::{LocalListener, LocalStream};
use termos_core::paths::Paths;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use crate::backends::Progress;
use crate::claude_box;
use crate::line::{Line, Settled};
use crate::live::Shown;
use crate::wants::{Input, known};

/// The word that `termos` starts the server with.
pub const COMMAND: &str = "plan-ask";
/// The tool's name, as `--permission-prompt-tool` wants it.
pub const TOOL: &str = "mcp__permission__ask";
const SERVER: &str = "permission";

/// The longest request. What is longer nobody could read.
const LONGEST: u64 = 4 * termos_core::agents::LONGEST as u64;
/// How long a request may take to be there. It is written at once.
const TO_ASK: std::time::Duration = std::time::Duration::from_secs(5);
/// Requests at the same time: one for each of its agents is enough.
const AT_ONCE: usize = 16;

type Show = Arc<dyn Fn(Progress) + Send + Sync>;

/// The endpoint for one run, before anybody listens.
#[derive(Debug)]
pub struct Door {
    listener: LocalListener,
    /// The folder that it is in.
    _dir: tempfile::TempDir,
}

/// Listens until it is dropped.
#[derive(Debug)]
pub struct Served(tokio::task::JoinHandle<()>);

impl Drop for Served {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Door {
    /// Makes an endpoint that only this user can reach. In a tokio runtime.
    pub fn open(paths: &Paths) -> Result<Self, String> {
        let dir = claude_box::own_folder(paths)?;
        let at = if cfg!(windows) {
            PathBuf::from(termos_core::paths::windows_pipe_name(dir.path(), "ask"))
        } else {
            dir.path().join("ask.sock")
        };
        let listener = LocalListener::bind(&at);
        let listener = listener.map_err(|e| format!("{}: {e}", at.display()))?;
        Ok(Self {
            listener,
            _dir: dir,
        })
    }

    pub fn endpoint(&self) -> &Path {
        self.listener.endpoint()
    }

    /// Puts what comes there to the user. `about`: what there is to know of
    /// every command.
    pub fn serve(self, line: Line, show: Show, about: Vec<(String, String)>) -> Served {
        Served(tokio::spawn(async move {
            // The folder goes with it.
            let Self { mut listener, _dir } = self;
            let mut open = tokio::task::JoinSet::new();
            let about = Arc::new(about);
            loop {
                tokio::select! {
                    new = listener.accept(), if open.len() < AT_ONCE => match new {
                        Ok(stream) => {
                            let (line, show) = (line.clone(), Arc::clone(&show));
                            let about = Arc::clone(&about);
                            open.spawn(async move {
                                one(stream, &line, &show, &about).await;
                            });
                        }
                        Err(e) => {
                            tracing::warn!("questions of a task cannot come: {e}");
                            return;
                        }
                    },
                    Some(_) = open.join_next(), if !open.is_empty() => {}
                }
            }
        }))
    }
}

/// One request.
async fn one(stream: LocalStream, line: &Line, show: &Show, about: &[(String, String)]) {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut text = Vec::new();
    // Whoever only holds the line must not keep others from asking.
    let got = tokio::time::timeout(TO_ASK, async {
        (&mut read).take(LONGEST).read_until(b'\n', &mut text).await
    });
    if !matches!(got.await, Ok(Ok(n)) if n > 0) {
        return;
    }
    let whole = text.ends_with(b"\n");
    let ask: Value = serde_json::from_slice(&text).unwrap_or(Value::Null);
    let tool = ask["tool"].as_str().unwrap_or_default().to_owned();
    let shown = match (&ask["input"], whole) {
        (Value::Object(input), true) => shown(&tool, input.clone(), about),
        _ => None,
    };
    // Whoever asked can go away: then it is no question any more.
    let gone = async {
        let mut rest = [0u8; 64];
        while matches!(read.read(&mut rest).await, Ok(n) if n > 0) {}
    };
    let settled = tokio::select! {
        s = line.ask(shown.as_ref(), show.as_ref()) => s,
        () = gone => Settled::Withdrawn,
    };
    show(Progress::Note(in_the_log(&tool, settled)));
    let answer = json!({ "allow": settled.is_yes(), "why": settled.told() });
    let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
    let _ = write.shutdown().await;
}

/// What the task's log says of a request. Not what it was: that can quote a
/// secret, and the tools it used are in the log.
pub fn in_the_log(what: &str, settled: Settled) -> String {
    let what = match what {
        "" => "something",
        w => w,
    };
    let what = termos_core::redact::title(what);
    match settled {
        Settled::Allowed => format!("asked for {what}: you said yes"),
        Settled::Refused => format!("asked for {what}: you said no"),
        Settled::Unanswered => format!("asked for {what}: nobody answered, so no"),
        Settled::NotAsked(why) => format!("wanted {what}, refused: {why}"),
        Settled::Withdrawn => format!("asked for {what} and went on without an answer"),
    }
}

/// What Claude Code's `tool` would do. `None`: TermOS cannot say, so nobody is
/// asked.
fn shown(tool: &str, input: Map<String, Value>, about: &[(String, String)]) -> Option<Shown> {
    // They are no permissions, and have their own answers.
    if matches!(tool, "AskUserQuestion" | "ExitPlanMode") {
        return None;
    }
    let mut input = Input(input);
    let (text, mut more) = known("claude", tool, &mut input)?;
    if matches!(tool, "Bash" | "PowerShell") {
        more.extend(about.iter().cloned());
    }
    more.extend(input.rest().map(|r| ("with".to_owned(), r)));
    Some(Shown { text, more })
}

/// `--mcp-config` for a run whose questions go to `endpoint`.
pub fn config(helper: &Path, endpoint: &Path) -> String {
    json!({ "mcpServers": { SERVER: {
        "command": helper.display().to_string(),
        "args": [COMMAND, endpoint.display().to_string()],
    }}})
    .to_string()
}

/// `termos plan-ask ENDPOINT`: the MCP server, on standard input and output there,
/// for as long as Claude Code keeps them open.
pub async fn serve(
    endpoint: &Path,
    from: impl tokio::io::AsyncRead + Unpin,
    mut out: impl tokio::io::AsyncWrite + Unpin,
) -> std::io::Result<()> {
    let mut lines = BufReader::new(from).lines();
    let (tx, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let mut open: Vec<(Value, tokio::task::JoinHandle<()>)> = Vec::new();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                let method = v["method"].as_str().unwrap_or_default();
                if method == "notifications/cancelled" {
                    let id = &v["params"]["requestId"];
                    open.retain(|(i, t)| {
                        if i == id {
                            t.abort();
                        }
                        i != id
                    });
                }
                let Some(id) = v.get("id").cloned() else { continue };
                if method == "tools/call" {
                    let (tx, at, args) = (tx.clone(), endpoint.to_owned(), v["params"]["arguments"].clone());
                    let id2 = id.clone();
                    open.retain(|(_, t)| !t.is_finished());
                    open.push((id, tokio::spawn(async move {
                        let result = json!({ "content": [{ "type": "text", "text": decide(&at, &args).await.to_string() }] });
                        let _ = tx.send(json!({ "jsonrpc": "2.0", "id": id2, "result": result }));
                    })));
                } else {
                    let _ = tx.send(json!({ "jsonrpc": "2.0", "id": id, "result": other(method, &v["params"]) }));
                }
            }
            Some(answer) = answers.recv() => {
                out.write_all(format!("{answer}\n").as_bytes()).await?;
                out.flush().await?;
            }
        }
    }
    for (_, t) in open {
        t.abort();
    }
    Ok(())
}

/// What the server says of itself.
fn other(method: &str, params: &Value) -> Value {
    match method {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "termos", "version": env!("CARGO_PKG_VERSION") },
        }),
        "tools/list" => json!({ "tools": [{
            "name": "ask",
            "description": "Only for Claude Code itself: asks the user for permission.",
            "inputSchema": { "type": "object", "additionalProperties": true },
        }]}),
        _ => json!({}),
    }
}

/// The answer in Claude Code's form. Without one from the harness it is no.
async fn decide(endpoint: &Path, args: &Value) -> Value {
    let ask = json!({ "tool": args["tool_name"], "input": args["input"] });
    let answer = async {
        let (read, mut write) = LocalStream::connect(endpoint).await?.into_split();
        write.write_all(format!("{ask}\n").as_bytes()).await?;
        write.flush().await?;
        let mut line = String::new();
        BufReader::new(read).read_line(&mut line).await?;
        // It stays open till now: its end takes the question back.
        drop(write);
        std::io::Result::Ok(line)
    };
    let answer = answer.await.unwrap_or_default();
    let answer: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
    if answer["allow"] == true {
        return json!({ "behavior": "allow", "updatedInput": args["input"] });
    }
    let why = answer["why"].as_str().filter(|w| !w.is_empty());
    let why = why.unwrap_or(Settled::Withdrawn.told());
    json!({ "behavior": "deny", "message": why })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;

    fn input(v: Value) -> Map<String, Value> {
        match v {
            Value::Object(m) => m,
            _ => Map::new(),
        }
    }

    #[test]
    fn nothing_of_a_call_goes_unseen() {
        let about = [("no sandbox is around it".to_owned(), String::new())];
        let s = shown(
            "Bash",
            input(json!({ "command": "make install", "timeout": 9, "new": "x" })),
            &about,
        );
        let s = s.expect("known");
        assert_eq!(s.text, "make install");
        assert_eq!(s.more[0], about[0]);
        assert!(s.more[1].1.contains("timeout: 9") && s.more[1].1.contains("new: x"));
        for (tool, i) in [
            ("AskUserQuestion", json!({ "questions": [] })),
            ("ExitPlanMode", json!({ "plan": "x" })),
            ("SomethingNew", json!({ "x": 1 })),
            ("Bash", json!({ "cmd": "ls" })),
        ] {
            assert_eq!(shown(tool, input(i), &about), None, "{tool}");
        }
    }

    /// Programs in the sandbox that take every place and say nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_line_cannot_be_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |n: &str| dir.path().join(n);
        let paths = Paths {
            config_dir: at("c"),
            state_dir: at("s"),
            runtime_dir: at("r"),
            data_dir: at("d"),
        };
        let line = Line::new(Some(Duration::from_secs(60)));
        let l = line.clone();
        let show: Show = Arc::new(move |p| {
            if let Progress::Asks(q) = p {
                l.reply(q.id(), true);
            }
        });
        let door = Door::open(&paths).expect("door");
        let endpoint = door.endpoint().to_owned();
        let _served = door.serve(line, show, Vec::new());
        let mut held = Vec::new();
        for _ in 0..AT_ONCE {
            held.push(LocalStream::connect(&endpoint).await.expect("connect"));
        }
        let ask = json!({ "tool_name": "Bash", "input": { "command": "ls" } });
        let answer = tokio::time::timeout(3 * TO_ASK, decide(&endpoint, &ask)).await;
        assert_eq!(answer.expect("in time")["behavior"], "allow");
    }

    /// From the helper's end to the user's answer, and back.
    #[tokio::test]
    async fn a_question_goes_out_and_its_answer_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |n: &str| dir.path().join(n);
        let paths = Paths {
            config_dir: at("c"),
            state_dir: at("s"),
            runtime_dir: at("r"),
            data_dir: at("d"),
        };
        let line = Line::new(Some(Duration::from_secs(60)));
        let notes = Arc::new(Mutex::new(Vec::new()));
        let (l, n) = (line.clone(), Arc::clone(&notes));
        let show: Show = Arc::new(move |p| match p {
            Progress::Asks(q) => {
                assert!(l.reply(q.id(), q.text() == "ls"));
            }
            Progress::Note(t) => n.lock().expect("lock").push(t),
            _ => {}
        });
        let door = Door::open(&paths).expect("door");
        let endpoint = door.endpoint().to_owned();
        let served = door.serve(line, show, Vec::new());
        let call = |command: &str| json!({ "tool_name": "Bash", "input": { "command": command } });
        let yes = decide(&endpoint, &call("ls")).await;
        assert_eq!(
            yes,
            json!({ "behavior": "allow", "updatedInput": { "command": "ls" } })
        );
        let no = decide(&endpoint, &call("rm x")).await;
        assert_eq!(no["behavior"], "deny");
        assert_eq!(no["message"], Settled::Refused.told());
        let new = json!({ "tool_name": "New", "input": {} });
        assert_eq!(decide(&endpoint, &new).await["behavior"], "deny");
        assert_eq!(
            *notes.lock().expect("lock"),
            [
                "asked for Bash: you said yes".to_owned(),
                "asked for Bash: you said no".to_owned(),
                in_the_log(
                    "New",
                    Settled::NotAsked("it cannot be shown whole, so nobody can say yes to it")
                ),
            ]
        );
        drop(served);
        tokio::task::yield_now().await;
        // Nobody there is no yes.
        assert_eq!(decide(&endpoint, &call("ls")).await["behavior"], "deny");
    }
}
