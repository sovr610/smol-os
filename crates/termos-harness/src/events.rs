// SPDX-License-Identifier: GPL-3.0-or-later
//! What headless Claude Code and Codex CLI print, one JSON object a line
//! (D-100).
//!
//! `claude -p --output-format stream-json --verbose` prints its system
//! init, each assistant message (text and tool calls), tool results and a
//! final `result` with the answer, tokens and an estimated cost. `codex
//! exec --json` prints thread and turn events and items (messages,
//! commands, file changes), with tokens on `turn.completed`. These are the
//! CLIs' formats, not TermOS's: only the fields needed are read, and
//! anything else is skipped.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tokens a task used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Tokens {
    pub fn add(&mut self, o: Self) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
    }

    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// What was used since `earlier`, of a count that runs on. Never less
    /// than nothing: Codex can begin to count again when it shortens a
    /// conversation.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            input: self.input.saturating_sub(earlier.input),
            output: self.output.saturating_sub(earlier.output),
            cache_read: self.cache_read.saturating_sub(earlier.cache_read),
            cache_write: self.cache_write.saturating_sub(earlier.cache_write),
        }
    }
}

/// Something a CLI reported.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Its session (to resume it) and model.
    Started {
        session: Option<String>,
        model: Option<String>,
    },
    /// Text from the model.
    Text(String),
    /// A tool it used: its name and what on (a file, a command).
    Tool { name: String, detail: String },
    /// Codex: the tokens of its session so far, earlier runs of it
    /// included.
    Usage(Tokens),
    /// Claude Code's last line: the answer, or the error.
    Result {
        text: String,
        error: bool,
        /// Claude Code's estimate (US dollars); not a charge under a plan.
        cost: Option<f64>,
        tokens: Tokens,
        /// Tools it was not allowed to use.
        denied: Vec<String>,
    },
    /// Codex reported an error. Not always the end: it says so too when it
    /// connects again. Of Claude Code: why its sandbox did not start.
    Failed(String),
    /// Codex's turn ended as it should.
    Completed,
    /// Claude Code said what kind of problem it ran into.
    Problem(Failure),
    /// When the plan's limit that was reached resets (Unix seconds).
    Resets(i64),
    /// A command was not run: Claude Code's sandbox did not start for it, and
    /// this is what it said. The run goes on.
    NoCommand(String),
    /// MCP servers that did not start (Claude Code).
    NoServers(Vec<String>),
}

/// Why an attempt failed, as far as the CLI says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The plan's usage limit: that CLI is done for this plan.
    Limit,
    /// Too many requests, or the service is overloaded: later it may work.
    Busy,
    SignedOut,
    Billing,
    /// Its command sandbox was asked for and cannot start: it stopped, or
    /// it went on and refused every command.
    Sandbox,
    /// The task itself, or something the CLI does not name.
    Task,
}

impl Failure {
    /// Claude Code's `error` on an assistant line.
    fn of_claude(error: &str) -> Self {
        match error {
            // Any 429, not only a plan's limit: that is a
            // `rate_limit_event` with status `rejected`.
            "rate_limit" | "server_error" => Self::Busy,
            "authentication_failed" | "oauth_org_not_allowed" => Self::SignedOut,
            "billing_error" | "account_on_hold" => Self::Billing,
            _ => Self::Task,
        }
    }
}

/// What Claude Code says when its command sandbox does not start, at the
/// start of a line: the first when it does not start at all, the others in
/// place of a command's output or as a notice, and the run goes on.
const NO_SANDBOX: &[&str] = &[
    "Sandbox required but unavailable",
    "Sandbox is required",
    "The sandbox couldn't start",
    "Sandboxed commands can't run",
];

/// The line of `text` that says the sandbox did not start. Only at the
/// start of a line: a command can print a file that has these words.
fn sandbox_line(text: &str) -> Option<String> {
    text.lines().map(str::trim_end).find_map(|l| {
        let plain = l.replace('\u{2019}', "'");
        NO_SANDBOX
            .iter()
            .any(|w| plain.starts_with(w))
            .then(|| one_line(l, 300))
    })
}

/// [`sandbox_line`] as events.
fn no_sandbox(text: &str) -> Vec<Event> {
    sandbox_line(text).map_or_else(Vec::new, |l| {
        vec![Event::Failed(l), Event::Problem(Failure::Sandbox)]
    })
}

/// How the programs that make Claude Code's sandbox begin a line when they
/// fail: in place of a command's output.
const NO_COMMAND: &[&str] = &["bwrap: ", "apply-seccomp: "];

/// What the sandbox of a command said when it did not start, in the command's
/// result: its first line, after the one with the exit code. Only a command
/// that failed, and only there: it can print anything later on.
fn no_command(result: &Value) -> Option<Event> {
    if result.get("is_error").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let text = result_text(result);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut first = lines.next()?;
    let code = first.strip_prefix("Exit code ");
    if code.is_some_and(|n| n.parse::<i32>().is_ok()) {
        first = lines.next()?;
    }
    NO_COMMAND
        .iter()
        .any(|w| first.starts_with(w))
        .then(|| Event::NoCommand(one_line(first, 200)))
}

/// The servers of `system/init` that did not start.
fn no_servers(init: &Value) -> Option<Event> {
    let all = init.get("mcp_servers").and_then(Value::as_array)?;
    let failed = |s: &&Value| s.get("status").and_then(Value::as_str) == Some("failed");
    let names: Vec<String> = all
        .iter()
        .filter(failed)
        .filter_map(|s| text(s, "name"))
        .map(|n| one_line(&n, 60))
        .collect();
    (!names.is_empty()).then_some(Event::NoServers(names))
}

/// The text of a tool's result: a string, or blocks of text.
fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// What a tool call was about: its file, command or pattern.
fn tool_detail(input: &Value) -> String {
    for key in [
        "file_path",
        "path",
        "command",
        "pattern",
        "url",
        "query",
        "description",
    ] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            return masked_line(s, 100);
        }
    }
    String::new()
}

/// [`one_line`] of something that a CLI or its agent wrote. Masked before it is
/// cut: half a key or half an address with a password is not known as one.
pub fn masked_line(s: &str, max: usize) -> String {
    one_line(&termos_core::redact::Redactor::new().text(s), max)
}

/// The first line of `s`, at most `max` characters.
pub fn one_line(s: &str, max: usize) -> String {
    let first = s.lines().next().unwrap_or("").trim();
    let mut out: String = first.chars().take(max).collect();
    if first.chars().count() > max || s.lines().nth(1).is_some() {
        out.push('…');
    }
    out
}

/// Whether a line of Claude Code's shows that its session began: what it says
/// then, or something of a turn. What a hook did before it does not.
pub fn claude_began(line: &str) -> bool {
    let v: Value = serde_json::from_str(line.trim()).unwrap_or_default();
    let is = |key: &str, all: &[&str]| {
        let said = v.get(key).and_then(Value::as_str);
        said.is_some_and(|s| all.contains(&s))
    };
    is("type", &["assistant", "user", "stream_event"])
        || is("type", &["system"]) && is("subtype", &["init"])
}

/// One line of `claude -p --output-format stream-json`.
pub fn claude_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };
    match v.get("type").and_then(Value::as_str) {
        Some("system") if v.get("subtype").and_then(Value::as_str) == Some("init") => {
            let started = Event::Started {
                session: text(&v, "session_id"),
                model: text(&v, "model"),
            };
            std::iter::once(started).chain(no_servers(&v)).collect()
        }
        // A notice: one can say that the sandbox does not start.
        Some("system") => v
            .as_object()
            .into_iter()
            .flat_map(|o| o.values())
            .filter_map(Value::as_str)
            .map(no_sandbox)
            .find(|e| !e.is_empty())
            .unwrap_or_default(),
        Some("user") => {
            let results: Vec<&Value> = v
                .pointer("/message/content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .collect();
            results
                .iter()
                .map(|b| no_sandbox(&result_text(b)))
                .find(|e| !e.is_empty())
                .unwrap_or_else(|| results.iter().filter_map(|b| no_command(b)).collect())
        }
        Some("rate_limit_event") => {
            let rejected =
                v.pointer("/rate_limit_info/status").and_then(Value::as_str) == Some("rejected");
            if rejected {
                let resets = v.pointer("/rate_limit_info/resetsAt");
                let resets = resets.and_then(Value::as_i64).map(Event::Resets);
                let mut out = vec![Event::Problem(Failure::Limit)];
                out.extend(resets);
                out
            } else {
                Vec::new()
            }
        }
        Some("assistant") => {
            let mut out = Vec::new();
            if let Some(e) = text(&v, "error") {
                out.push(Event::Problem(Failure::of_claude(&e)));
            }
            let content = v
                .pointer("/message/content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for block in content {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = text(&block, "text") {
                            out.push(Event::Text(t));
                        }
                    }
                    Some("tool_use") => out.push(Event::Tool {
                        name: text(&block, "name").unwrap_or_else(|| "tool".into()),
                        detail: block.get("input").map(tool_detail).unwrap_or_default(),
                    }),
                    _ => {}
                }
            }
            out
        }
        Some("result") => {
            let u = v.get("usage").cloned().unwrap_or(Value::Null);
            let tokens = Tokens {
                input: n(&u, "input_tokens"),
                output: n(&u, "output_tokens"),
                cache_read: n(&u, "cache_read_input_tokens"),
                cache_write: n(&u, "cache_creation_input_tokens"),
            };
            let error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false)
                || v.get("subtype")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.starts_with("error"));
            let denied = v
                .get("permission_denials")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|d| {
                            let name = text(d, "tool_name").unwrap_or_else(|| "tool".into());
                            match d.get("tool_input").map(tool_detail) {
                                Some(detail) if !detail.is_empty() => format!("{name} {detail}"),
                                _ => name,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut answer = text(&v, "result").unwrap_or_default();
            if answer.is_empty() && error {
                // Without an answer the reason is in a list of its own.
                let errors: Vec<&str> = v
                    .get("errors")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|e| !e.trim().is_empty())
                    .collect();
                answer = if errors.is_empty() {
                    text(&v, "subtype").unwrap_or_else(|| "the task failed".into())
                } else {
                    errors.join("\n")
                };
            }
            let mut out = if error {
                no_sandbox(&answer)
            } else {
                Vec::new()
            };
            out.push(Event::Result {
                text: answer,
                error,
                cost: v.get("total_cost_usd").and_then(Value::as_f64),
                tokens,
                denied,
            });
            out
        }
        _ => Vec::new(),
    }
}

/// One line of `codex exec --json`.
pub fn codex_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };
    match v.get("type").and_then(Value::as_str) {
        Some("thread.started") => vec![Event::Started {
            session: text(&v, "thread_id"),
            model: None,
        }],
        Some("item.started" | "item.completed") => {
            let done = v.get("type").and_then(Value::as_str) == Some("item.completed");
            let item = v.get("item").cloned().unwrap_or(Value::Null);
            match (item.get("type").and_then(Value::as_str), done) {
                (Some("agent_message"), true) => text(&item, "text")
                    .map(|t| vec![Event::Text(t)])
                    .unwrap_or_default(),
                (Some("command_execution"), false) => vec![Event::Tool {
                    name: "command".into(),
                    detail: item
                        .get("command")
                        .and_then(Value::as_str)
                        .map(|c| masked_line(c, 100))
                        .unwrap_or_default(),
                }],
                (Some("file_change"), true) => {
                    let paths: Vec<String> = item
                        .get("changes")
                        .and_then(Value::as_array)
                        .map(|c| c.iter().filter_map(|c| text(c, "path")).collect())
                        .unwrap_or_default();
                    vec![Event::Tool {
                        name: "edit".into(),
                        detail: one_line(&paths.join(", "), 100),
                    }]
                }
                (Some(kind @ ("mcp_tool_call" | "web_search")), false) => vec![Event::Tool {
                    name: kind.replace('_', " "),
                    detail: text(&item, "tool")
                        .or_else(|| text(&item, "query"))
                        .unwrap_or_default(),
                }],
                (Some("error"), _) => text(&item, "message")
                    .map(|m| {
                        // Settings and deprecations: the task goes on.
                        if text(&item, "severity").as_deref() == Some("warning") {
                            vec![Event::Tool {
                                name: "warning".into(),
                                detail: masked_line(&m, 200),
                            }]
                        } else {
                            vec![Event::Failed(m)]
                        }
                    })
                    .unwrap_or_default(),
                _ => Vec::new(),
            }
        }
        Some("turn.completed") => {
            let u = v.get("usage").cloned().unwrap_or(Value::Null);
            let cached = n(&u, "cached_input_tokens");
            vec![
                Event::Usage(Tokens {
                    // Codex counts cached input inside its input tokens.
                    input: n(&u, "input_tokens").saturating_sub(cached),
                    output: n(&u, "output_tokens"),
                    cache_read: cached,
                    cache_write: 0,
                }),
                Event::Completed,
            ]
        }
        Some("turn.failed") => vec![Event::Failed(
            v.pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("the turn failed")
                .to_owned(),
        )],
        Some("error") => vec![Event::Failed(
            text(&v, "message").unwrap_or_else(|| "an error".into()),
        )],
        _ => Vec::new(),
    }
}

/// Whether a message says a plan's usage limit was reached, in words that
/// mean nothing else.
pub fn is_plan_limit(message: &str) -> bool {
    let m = message
        .to_ascii_lowercase()
        .replace('\u{2019}', "'")
        // "Server is temporarily limiting requests (not your usage limit)",
        // and a conversation that is too long.
        .replace("not your usage limit", "")
        .replace("context limit reached", "");
    m.contains("usage limit")
        || m.contains("limit reached")
        // "You've hit your limit", "… your weekly limit", "… your Opus limit".
        || ["hit your ", "reached your "].iter().any(|k| {
            m.split(k).skip(1).any(|rest| {
                rest.split(|c: char| !c.is_alphanumeric())
                    .take(3)
                    .any(|w| w == "limit")
            })
        })
}

/// Whether a failure is a plan's usage or rate limit, so the harness
/// stops using that CLI for the rest of the plan (and never moves to
/// another account of it, D-096). By its words, for a CLI that does not
/// say what kind of failure it was ([`Event::Problem`]).
pub fn is_limit(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    is_plan_limit(message)
        || ["rate limit", "too many requests", "quota", "try again in"]
            .iter()
            .any(|k| m.contains(k))
        // The status, not a part of "14290 tokens".
        || m.split(|c: char| !c.is_alphanumeric()).any(|w| w == "429")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Half an address does not show that a password is in it.
    #[test]
    fn a_password_is_masked_before_the_line_is_cut() {
        let long = format!(
            "{} psql postgres://app:Sup3rS3cret@db.example/x",
            "cd www &&".repeat(7)
        );
        assert!(
            !masked_line(&long, 95).contains("Sup3r"),
            "{}",
            masked_line(&long, 95)
        );
        let input = serde_json::json!({ "command": long });
        assert!(!tool_detail(&input).contains("Sup3r"));
    }

    /// Claude Code starts, and each command fails before it begins.
    #[test]
    fn a_failed_sandbox_in_a_command_is_seen() {
        let line = |error: bool, content: Value| {
            let result =
                serde_json::json!({"type": "tool_result", "is_error": error, "content": content});
            let v = serde_json::json!({"type": "user", "message": {"content": [result]}});
            claude_line(&v.to_string())
        };
        let seen = |text: &str| Event::NoCommand(text.into());
        let bwrap = "bwrap: setting up uid map: Permission denied";
        assert_eq!(
            line(true, format!("Exit code 1\n{bwrap}").into()),
            [seen(bwrap)]
        );
        let helper = "apply-seccomp: unshare(CLONE_NEWUSER): Operation not permitted";
        let blocks = serde_json::json!([{"type": "text", "text": helper}]);
        assert_eq!(line(true, blocks), [seen(helper)]);
        // What a command prints is its own.
        for (error, text) in [
            (false, bwrap.to_owned()),
            (true, format!("Exit code 1\nrunning 3 tests\n{bwrap}")),
            (true, "Exit code 1".into()),
            (true, "bwrap is not there".into()),
            (true, String::new()),
        ] {
            assert_eq!(line(error, text.clone().into()), [], "{text}");
        }
    }

    #[test]
    fn a_session_began_when_it_says_so_or_has_a_turn() {
        for (line, began) in [
            (r#"{"type": "system", "subtype": "init"}"#, true),
            (r#"{"type": "assistant", "message": {"content": []}}"#, true),
            (r#"{"type": "user"}"#, true),
            (r#"{"type": "system", "subtype": "hook_started"}"#, false),
            (
                r#"{"type": "result", "subtype": "error_during_execution"}"#,
                false,
            ),
            ("warning: x", false),
        ] {
            assert_eq!(claude_began(line), began, "{line}");
        }
    }

    #[test]
    fn servers_that_did_not_start_are_named() {
        let init = serde_json::json!({"type": "system", "subtype": "init", "session_id": "s",
            "mcp_servers": [{"name": "a", "status": "failed"}, {"name": "b", "status": "connected"},
                {"name": "c", "status": "failed"}, {"status": "failed"}]});
        let said = claude_line(&init.to_string());
        assert_eq!(said[1..], [Event::NoServers(vec!["a".into(), "c".into()])]);
    }

    #[test]
    fn what_kind_of_failure_it_was() {
        let problem = |line: &str| match claude_line(line).first() {
            Some(Event::Problem(f)) => Some(*f),
            _ => None,
        };
        let limit = |status: &str| {
            problem(&format!(
                r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"{status}","resetsAt":1}}}}"#
            ))
        };
        assert_eq!(limit("rejected"), Some(Failure::Limit));
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1800000000}}"#;
        assert_eq!(claude_line(line)[1], Event::Resets(1_800_000_000));
        assert_eq!(limit("allowed_warning"), None);
        let error = |e: &str| {
            problem(&format!(
                r#"{{"type":"assistant","error":"{e}","message":{{"content":[]}}}}"#
            ))
        };
        assert_eq!(error("rate_limit"), Some(Failure::Busy));
        assert_eq!(error("authentication_failed"), Some(Failure::SignedOut));
        assert_eq!(error("billing_error"), Some(Failure::Billing));
        assert_eq!(error("something_new"), Some(Failure::Task));

        // Codex's warnings are not failures.
        let item = |extra: &str| {
            codex_line(&format!(
                r#"{{"type":"item.completed","item":{{"type":"error","message":"`x` is deprecated"{extra}}}}}"#
            ))
        };
        assert!(matches!(
            &item(r#","severity":"warning""#)[..],
            [Event::Tool { name, .. }] if name == "warning"
        ));
        assert!(matches!(&item("")[..], [Event::Failed(_)]));

        for m in [
            "You've hit your limit · resets 3am",
            "You've hit your session limit · resets 3:45pm",
            "You\u{2019}ve hit your weekly limit · resets Mon 12:00am",
            "You've hit your Opus limit · resets 3:45pm",
            "You've reached your usage limit",
            "Claude AI usage limit reached|1700000000",
        ] {
            assert!(is_plan_limit(m), "{m}");
        }
        for m in [
            "429 Too Many Requests",
            "API Error: Server is temporarily limiting requests (not your usage limit)",
            "Context limit reached · /compact or /clear to continue",
            "You hit your target without a limit",
        ] {
            assert!(!is_plan_limit(m), "{m}");
        }
    }

    #[test]
    fn why_claude_code_failed_and_that_its_sandbox_did_not_start() {
        // A run that never began has no answer, only errors.
        let e = claude_line(
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":null,"errors":["No conversation found with session ID: s-9"]}"#,
        );
        assert!(
            matches!(&e[..], [Event::Result { text, error: true, .. }] if text == "No conversation found with session ID: s-9"),
            "{e:?}"
        );
        let none = claude_line(
            r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":null,"errors":[]}"#,
        );
        assert!(
            matches!(&none[..], [Event::Result { text, .. }] if text == "error_max_turns"),
            "{none:?}"
        );

        let sandbox = |line: &str| claude_line(line).contains(&Event::Problem(Failure::Sandbox));
        let result = |content: serde_json::Value| {
            serde_json::json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "u1", "content": content}]}})
            .to_string()
        };
        for line in [
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":null,"errors":["Sandbox required but unavailable: socat not installed"]}"#.to_owned(),
            r#"{"type":"system","subtype":"informational","content":"Sandboxed commands can't run: bwrap failed"}"#.to_owned(),
            result("Sandbox is required but failed to initialize".into()),
            result("The sandbox couldn\u{2019}t start, so this command didn't run".into()),
            result(serde_json::json!([{"type": "text", "text": "The sandbox couldn't start, so this command didn't run"}])),
        ] {
            assert!(sandbox(&line), "{line}");
        }
        for line in [
            // A file that a command printed.
            result("src/events.rs:9:    \"Sandbox is required\",".into()),
            result("ok".into()),
            r#"{"type":"system","subtype":"informational","content":"Update available"}"#.to_owned(),
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Sandbox is required now, as you asked."}"#.to_owned(),
        ] {
            assert!(!sandbox(&line), "{line}");
        }
    }

    #[test]
    fn a_count_that_runs_on_is_taken_apart() {
        let t = |input, output| Tokens {
            input,
            output,
            ..Tokens::default()
        };
        assert_eq!(t(150, 30).since(t(100, 20)), t(50, 10));
        assert_eq!(t(10, 30).since(t(100, 20)), t(0, 10), "it began again");
    }

    // Lines as the CLIs print them, rebuilt from their documented formats.
    const CLAUDE: &str = r#"{"type":"system","subtype":"init","session_id":"s-1","model":"fixture-model","tools":["Read","Edit"]}
{"type":"assistant","message":{"content":[{"type":"text","text":"Looking at the client."},{"type":"tool_use","id":"u1","name":"Edit","input":{"file_path":"src/net.rs","old_string":"a","new_string":"b"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"u1","content":"ok"}]}}
not json at all
{"type":"result","subtype":"success","is_error":false,"result":"Added retries.","total_cost_usd":0.042,"session_id":"s-1","usage":{"input_tokens":120,"cache_creation_input_tokens":300,"cache_read_input_tokens":900,"output_tokens":45},"permission_denials":[{"tool_name":"Bash","tool_input":{"command":"rm -rf build"}}]}"#;

    const CODEX: &str = r#"{"type":"thread.started","thread_id":"th-9"}
{"type":"turn.started"}
{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"bash -lc 'cargo test'","status":"in_progress"}}
{"type":"item.completed","item":{"id":"i1","type":"command_execution","command":"bash -lc 'cargo test'","exit_code":0}}
{"type":"item.completed","item":{"id":"i2","type":"file_change","changes":[{"path":"src/lib.rs","kind":"update"}]}}
{"type":"item.completed","item":{"id":"i3","type":"agent_message","text":"Fixed the test."}}
{"type":"turn.completed","usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":50}}"#;

    #[test]
    fn claude_codes_stream() {
        let events: Vec<Event> = CLAUDE.lines().flat_map(claude_line).collect();
        assert_eq!(
            events[0],
            Event::Started {
                session: Some("s-1".into()),
                model: Some("fixture-model".into())
            }
        );
        assert_eq!(events[1], Event::Text("Looking at the client.".into()));
        assert_eq!(
            events[2],
            Event::Tool {
                name: "Edit".into(),
                detail: "src/net.rs".into()
            }
        );
        match &events[3] {
            Event::Result {
                text,
                error,
                cost,
                tokens,
                denied,
            } => {
                assert_eq!(text, "Added retries.");
                assert!(!error);
                assert_eq!(*cost, Some(0.042));
                assert_eq!(tokens.total(), 1365);
                assert_eq!(denied, &["Bash rm -rf build"]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(events.len(), 4);
        let failed = claude_line(
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"Claude AI usage limit reached|1800000000"}"#,
        );
        match &failed[0] {
            Event::Result { text, error, .. } => {
                assert!(*error && is_limit(text));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn codexs_stream() {
        let events: Vec<Event> = CODEX.lines().flat_map(codex_line).collect();
        assert_eq!(
            events,
            [
                Event::Started {
                    session: Some("th-9".into()),
                    model: None
                },
                Event::Tool {
                    name: "command".into(),
                    detail: "bash -lc 'cargo test'".into()
                },
                Event::Tool {
                    name: "edit".into(),
                    detail: "src/lib.rs".into()
                },
                Event::Text("Fixed the test.".into()),
                Event::Usage(Tokens {
                    input: 200,
                    output: 50,
                    cache_read: 800,
                    cache_write: 0
                }),
                Event::Completed,
            ]
        );
        assert_eq!(
            codex_line(
                r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit. Try again in 3 days."}}"#
            ),
            [Event::Failed(
                "You've hit your usage limit. Try again in 3 days.".into()
            )]
        );
        assert!(is_limit("stream error: 429 Too Many Requests"));
        assert!(is_limit("lab failed (HTTP 429: later)."));
        assert!(!is_limit(
            "request (14290 tokens) exceeds the available context size (8192 tokens)"
        ));
        assert!(!is_limit("cargo test failed: 3 tests"));
    }
}
