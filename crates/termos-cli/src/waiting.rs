// SPDX-License-Identifier: GPL-3.0-or-later
//! `tos wait`, and the waiting of `tos run --wait`: a request the server
//! answers when what it is for has happened (`pane.wait`). Ending this
//! process, with Ctrl+C too, ends only the waiting.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use termos_core::transport::{ConnectError, control_call};
use termos_core::wire::codes;

use crate::Target;

/// The time was up, as `timeout` says it.
const TIME_UP: u8 = 124;
/// The pane is gone, and with it what was waited for.
const GONE: u8 = 125;

/// What to wait for in a pane.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum For {
    /// The end of the program it was opened with.
    Exit,
    /// The command that runs in it, or ran last.
    Command,
    /// A line that matches.
    Text(String),
    /// Its agent's turn.
    Agent,
}

/// Seconds, on the command line.
pub(crate) fn seconds(s: &str) -> Result<Duration, String> {
    let n: f64 = s.parse().map_err(|_| "a number of seconds".to_owned())?;
    Duration::try_from_secs_f64(n).map_err(|_| "a number of seconds".to_owned())
}

/// The answer to a `pane.wait`. While a program asks for a password it goes
/// on: the user is told where to type it.
fn answer(
    t: &Target,
    pane: u64,
    what: &For,
    limit: Option<Duration>,
) -> anyhow::Result<(String, Value)> {
    let until = limit.and_then(|l| Instant::now().checked_add(l));
    loop {
        let mut params = match what {
            For::Exit => json!({ "for": "exit" }),
            For::Command => json!({ "for": "command" }),
            For::Text(pattern) => json!({ "for": "text", "pattern": pattern }),
            For::Agent => json!({ "for": "agent" }),
        };
        params["pane"] = Value::from(pane);
        if let Some(u) = until {
            let left = u.saturating_duration_since(Instant::now());
            params["timeout"] = Value::from(left.as_secs_f64());
        }
        let call = control_call(&t.socket, "pane.wait", Some(params));
        let got = match crate::runtime()?.block_on(call) {
            Ok(v) => v,
            Err(ConnectError::Rpc(e)) if e.code == codes::NOT_FOUND => {
                return Ok(("closed".into(), Value::Null));
            }
            Err(e) => return Err(crate::explain(t, e)),
        };
        let state = got.get("state").and_then(Value::as_str).unwrap_or_default();
        if state != "needs-input" {
            return Ok((state.to_owned(), got));
        }
        eprintln!("tos: pane {pane} asks for a password: type it there");
    }
}

/// This process ends as the command did. Windows' statuses are larger than
/// what [`ExitCode`] takes.
fn as_its_own(status: Option<i64>) -> ExitCode {
    let Some(status) = status else {
        eprintln!("tos: nothing says how it ended");
        return ExitCode::FAILURE;
    };
    match u8::try_from(status) {
        Ok(s) => ExitCode::from(s),
        Err(_) => std::process::exit(
            i32::try_from(status)
                .or_else(|_| u32::try_from(status).map(u32::cast_signed))
                .unwrap_or(1),
        ),
    }
}

/// Waits, and says with the exit status how it went.
pub(crate) fn wait(
    t: &Target,
    pane: u64,
    what: &For,
    limit: Option<Duration>,
) -> anyhow::Result<ExitCode> {
    let (state, got) = answer(t, pane, what, limit)?;
    Ok(match (state.as_str(), what) {
        ("timeout", _) => {
            eprintln!("tos: the time is up, and pane {pane} goes on");
            ExitCode::from(TIME_UP)
        }
        ("closed", _) => {
            eprintln!("tos: there is no pane {pane} any more");
            ExitCode::from(GONE)
        }
        ("text", _) => {
            println!("{}", got.get("line").and_then(Value::as_str).unwrap_or(""));
            ExitCode::SUCCESS
        }
        (_, For::Text(_)) => {
            eprintln!("tos: the command in pane {pane} has ended without it");
            ExitCode::FAILURE
        }
        (_, For::Agent) => {
            println!("{state}");
            if matches!(state.as_str(), "finished" | "idle") {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        (_, For::Exit | For::Command) => as_its_own(got.get("exit").and_then(Value::as_i64)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_seconds() {
        assert_eq!(seconds("0.5"), Ok(Duration::from_millis(500)));
        assert_eq!(seconds("0"), Ok(Duration::ZERO));
        for bad in ["", "soon", "-1", "nan", "inf"] {
            assert!(seconds(bad).is_err(), "{bad}");
        }
    }
}
