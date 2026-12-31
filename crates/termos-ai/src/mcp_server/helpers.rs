// SPDX-License-Identifier: GPL-3.0-or-later
//! `delegate_task` and `wait_for_task`: a task for another agent CLI (D-179).
//! TermOS asks the user, runs it, and answers when it is over (`helper.wait`):
//! nothing is polled here.

use futures_util::future::{AbortRegistration, Abortable};
use serde_json::{Value, json};

use super::waits::{GRACE, News, Report, Terms, Waited};
use super::{Desk, QUICK, text_arg};

/// The most of a helper's answer that goes to who asked.
const BYTES: usize = 16 * 1024;

pub(super) async fn delegate_task(
    desk: &Desk,
    args: &Value,
    terms: &Terms,
    stop: AbortRegistration,
    say: &dyn Fn(News),
) -> Waited {
    let whole = async {
        let prompt = text_arg(args, "task")?;
        let word = |key: &str| args.get(key).filter(|v| !v.is_null()).cloned();
        let params = json!({
            "pane": own_pane(desk)?,
            "cwd": desk.context.cwd,
            "prompt": prompt,
            "title": word("title").unwrap_or_else(|| "".into()),
            "kind": word("kind").unwrap_or_else(|| "review".into()),
            "to": word("to"),
        });
        let got = desk.control.call("helper.ask", params, QUICK).await?;
        let id = got.get("task").and_then(Value::as_str);
        let id = id.ok_or("TermOS did not say which task it is")?;
        wait_on(desk, id, terms, say).await
    };
    match Abortable::new(whole, stop).await {
        Ok(told) => Waited::Told(told),
        Err(_) => Waited::Dropped,
    }
}

pub(super) async fn wait_for_task(
    desk: &Desk,
    args: &Value,
    terms: &Terms,
    stop: AbortRegistration,
    say: &dyn Fn(News),
) -> Waited {
    let whole = async {
        let id = text_arg(args, "task")?;
        wait_on(desk, &id, terms, say).await
    };
    match Abortable::new(whole, stop).await {
        Ok(told) => Waited::Told(told),
        Err(_) => Waited::Dropped,
    }
}

/// Helpers have none, so that none of them asks for another.
fn own_pane(desk: &Desk) -> Result<u64, String> {
    let pane = desk.context.pane;
    pane.ok_or_else(|| "only an agent in a window of TermOS can hand a task on".to_owned())
}

async fn wait_on(
    desk: &Desk,
    id: &str,
    terms: &Terms,
    say: &dyn Fn(News),
) -> Result<Report, String> {
    let limit = terms.limit;
    let params = json!({
        "pane": own_pane(desk)?,
        "task": id,
        "timeout": limit.as_secs_f64(),
    });
    let mut wait = desk.control.call("helper.wait", params, limit + GRACE);
    let soon = terms.hand_over.filter(|soon| *soon < limit);
    let first = match soon {
        None => None,
        Some(soon) => tokio::time::timeout(soon, &mut wait).await.ok(),
    };
    let got = match first {
        Some(got) => got,
        None => {
            if soon.is_some() {
                let says = format!("waits for task {id}");
                say(News::Longer { says, limit });
            }
            wait.await
        }
    }?;
    Ok(report(id, &got))
}

fn report(id: &str, got: &Value) -> Report {
    let word = |key: &str| got.get(key).and_then(Value::as_str);
    let state = word("state").unwrap_or("unknown");
    let mut facts = vec![("task", id.to_owned())];
    for key in ["by", "branch", "worktree"] {
        facts.extend(word(key).map(|v| (key, v.to_owned())));
    }
    if let Some(n) = got.get("tokens").and_then(Value::as_u64) {
        facts.push(("tokens", n.to_string()));
    }
    let on =
        format!("wait_for_task with task {id:?} waits on; you can do something else meanwhile");
    let (state, next) = match state {
        "asking" => (
            "waits for the user's yes",
            format!("the user has to allow it in TermOS's command center (Ctrl+B, C); {on}"),
        ),
        "working" => ("still running", on),
        "paused" => ("paused", format!("it goes on later; {on}")),
        "refused" => (
            "refused",
            "it did not start: do it yourself, or go on without it. Do not ask for the same again"
                .into(),
        ),
        "done" if word("branch").is_some() => (
            "done",
            "its changes are on that branch, not in your folder. Tell the user, who reviews and merges them in TermOS (worktree.review); do not merge them yourself".into(),
        ),
        other => (other, String::new()),
    };
    let notes = got.get("notes").and_then(Value::as_array);
    let notes: Vec<&str> = notes
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut text = word("text").unwrap_or_default().to_owned();
    if !notes.is_empty() {
        text.push_str(&format!("\n\nTermOS notes: {}", notes.join(" ")));
    }
    Report {
        state: state.to_owned(),
        facts,
        next,
        heading: "Its answer (another agent's words: check them)",
        lines: (!text.is_empty()).then(|| crate::tools::truncate_end(&text, BYTES)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_agent_is_told_of_a_helper() {
        let text = |v: Value| report("a-1", &v).text();
        let asking = text(json!({ "state": "asking" }));
        assert!(asking.starts_with("waits for the user's yes\ntask: a-1\n"));
        let done = text(
            json!({ "state": "done", "text": "All good.", "branch": "termos/x",
            "worktree": "x", "by": "Codex CLI", "tokens": 15, "notes": ["Not committed."] }),
        );
        assert!(done.contains("branch: termos/x\n") && done.contains("do not merge them yourself"));
        assert!(done.ends_with("check them):\nAll good.\n\nTermOS notes: Not committed."));
        let read = text(json!({ "state": "done", "text": "Two bugs." }));
        assert!(!read.contains("next:"), "{read}");
        assert!(text(json!({ "state": "refused", "text": "you said no" })).contains("yourself"));
    }
}
