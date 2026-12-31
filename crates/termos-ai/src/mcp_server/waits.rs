// SPDX-License-Identifier: GPL-3.0-or-later
//! The two tools that wait: `run_in_pane` starts a command in a window and
//! waits for its end, `wait_for_pane` waits for what goes on in one.
//!
//! TermOS answers a wait when what it is for has happened (`pane.wait`), so
//! nothing is polled here. Each wait has a connection of its own; dropping it
//! ends the wait, and never the command.

use std::time::Duration;

use futures_util::future::{AbortRegistration, Abortable};
use serde_json::{Value, json};
use termos_core::redact;

use super::{Desk, QUICK, text_arg};

/// How long a call waits if it does not say, and at most: Codex gives a call
/// five minutes, and counts from before this server has read it.
const USUAL: u64 = 240;
const MOST: u64 = 280;
/// The same for a client that fetches the result later.
const MOST_AS_TASK: u64 = 3600;
/// TermOS answers at the limit by itself; after so long more it hangs.
pub(super) const GRACE: Duration = Duration::from_secs(10);

/// What of the output comes with the answer; the rest is a run's.
const LINES: usize = 100;
const BYTES: usize = 12 * 1024;
/// The most characters of a command line that its window is called by.
const NAME: usize = 40;

/// `wait_seconds`, for the model.
pub(super) fn seconds_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "maximum": MOST_AS_TASK,
        "description": format!("How long to wait (default {USUAL}; 0: not at all). Clients that cannot fetch a result later wait {MOST} at most"),
    })
}

/// How a call waits.
pub(super) struct Terms {
    /// The time it asks for, as far as it can be had.
    pub(super) limit: Duration,
    /// The client can fetch a result later: it is told to after so long.
    pub(super) hand_over: Option<Duration>,
}

impl Terms {
    pub(super) fn of(args: &Value, hand_over: Option<Duration>) -> Result<Self, &'static str> {
        let most = if hand_over.is_some() {
            MOST_AS_TASK
        } else {
            MOST
        };
        let asked = match args.get("wait_seconds") {
            None | Some(Value::Null) => USUAL as f64,
            Some(s) => s.as_f64().ok_or("`wait_seconds` is a number")?,
        };
        let limit = Duration::try_from_secs_f64(asked.clamp(0.0, most as f64));
        Ok(Self {
            limit: limit.unwrap_or_default(),
            hand_over,
        })
    }
}

/// What a call says before its end.
#[derive(Debug, PartialEq)]
pub(super) enum News {
    /// Its command runs in this pane, and its output is kept as this run.
    Runs { pane: u64, run: Option<String> },
    /// It takes longer, so much at most: the client is given a task.
    Longer { says: String, limit: Duration },
}

/// How a call that waited ended.
pub(super) enum Waited {
    Told(Result<Report, String>),
    /// Nobody wants to know any more.
    Dropped,
}

/// An answer for the model: a word it can rely on first, then the facts,
/// what it can do next, and the last lines.
pub(super) struct Report {
    pub(super) state: String,
    pub(super) facts: Vec<(&'static str, String)>,
    pub(super) next: String,
    /// What the lines are.
    pub(super) heading: &'static str,
    pub(super) lines: Option<String>,
}

impl Report {
    fn new(state: &str, pane: u64) -> Self {
        Self {
            state: state.to_owned(),
            facts: vec![("pane", pane.to_string())],
            next: String::new(),
            heading: "The last lines",
            lines: None,
        }
    }

    pub(super) fn text(&self) -> String {
        let mut out = format!("{}\n", self.state);
        for (what, is) in &self.facts {
            out.push_str(&format!("{what}: {is}\n"));
        }
        if !self.next.is_empty() {
            out.push_str(&format!("next: {}\n", self.next));
        }
        match self.lines.as_deref() {
            None => {}
            Some("") => out.push_str("\n(no output)"),
            Some(lines) => out.push_str(&format!("\n{}:\n{lines}", self.heading)),
        }
        out
    }

    /// In one line, without what the program printed.
    pub(super) fn summary(&self) -> String {
        let mut out = self.state.clone();
        for (what, is) in self.facts.iter().filter(|(what, _)| *what != "line") {
            out.push_str(&format!(", {what} {is}"));
        }
        out
    }
}

/// `run_in_pane`: the command, its window, and its end or how it stands at
/// the limit.
pub(super) async fn run_in_pane(
    desk: &Desk,
    args: &Value,
    terms: &Terms,
    stop: AbortRegistration,
    say: &dyn Fn(News),
) -> Waited {
    let (pane, run) = match open(desk, args).await {
        Ok(opened) => opened,
        Err(e) => return Waited::Told(Err(e)),
    };
    say(News::Runs {
        pane,
        run: run.clone(),
    });
    let whole = async {
        if terms.limit.is_zero() {
            let mut report = Report::new("started", pane);
            report.facts.extend(run.map(|r| ("run", r)));
            report.next = format!(
                "read_pane with pane {pane} shows what it prints; wait_for_pane waits for a text or for its end"
            );
            return Ok(report);
        }
        let mut wait = Wait {
            pane,
            run,
            params: json!({ "for": "exit" }),
        };
        wait.ends(desk, terms, say).await
    };
    match Abortable::new(whole, stop).await {
        Ok(told) => Waited::Told(told),
        Err(_) => Waited::Dropped,
    }
}

/// `wait_for_pane`: for a command, a program, an agent or a text.
pub(super) async fn wait_for_pane(
    desk: &Desk,
    args: &Value,
    terms: &Terms,
    stop: AbortRegistration,
    say: &dyn Fn(News),
) -> Waited {
    let whole = async {
        let mut wait = asked(desk, args)?;
        wait.ends(desk, terms, say).await
    };
    match Abortable::new(whole, stop).await {
        Ok(told) => Waited::Told(told),
        Err(_) => Waited::Dropped,
    }
}

/// Starts the command: its pane, and the run its output is kept as.
async fn open(desk: &Desk, args: &Value) -> Result<(u64, Option<String>), String> {
    let command = text_arg(args, "command")?;
    if command.trim().is_empty() {
        return Err("`command` is empty".into());
    }
    if command.contains('\0') {
        return Err("`command` has a NUL character in it".into());
    }
    let cwd = desk.folder(args);
    if !cwd.is_dir() {
        return Err(format!("{} is not a folder", cwd.display()));
    }
    let (argv, env) = crate::tools::shell_command(&command);
    let env: serde_json::Map<String, Value> =
        env.into_iter().map(|(k, v)| (k, Value::from(v))).collect();
    let mut params = json!({
        "argv": argv,
        "env": env,
        "cwd": cwd,
        "keep": true,
        "focus": false,
        "log": command,
    });
    if let Some(own) = desk.context.pane {
        params["pane"] = Value::from(own);
    }
    let got = desk
        .control
        .call("pane.open", desk.with_session(params), QUICK)
        .await?;
    let pane = got
        .get("pane")
        .and_then(Value::as_u64)
        .ok_or("TermOS did not say which window it opened")?;
    let run = got.get("run").and_then(Value::as_str).map(str::to_owned);
    // Else it would be called after the shell that runs it.
    let name = redact::title(&desk.redactor.command(&command));
    let name: String = name.chars().take(NAME).collect();
    let name = json!({ "pane": pane, "name": name });
    if let Err(e) = desk.control.call("pane.rename", name, QUICK).await {
        tracing::debug!("pane {pane} keeps its name: {e}");
    }
    Ok((pane, run))
}

/// What the arguments of `wait_for_pane` ask for.
fn asked(desk: &Desk, args: &Value) -> Result<Wait, String> {
    let pane = super::pane_arg(args)?;
    if Some(pane) == desk.context.pane {
        return Err("that is your own pane: it would wait for you".into());
    }
    let what = args.get("for").and_then(Value::as_str);
    let mut params = match (args.get("text"), what) {
        (Some(Value::String(text)), None | Some("text")) if !text.is_empty() => {
            json!({ "for": "text", "pattern": text })
        }
        (Some(Value::Null) | None, what) => match what.unwrap_or("command") {
            what @ ("command" | "exit" | "agent") => json!({ "for": what }),
            other => {
                return Err(format!(
                    "cannot wait for `{other}`: `command`, `exit`, `agent`, or a `text`"
                ));
            }
        },
        _ => return Err("give a `text` (a regular expression) or a `for`, not both".into()),
    };
    // Passed over, it would be the end of another command that is told.
    match args.get("block") {
        None | Some(Value::Null) => {}
        Some(b) if b.is_u64() => params["block"] = b.clone(),
        Some(_) => return Err("`block` is a number: send_to_pane says it".into()),
    }
    Ok(Wait {
        pane,
        run: None,
        params,
    })
}

struct Wait {
    pane: u64,
    run: Option<String>,
    /// For `pane.wait`.
    params: Value,
}

impl Wait {
    async fn ends(
        &mut self,
        desk: &Desk,
        terms: &Terms,
        say: &dyn Fn(News),
    ) -> Result<Report, String> {
        let pane = self.pane;
        let limit = terms.limit;
        let mut params = self.params.clone();
        params["pane"] = Value::from(pane);
        params["timeout"] = Value::from(limit.as_secs_f64());
        let mut wait = desk.control.call("pane.wait", params, limit + GRACE);
        let soon = terms.hand_over.filter(|soon| *soon < limit);
        let first = match soon {
            None => None,
            Some(soon) => tokio::time::timeout(soon, &mut wait).await.ok(),
        };
        let got = match first {
            Some(got) => got,
            None => {
                if soon.is_some() {
                    let says = match &self.run {
                        Some(run) => format!("runs in pane {pane} (run {run})"),
                        None => format!("waits for pane {pane}"),
                    };
                    say(News::Longer { says, limit });
                }
                wait.await
            }
        }?;
        if self.run.is_none() {
            let run = got.get("run").and_then(Value::as_str);
            self.run = run.map(str::to_owned);
        }
        let mut report = self.report(&got);
        if report.state != "closed" {
            report.lines = desk
                .last_lines(pane, LINES)
                .await
                .ok()
                .map(|text| crate::tools::truncate_end(&text, BYTES));
        }
        Ok(report)
    }

    /// TermOS's answer, in words.
    fn report(&self, got: &Value) -> Report {
        let pane = self.pane;
        let said = got.get("state").and_then(Value::as_str).unwrap_or_default();
        let mut report = Report::new(
            match said {
                "timeout" => "still running",
                "text" => "text found",
                "needs-input" => "needs input",
                other => other,
            },
            pane,
        );
        let run = self.run.clone();
        let whole = run
            .as_ref()
            .map(|r| format!("read_output with run {r:?} has all of its output"));
        report.next = match said {
            "timeout" => {
                format!("wait_for_pane with pane {pane} waits on; read_pane shows what it prints")
            }
            "needs-input" => format!(
                "it asks for a password. Only the user types that, in that window: tell them. Never ask them for it and never type it. Then wait_for_pane with pane {pane} waits on"
            ),
            "asking" => "it asks something that only the user answers, in that window".into(),
            "finished" | "exited" if self.params["for"] == "text" => {
                "it ended without that text".into()
            }
            "closed" => match &whole {
                Some(whole) => format!("the user closed the window; {whole}"),
                None => "the user closed the window".into(),
            },
            _ => whole.unwrap_or_default(),
        };
        if ["exited", "finished"].contains(&said) && self.params["for"] != "agent" {
            let exit = got.get("exit").and_then(Value::as_i64);
            let exit = exit.map_or("unknown".to_owned(), |e| e.to_string());
            report.facts.push(("exit status", exit));
        }
        if let Some(line) = got.get("line").and_then(Value::as_str) {
            report.facts.push(("line", line.to_owned()));
        }
        report.facts.extend(run.map(|r| ("run", r)));
        if let Some(seconds) = got.get("ran").or_else(|| got.get("seconds")) {
            report.facts.push(("seconds", seconds.to_string()));
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn how_long_a_call_may_wait() {
        let limit = |hand_over: Option<Duration>, seconds: Value| {
            let terms = Terms::of(&json!({ "wait_seconds": seconds }), hand_over);
            terms.expect("a number").limit.as_secs()
        };
        let later = Some(Duration::from_secs(5));
        assert_eq!(limit(None, Value::Null), 240);
        assert_eq!(limit(None, json!(0)), 0);
        assert_eq!(limit(None, json!(-3)), 0);
        // Codex would have given up on it.
        assert_eq!(limit(None, json!(3000)), 280);
        assert_eq!(limit(later, Value::Null), 240);
        assert_eq!(limit(later, json!(3000)), 3000);
        assert_eq!(limit(later, json!(1e300)), 3600);
        assert!(Terms::of(&json!({ "wait_seconds": "0" }), later).is_err());
    }
}
