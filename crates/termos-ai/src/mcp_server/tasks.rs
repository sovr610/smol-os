// SPDX-License-Identifier: GPL-3.0-or-later
//! Tool calls whose result is fetched later (the MCP extension
//! `io.modelcontextprotocol/tasks`): the client gets an id at once and asks
//! with it until the result is there.

use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde_json::{Value, json};

/// How long a result can be fetched after the longest time its call may take.
const KEPT: Duration = Duration::from_secs(10 * 60);
/// The most results that are kept: the oldest goes first.
const MOST: usize = 64;
/// How soon to ask again: rarer the longer it takes, so that the last wait is
/// short beside the whole.
const SOONEST: Duration = Duration::from_millis(500);
const RAREST: Duration = Duration::from_secs(5);

enum State {
    Working,
    Completed(Value),
    Cancelled,
}

struct Task {
    /// Whoever knows it gets the result: it cannot be guessed.
    id: String,
    began: Instant,
    created: Timestamp,
    updated: Timestamp,
    ttl: Duration,
    says: String,
    state: State,
}

impl Task {
    fn describe(&self, now: Instant) -> Value {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let ask_again = (now.saturating_duration_since(self.began) / 10).clamp(SOONEST, RAREST);
        let mut task = json!({
            "taskId": self.id,
            "status": match self.state {
                State::Working => "working",
                State::Completed(_) => "completed",
                State::Cancelled => "cancelled",
            },
            "statusMessage": self.says,
            "createdAt": self.created.to_string(),
            "lastUpdatedAt": self.updated.to_string(),
            "ttlMs": ms(self.ttl),
            "pollIntervalMs": ms(ask_again),
        });
        if let State::Completed(result) = &self.state {
            task["result"] = result.clone();
        }
        task
    }
}

/// The tasks of a connection, oldest first.
#[derive(Default)]
pub(super) struct Tasks(Vec<Task>);

impl Tasks {
    /// A new task for a call that takes `longest` at most: its id, and what
    /// the call is answered with. `None`: the system gives no random numbers.
    pub(super) fn begin(
        &mut self,
        says: String,
        longest: Duration,
        now: Instant,
    ) -> Option<(String, Value)> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).ok()?;
        let id: String = random.iter().map(|b| format!("{b:02x}")).collect();
        self.forget(now);
        if self.0.len() >= MOST
            && let Some(i) = self
                .0
                .iter()
                .position(|t| !matches!(t.state, State::Working))
        {
            self.0.remove(i);
        }
        let at = Timestamp::now();
        let task = Task {
            id: id.clone(),
            began: now,
            created: at,
            updated: at,
            ttl: longest + KEPT,
            says,
            state: State::Working,
        };
        let mut said = task.describe(now);
        said["resultType"] = Value::from("task");
        self.0.push(task);
        Some((id, said))
    }

    fn working(&mut self, id: &str) -> Option<&mut Task> {
        self.0
            .iter_mut()
            .find(|t| t.id == id && matches!(t.state, State::Working))
    }

    pub(super) fn complete(&mut self, id: &str, result: Value) {
        if let Some(t) = self.working(id) {
            t.state = State::Completed(result);
            t.updated = Timestamp::now();
        }
    }

    pub(super) fn cancel(&mut self, id: &str) {
        if let Some(t) = self.working(id) {
            t.state = State::Cancelled;
            t.updated = Timestamp::now();
        }
    }

    /// How a task stands; `None`: there is none, or none any more.
    pub(super) fn get(&mut self, id: &str, now: Instant) -> Option<Value> {
        self.forget(now);
        self.0.iter().find(|t| t.id == id).map(|t| t.describe(now))
    }

    fn forget(&mut self, now: Instant) {
        self.0
            .retain(|t| now.saturating_duration_since(t.began) < t.ttl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn begin(tasks: &mut Tasks, now: Instant) -> String {
        let began = tasks.begin("runs in pane 7".into(), HOUR, now);
        began.expect("random numbers").0
    }

    #[test]
    fn a_task_goes_through_its_states() {
        let now = Instant::now();
        let mut tasks = Tasks::default();
        let (id, said) = tasks
            .begin("runs in pane 7".into(), HOUR, now)
            .expect("random numbers");
        assert_eq!(said["resultType"], "task");
        assert_eq!(
            (&said["taskId"], &said["status"]),
            (&json!(id), &json!("working"))
        );
        assert_eq!(said["ttlMs"], 70 * 60 * 1000);
        assert!(said["createdAt"].as_str().is_some_and(|t| t.ends_with('Z')));
        let got = tasks.get(&id, now).expect("there");
        assert!(got.get("resultType").is_none() && got.get("result").is_none());
        assert_eq!(got["statusMessage"], "runs in pane 7");

        tasks.complete(&id, json!({ "isError": false }));
        // The end is the end.
        tasks.cancel(&id);
        let got = tasks.get(&id, now).expect("there");
        assert_eq!(got["status"], "completed");
        assert_eq!(got["result"], json!({ "isError": false }));

        let other = begin(&mut tasks, now);
        assert!(other != id && other.len() == 32, "{other}");
        tasks.cancel(&other);
        tasks.complete(&other, json!({}));
        let got = tasks.get(&other, now).expect("there");
        assert_eq!(got["status"], "cancelled");
        assert!(got.get("result").is_none());
        assert!(tasks.get("7", now).is_none());
    }

    #[test]
    fn a_task_is_asked_for_ever_more_rarely() {
        let now = Instant::now();
        let mut tasks = Tasks::default();
        let id = begin(&mut tasks, now);
        let mut after = |secs| {
            let later = now + Duration::from_secs(secs);
            tasks.get(&id, later).expect("there")["pollIntervalMs"].clone()
        };
        assert_eq!([after(0), after(20), after(600)], [500, 2000, 5000]);
    }

    #[test]
    fn results_are_kept_for_a_time_and_not_too_many() {
        let now = Instant::now();
        let mut tasks = Tasks::default();
        let working = begin(&mut tasks, now);
        let first = begin(&mut tasks, now);
        tasks.complete(&first, json!({}));
        for _ in 0..MOST - 2 {
            let id = begin(&mut tasks, now);
            tasks.complete(&id, json!({}));
        }
        assert!(tasks.get(&first, now).is_some());
        begin(&mut tasks, now);
        assert_eq!(tasks.0.len(), MOST);
        assert!(tasks.get(&first, now).is_none(), "the oldest result");
        assert!(
            tasks.get(&working, now).is_some(),
            "not a call that goes on"
        );
        let late = now + HOUR + KEPT;
        assert!(tasks.get(&working, late - SOONEST).is_some());
        assert!(tasks.get(&working, late).is_none());
        assert!(tasks.0.is_empty());
    }
}
