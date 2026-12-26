// SPDX-License-Identifier: GPL-3.0-or-later
//! Claude Code's sessions in the background, in the list of agents.
//!
//! `claude agents --json` prints them. It is asked once for each account when
//! the window comes on the screen, and again when the user says so (`r`):
//! every time a large program starts for it. Claude Code calls this a
//! preview, so whatever goes wrong is one quiet line.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde::Deserialize;
use termos_core::agents::{Act, Agents, Asks, Key, Kind, Question, Row, Seat, State};
use termos_core::app::AppWaker;
use termos_devkit::cli_agents::output_within;

/// How long one account's `claude` may take.
const LIMIT: Duration = Duration::from_secs(20);

/// The way to Claude Code. The binary gives it: accounts and programs are its
/// business.
pub trait Sessions: Send + Sync {
    /// Each account, and its `claude` with everything but arguments. Empty
    /// where there is none that is known to list its sessions.
    fn accounts(&self) -> Vec<(String, Command)>;
    /// The program and arguments that show the session `id` of `account` in a
    /// terminal.
    fn attach(&self, account: &str, id: &str) -> Vec<String>;
}

/// One session, as `claude agents --json` has it. What is not there, or is
/// another word than these, is no error: it is a preview.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(default, rename_all = "camelCase")]
struct Listed {
    kind: String,
    /// Its short name, for `claude attach` and `stop`.
    id: Option<String>,
    session_id: Option<String>,
    pid: Option<u32>,
    cwd: Option<PathBuf>,
    name: Option<String>,
    /// `working`, `blocked`, `done`, `failed`, `stopped`.
    state: Option<String>,
    /// Of its process: `busy`, `waiting`, `idle`.
    status: Option<String>,
    waiting_for: Option<String>,
}

impl Listed {
    fn state(&self) -> State {
        let waits = self.status.as_deref() == Some("waiting");
        match self.state.as_deref() {
            Some("blocked") => State::Asks,
            _ if waits => State::Asks,
            Some("working") => State::WORKING,
            Some("failed") => State::Failed,
            // Whether the user has seen its end is not known here.
            Some("done") => State::Finished { seen: true },
            Some("stopped") => State::Idle,
            _ => match self.status.as_deref() {
                Some("busy") => State::WORKING,
                Some("idle") => State::Idle,
                _ => State::Unknown,
            },
        }
    }

    fn question(&self) -> Option<Question> {
        let what = self.waiting_for.as_deref().unwrap_or("an answer");
        let kind = match what {
            "permission prompt" | "sandbox request" => Asks::Permission,
            _ => Asks::Question,
        };
        (self.state() == State::Asks).then(|| Question::new(kind, &format!("waits for: {what}")))
    }
}

/// An id that can stand on a command line: nothing that is an option.
fn is_id(id: &str) -> bool {
    let of_id = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    !id.is_empty() && id.len() <= 64 && !id.starts_with('-') && id.chars().all(of_id)
}

/// The sessions in the background. Those in a terminal are not among them:
/// the ones in TermOS's panes are in the list already, and to the others it
/// has no way.
fn parse(text: &str) -> Option<Vec<Listed>> {
    let all: Vec<serde_json::Value> = serde_json::from_str(text).ok()?;
    let read = all
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok());
    Some(read.filter(|l: &Listed| l.kind == "background").collect())
}

/// What is known of a session from one look to the next.
#[derive(Clone)]
struct Known {
    key: Key,
    state: State,
    since: Instant,
    account: String,
    id: Option<String>,
    question: Option<Question>,
}

/// What the last look has found.
#[derive(Default)]
struct Found {
    /// By account and conversation.
    known: BTreeMap<(String, String), Known>,
    looking: bool,
    when: Option<i64>,
    /// The accounts that did not say.
    failed: Vec<String>,
    waker: Option<AppWaker>,
}

struct Shared {
    sessions: Option<Arc<dyn Sessions>>,
    found: Mutex<Found>,
    /// The window's place in the list. `None` until it is made.
    seat: Mutex<Option<Seat>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The sessions, for as long as the window is there.
pub(crate) struct Background(Arc<Shared>);

/// What the window says of the last look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Look {
    /// There is nobody to ask.
    Never,
    Running,
    /// When (Unix seconds), and which accounts did not say.
    Done(i64, Vec<String>),
}

impl Background {
    pub(crate) fn new(agents: &Agents, sessions: Option<Arc<dyn Sessions>>) -> Self {
        let shared = Arc::new(Shared {
            sessions,
            found: Mutex::default(),
            seat: Mutex::new(None),
        });
        let to = Arc::downgrade(&shared);
        let seat = agents.seat_with(move |act| match (act, to.upgrade()) {
            (Act::Stop(key), Some(shared)) => stop(&shared, key),
            // None of their questions is answered by what this one writes.
            _ => false,
        });
        *lock(&shared.seat) = Some(seat);
        Self(shared)
    }

    pub(crate) fn set_waker(&self, waker: AppWaker) {
        lock(&self.0.found).waker = Some(waker);
    }

    pub(crate) fn last(&self) -> Look {
        let found = lock(&self.0.found);
        match found.when {
            _ if self.0.sessions.is_none() => Look::Never,
            _ if found.looking => Look::Running,
            Some(when) => Look::Done(when, found.failed.clone()),
            None => Look::Never,
        }
    }

    /// Asks every account, unless that is being done.
    pub(crate) fn look(&self) {
        if self.0.sessions.is_none() || std::mem::replace(&mut lock(&self.0.found).looking, true) {
            return;
        }
        let to = Arc::downgrade(&self.0);
        let spawned = std::thread::Builder::new()
            .name("background-agents".into())
            .spawn(move || look(&to));
        if spawned.is_err() {
            lock(&self.0.found).looking = false;
        }
    }

    /// What shows the session of a row in a terminal. The row can be of who
    /// heard its hook, so its conversation counts too.
    pub(crate) fn attach(&self, row: &Row) -> Option<Vec<String>> {
        let found = lock(&self.0.found);
        let at = (row.account.clone()).zip(row.conversation.clone());
        let by_name = at.and_then(|at| found.known.get(&at));
        let known = by_name.or_else(|| found.known.values().find(|k| k.key == row.key))?;
        let sessions = self.0.sessions.as_ref()?;
        Some(sessions.attach(&known.account, known.id.as_ref()?))
    }
}

/// One look, on a thread of its own. It keeps neither the window nor its rows.
fn look(to: &Weak<Shared>) {
    let sessions = to.upgrade().and_then(|s| s.sessions.clone());
    let accounts = sessions.map(|s| s.accounts()).unwrap_or_default();
    let is_there = !accounts.is_empty();
    let mut rows = Vec::new();
    let mut now_known = BTreeMap::new();
    let mut failed = Vec::new();
    for (account, mut command) in accounts {
        command.args(["agents", "--json"]);
        let out = output_within(command, LIMIT);
        let said = out.ok().filter(|o| o.status.success());
        let listed = said.and_then(|o| parse(&String::from_utf8_lossy(&o.stdout)));
        let Some(shared) = to.upgrade() else {
            return;
        };
        let Some(listed) = listed else {
            tracing::debug!("claude agents --json: no list for the account {account}");
            failed.push(account);
            continue;
        };
        let found = lock(&shared.found);
        for l in listed {
            let id = l.id.clone().filter(|id| is_id(id));
            let Some(name) = l.session_id.clone().or_else(|| id.clone()) else {
                continue;
            };
            let at = (account.clone(), name);
            let state = l.state();
            let before = found.known.get(&at);
            let mut known = Known {
                key: before.map_or_else(Key::fresh, |k| k.key),
                state,
                since: Instant::now(),
                account: account.clone(),
                id,
                question: l.question(),
            };
            if let Some(b) = before.filter(|b| b.state == state) {
                known.since = b.since;
                let text = |q: &Option<Question>| q.as_ref().map(|q| q.text().to_owned());
                if text(&b.question) == text(&known.question) {
                    known.question.clone_from(&b.question);
                }
            }
            let mut row = Row::new(known.key, Kind::Background, "claude", state, known.since);
            row.account = Some(account.clone());
            row.conversation.clone_from(&l.session_id);
            row.pid = l.pid;
            row.folder.clone_from(&l.cwd);
            row.question.clone_from(&known.question);
            row.can_stop = known.id.is_some() && matches!(state, State::Asks | State::WORKING);
            row.set_title(l.name.as_deref().unwrap_or_default());
            rows.push(row);
            now_known.insert(at, known);
        }
    }
    let Some(shared) = to.upgrade() else {
        return;
    };
    if let Some(seat) = &*lock(&shared.seat) {
        seat.set(rows);
    }
    let mut found = lock(&shared.found);
    found.known = now_known;
    found.failed = failed;
    found.when = is_there.then(termos_core::journal::now);
    found.looking = false;
    let waker = found.waker.clone();
    drop(found);
    if let Some(w) = waker {
        w.wake();
    }
}

/// Ends a session (`claude stop`), then looks again. Whether it was begun.
fn stop(shared: &Arc<Shared>, key: Key) -> bool {
    let (Some(sessions), Some(known)) = (&shared.sessions, {
        let found = lock(&shared.found);
        found.known.values().find(|k| k.key == key).cloned()
    }) else {
        return false;
    };
    let Some(id) = known.id else {
        return false;
    };
    let sessions = Arc::clone(sessions);
    let to = Arc::downgrade(shared);
    let ends = move || {
        let accounts = sessions.accounts();
        let own = accounts.into_iter().find(|(a, _)| *a == known.account);
        if let Some((_, mut command)) = own {
            command.args(["stop", &id]);
            if let Err(e) = output_within(command, LIMIT) {
                tracing::warn!("claude stop: {e}");
            }
        }
        if let Some(shared) = to.upgrade() {
            Background(shared).look();
        }
    };
    std::thread::Builder::new()
        .name("background-agents".into())
        .spawn(ends)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"[
        {"kind":"interactive","pid":10,"sessionId":"c0","status":"busy","cwd":"/w/app","startedAt":1},
        {"kind":"background","id":"ab12","sessionId":"b1","name":"Fix the login","cwd":"/w/app",
         "state":"blocked","status":"waiting","waitingFor":"permission prompt","pid":11,"startedAt":2},
        {"kind":"background","id":"cd34","sessionId":"b2","name":"Add retries","state":"working","new":[1]},
        {"kind":"background","id":"--all","sessionId":"b3","state":"working"},
        {"kind":"background","state":"done"},
        {"kind":"background","sessionId":7},
        "something else"
    ]"#;

    #[test]
    fn the_list_is_read_as_far_as_it_is_known() {
        let listed = parse(LIST).expect("a list");
        let states: Vec<State> = listed.iter().map(Listed::state).collect();
        assert_eq!(
            states,
            [
                State::Asks,
                State::WORKING,
                State::WORKING,
                State::Finished { seen: true }
            ]
        );
        let asks = listed[0].question().expect("a question");
        assert_eq!(asks.text(), "waits for: permission prompt");
        assert!(!asks.can_answer());
        assert_eq!(parse("[]"), Some(Vec::new()));
        for not_a_list in ["", "{}", "Error: agent view is off"] {
            assert_eq!(parse(not_a_list), None);
        }
        assert!(is_id("ab12-3_x") && !is_id("--all") && !is_id("a b") && !is_id(""));
        let of = |status: &str| Listed {
            status: Some(status.into()),
            ..Listed::default()
        };
        assert_eq!(of("idle").state(), State::Idle);
        assert_eq!(of("busy").state(), State::WORKING);
        assert_eq!(of("sleeping").state(), State::Unknown);
    }

    #[cfg(unix)]
    mod with_a_stand_in {
        use super::*;
        use std::path::Path;

        /// A `claude` of the account `work` that says what is in a file and
        /// writes down how it was called; the account `home` has a broken one.
        struct StandIn(PathBuf);

        impl Sessions for StandIn {
            fn accounts(&self) -> Vec<(String, Command)> {
                let program = |line: &str| {
                    let mut c = Command::new("sh");
                    c.args(["-c", line, "claude"]).current_dir(&self.0);
                    c
                };
                vec![
                    (
                        "home".into(),
                        program("echo 'agent view is off' >&2; exit 1"),
                    ),
                    (
                        "work".into(),
                        program("echo \"$@\" >> calls; [ $1 = stop ] || cat list"),
                    ),
                ]
            }
            fn attach(&self, account: &str, id: &str) -> Vec<String> {
                vec!["claude".into(), account.into(), id.into()]
            }
        }

        fn until(what: &str, done: impl Fn() -> bool) {
            let start = Instant::now();
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(30), "no {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn calls(dir: &Path) -> Vec<String> {
            let text = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
            text.lines().map(str::to_owned).collect()
        }

        #[test]
        fn sessions_are_listed_shown_and_stopped() {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join("list"), LIST).expect("write");
            let agents = Agents::default();
            let sessions = Arc::new(StandIn(dir.path().to_owned()));
            let background = Background::new(&agents, Some(sessions));
            assert_eq!(background.last(), Look::Never);
            assert!(calls(dir.path()).is_empty(), "not before the window shows");
            background.look();
            until("list", || matches!(background.last(), Look::Done(..)));
            let Look::Done(_, failed) = background.last() else {
                panic!("done");
            };
            assert_eq!(failed, ["home"]);
            let rows = agents.rows();
            let titles: Vec<&str> = rows.iter().map(Row::title).collect();
            assert_eq!(titles, ["Fix the login", "Add retries", ""]);
            assert!(rows.iter().all(|r| r.kind == Kind::Background));
            assert_eq!(rows[0].account.as_deref(), Some("work"));
            assert_eq!(rows[0].pid, Some(11));
            assert_eq!(
                background.attach(&rows[0]),
                Some(vec!["claude".into(), "work".into(), "ab12".into()])
            );
            // What would be an option is no id.
            assert_eq!(background.attach(&rows[2]), None);
            assert!(agents.stop(rows[2].key).is_err());
            // Another writer's row of the same session.
            let mut heard = rows[0].clone();
            heard.key = Key::fresh();
            assert!(background.attach(&heard).is_some());

            // The same again is the same row, since when it was.
            background.look();
            until("second look", || {
                calls(dir.path()).len() == 2 && background.last() != Look::Running
            });
            assert_eq!(agents.rows(), rows);

            assert_eq!(agents.stop(rows[1].key), Ok(()));
            until("third look", || {
                calls(dir.path()).len() == 4 && background.last() != Look::Running
            });
            assert_eq!(
                calls(dir.path()),
                [
                    "agents --json",
                    "agents --json",
                    "stop cd34",
                    "agents --json"
                ]
            );
            // The window closes: they are gone from the list.
            drop(background);
            until("empty list", || agents.rows().is_empty());
        }
    }
}
