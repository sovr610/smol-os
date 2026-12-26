// SPDX-License-Identifier: GPL-3.0-or-later
//! Every agent this server knows, in one list: TermOS's own, the agent CLIs
//! in panes, the harness's plans and tasks.
//!
//! - Who runs agents writes: a [`Seat`] holds their [`Row`]s, and takes them
//!   away when it is dropped. The list itself keeps nobody alive.
//! - Who shows them reads: a [`Reader`] is woken once when something
//!   changed, and again only after it has looked.
//! - An agent that asks has a [`Question`]. Its id is never used again, and
//!   an [`Answer`] names it: what the user did not see cannot be answered
//!   for them.
//!
//! [`Agents::answer`] is for a person's key or click in a window of TermOS.
//! No control method, plugin, command or MCP tool may lead to it: an agent
//! would then approve itself.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{self, AtomicU64};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::app::AppWaker;
use crate::ids::PaneId;
use crate::redact::{Redactor, title, unseen};

/// The most of a question's text that is kept. Longer ones are cut, and
/// cannot be answered from the list: nobody could read what they allow.
pub const LONGEST: usize = 64 * 1024;

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, atomic::Ordering::Relaxed)
}

/// Names one agent for as long as its writer lists it; never used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(u64);

impl Key {
    /// The key of an agent not listed before.
    pub fn fresh() -> Self {
        Self(next_id())
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

/// Names one question; never used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QuestionId(u64);

/// What kind of agent a row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// TermOS's own agent, in a window.
    Own,
    /// An agent CLI in a pane.
    Cli,
    /// A plan of the harness.
    Plan,
    /// A task of the harness that runs now, and its plan's row.
    Task { plan: Key },
    /// A CLI's session without a terminal.
    Background,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Own => "own",
            Kind::Cli => "cli",
            Kind::Plan => "plan",
            Kind::Task { .. } => "task",
            Kind::Background => "background",
        }
    }

    /// Whose word counts when two writers list the same agent.
    fn rank(self) -> u8 {
        match self {
            Kind::Own => 0,
            Kind::Cli => 1,
            Kind::Plan => 2,
            Kind::Task { .. } => 3,
            Kind::Background => 4,
        }
    }
}

/// What an agent is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// It waits for the user's answer ([`Row::question`]).
    Asks,
    /// Its turn ended with an error the user has not dealt with.
    Failed,
    /// Its turn is over; `seen`: the user has looked.
    Finished { seen: bool },
    /// In the middle of a turn (`progress` in percent, where it says so).
    Working { progress: Option<u8> },
    /// Waits for a message.
    Idle,
    /// It runs, and nothing tells what it does: a CLI without TermOS's hooks.
    Unknown,
}

impl State {
    pub const WORKING: State = State::Working { progress: None };

    pub fn word(self) -> &'static str {
        match self {
            State::Asks => "asking",
            State::Failed => "failed",
            State::Finished { .. } => "finished",
            State::Working { .. } => "working",
            State::Idle => "idle",
            State::Unknown => "running",
        }
    }

    /// Whether there is something for the user to do or to see.
    pub fn wants_you(self) -> bool {
        self.rank() < State::WORKING.rank()
    }

    fn rank(self) -> u8 {
        match self {
            State::Asks => 0,
            State::Failed => 1,
            State::Finished { seen: false } => 2,
            State::Working { .. } => 3,
            State::Finished { seen: true } | State::Idle | State::Unknown => 4,
        }
    }
}

/// Which of two agents comes first: one that asks, one that failed, one that
/// finished unseen, one that works, then the others; of the same, the one
/// that has been so for longest. The list and `agent.waiting` both go by it.
pub fn order(a: (State, Instant), b: (State, Instant)) -> Ordering {
    (a.0.rank(), a.1).cmp(&(b.0.rank(), b.1))
}

/// What a question is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asks {
    /// May it do something?
    Permission,
    /// Something it wants to know.
    Question,
    /// Is this plan right?
    Plan,
    /// Anything else: a model, a passphrase, whether to trust a project.
    Other,
}

impl Asks {
    pub fn word(self) -> &'static str {
        match self {
            Asks::Permission => "permission",
            Asks::Question => "question",
            Asks::Plan => "plan",
            Asks::Other => "other",
        }
    }
}

/// `text` as somebody has to judge it: masked, and with what cannot be seen
/// written out. Line breaks stay. The flag: it was cut.
fn whole(text: &str, mask: impl FnOnce(&Redactor, &str) -> String) -> (String, bool) {
    // Masked first: a key is known by its length.
    let text = mask(&Redactor::new(), text.trim_end());
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if unseen(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
        if out.len() > LONGEST {
            return (out, true);
        }
    }
    (out, false)
}

/// What an agent asks the user. Its texts are masked here, so that no writer
/// can forget to; they are in no `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct Question {
    id: QuestionId,
    kind: Asks,
    text: String,
    more: Vec<(String, String)>,
    cut: bool,
    can_answer: bool,
    until: Option<Instant>,
}

impl Question {
    /// A new question: `text` is all that is asked (a command, not a part of
    /// it).
    pub fn new(kind: Asks, text: &str) -> Self {
        let (text, cut) = whole(text, |r, t| match kind {
            Asks::Permission => r.command(t),
            _ => r.notice(t),
        });
        Self {
            id: QuestionId(next_id()),
            kind,
            text,
            more: Vec::new(),
            cut,
            can_answer: false,
            until: None,
        }
    }

    /// More to know before answering, under a name: "outside the sandbox",
    /// the change to a file, the model's own description.
    #[must_use]
    pub fn with(mut self, label: &str, text: &str) -> Self {
        let (text, cut) = whole(text, Redactor::text);
        self.cut |= cut;
        self.more.push((label.to_owned(), text));
        self
    }

    /// The writer waits for an [`Answer`] (until then, if it does not wait
    /// for ever).
    #[must_use]
    pub fn answerable(mut self, until: Option<Instant>) -> Self {
        self.can_answer = true;
        self.until = until;
        self
    }

    pub fn id(&self) -> QuestionId {
        self.id
    }

    pub fn kind(&self) -> Asks {
        self.kind
    }

    /// All of what is asked, masked, in as many lines as it has.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn more(&self) -> &[(String, String)] {
        &self.more
    }

    /// Something was too long to be kept whole.
    pub fn cut(&self) -> bool {
        self.cut
    }

    /// Whether [`Agents::answer`] can answer it: somebody waits for that,
    /// and all of it is here.
    pub fn can_answer(&self) -> bool {
        self.can_answer && !self.cut
    }

    /// When nobody waits for an answer from here any more.
    pub fn until(&self) -> Option<Instant> {
        self.until
    }
}

impl std::fmt::Debug for Question {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Question")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("can_answer", &self.can_answer())
            .finish_non_exhaustive()
    }
}

/// The user's answer to a permission question: once, for that one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Allow,
    Deny,
}

/// Keeps a key that was meant for something else from answering a question:
/// who types does not stop because a window came forward, or because a
/// question came up in the one they type into.
///
/// A window that answers questions starts it again when the keys come to it
/// and when it draws another question, and asks it at every key.
#[derive(Debug, Clone, Copy)]
pub struct Calm(Instant);

impl Calm {
    /// How long no key may have come, and a question has to have been there.
    pub const TIME: Duration = Duration::from_millis(500);

    pub fn starts(now: Instant) -> Self {
        Self(now)
    }

    /// Whether what comes now can be meant for the question.
    pub fn is_calm(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.0) >= Self::TIME
    }

    /// Any key: whether it may answer. One that comes too soon starts the
    /// time again, so that a sentence cannot answer in its middle, nor a key
    /// that is held down.
    pub fn key(&mut self, now: Instant) -> bool {
        let calm = self.is_calm(now);
        if !calm {
            self.0 = now;
        }
        calm
    }
}

/// What a writer is told to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Answer(QuestionId, Answer),
    /// End the turn (a task, a plan's run).
    Stop(Key),
}

/// Nothing was done: the question has its answer, or was taken back, or the
/// agent is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("that is no longer open")]
pub struct Gone;

/// The pane an agent is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub session: String,
    pub pane: PaneId,
}

/// What an agent has used so far.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Used {
    pub tokens: u64,
    /// US dollars, where the prices are known.
    pub cost: Option<f64>,
}

/// One agent.
#[derive(Clone, PartialEq)]
pub struct Row {
    pub key: Key,
    pub kind: Kind,
    /// Which program: `claude`, `codex`, `gemini`, `termos`, `harness`.
    pub who: String,
    /// The account it runs as; `None`: the default one, or it has none. For
    /// TermOS's own, its profile.
    pub account: Option<String>,
    /// Its conversation's id, by which other writers know it too. For
    /// TermOS's own it names the audit log.
    pub conversation: Option<String>,
    pub place: Option<Place>,
    pub folder: Option<PathBuf>,
    /// Its model, where that is known.
    pub model: String,
    title: String,
    pub state: State,
    /// Since when it is in that state.
    pub since: Instant,
    pub question: Option<Question>,
    pub used: Option<Used>,
    /// Its writer takes [`Agents::stop`] now.
    pub can_stop: bool,
}

impl Row {
    pub fn new(key: Key, kind: Kind, who: &str, state: State, since: Instant) -> Self {
        Self {
            key,
            kind,
            who: who.to_owned(),
            account: None,
            conversation: None,
            place: None,
            folder: None,
            model: String::new(),
            title: String::new(),
            state,
            since,
            question: None,
            used: None,
            can_stop: false,
        }
    }

    /// Who it is, in words: "claude", "TermOS's agent".
    pub fn name(&self) -> &str {
        match self.kind {
            Kind::Own => "TermOS's agent",
            Kind::Plan => "the harness",
            Kind::Cli | Kind::Task { .. } | Kind::Background => &self.who,
        }
    }

    /// Masked, on one line.
    pub fn set_title(&mut self, text: &str) {
        self.title = title(text);
    }

    /// The title of `other`, which is masked already.
    pub fn take_title(&mut self, other: &Row) {
        self.title.clone_from(&other.title);
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// What the control socket may know of it: no title, no text, and no id
    /// of a question or a conversation.
    pub fn for_socket(&self, now: Instant) -> Value {
        let mut v = json!({
            "key": self.key.get(),
            "kind": self.kind.word(),
            "cli": self.who,
            "state": self.state.word(),
            "seconds": now.saturating_duration_since(self.since).as_secs(),
        });
        if let Kind::Task { plan } = self.kind {
            v["plan"] = Value::from(plan.get());
        }
        if let Some(a) = &self.account {
            v["account"] = Value::from(a.as_str());
        }
        if let Some(p) = &self.place {
            v["session"] = Value::from(p.session.as_str());
            v["pane"] = Value::from(p.pane.0);
        }
        if let Some(f) = &self.folder {
            v["folder"] = Value::from(f.display().to_string());
        }
        if let Some(q) = &self.question {
            v["asks"] = Value::from(q.kind.word());
        }
        v
    }

    /// Whether another writer means the same agent. The same conversation in
    /// two accounts is two.
    fn is_same(&self, other: &Row) -> bool {
        if self.kind.rank() == other.kind.rank() || self.who != other.who {
            return false;
        }
        let account = |r: &Row| r.account.clone().unwrap_or_else(|| "default".into());
        match (&self.conversation, &other.conversation) {
            (Some(a), Some(b)) => a == b && account(self) == account(other),
            // A pane has one CLI. The harness's window has many tasks.
            _ => {
                let in_pane = |r: &Row| matches!(r.kind, Kind::Cli | Kind::Background);
                self.place.is_some() && self.place == other.place && in_pane(self) && in_pane(other)
            }
        }
    }

    /// Takes over what only the other writer knows.
    fn fill(&mut self, other: Row) {
        fn or<T>(mine: &mut Option<T>, theirs: Option<T>) {
            if mine.is_none() {
                *mine = theirs;
            }
        }
        or(&mut self.account, other.account);
        or(&mut self.conversation, other.conversation);
        or(&mut self.place, other.place);
        or(&mut self.folder, other.folder);
        or(&mut self.used, other.used);
        if self.state == State::Unknown {
            self.state = other.state;
            self.since = other.since;
            self.question = other.question;
        }
        if self.title.is_empty() {
            self.title = other.title;
        }
        if self.model.is_empty() {
            self.model = other.model;
        }
    }
}

impl std::fmt::Debug for Row {
    // Titles quote what the user typed, and an id opens the conversation.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Row")
            .field("key", &self.key)
            .field("kind", &self.kind)
            .field("who", &self.who)
            .field("account", &self.account)
            .field("place", &self.place)
            .field("state", &self.state)
            .field("question", &self.question)
            .finish_non_exhaustive()
    }
}

/// Tells a writer what the user did; whether it could still be done.
type Acts = dyn Fn(Act) -> bool + Send + Sync;

struct Written {
    seat: u64,
    rows: Vec<Row>,
    acts: Option<Weak<Acts>>,
}

/// A reader's waker, and whether it was used since the reader last looked.
#[derive(Default)]
struct Watch {
    waker: Option<AppWaker>,
    told: bool,
}

struct Inner {
    seats: Vec<Written>,
    readers: Vec<Weak<Mutex<Watch>>>,
    /// Questions answered here whose writers have not moved on yet.
    answered: BTreeSet<QuestionId>,
    /// What readers see: merged and in order.
    list: Arc<[Row]>,
}

impl Inner {
    /// One row for each agent, in order.
    fn merged(&self) -> Vec<Row> {
        let mut all: Vec<Row> = self.seats.iter().flat_map(|s| &s.rows).cloned().collect();
        all.sort_by_key(|r| r.kind.rank());
        let mut out: Vec<Row> = Vec::with_capacity(all.len());
        for row in all {
            match out.iter_mut().find(|r| r.is_same(&row)) {
                Some(r) => r.fill(row),
                None => out.push(row),
            }
        }
        for q in out.iter_mut().filter_map(|r| r.question.as_mut()) {
            q.can_answer &= !self.answered.contains(&q.id);
        }
        out.sort_by(|a, b| {
            order((a.state, a.since), (b.state, b.since)).then_with(|| a.key.cmp(&b.key))
        });
        out
    }

    /// Something was written: whom to wake.
    fn changed(&mut self) -> Vec<AppWaker> {
        let open: BTreeSet<QuestionId> = self
            .seats
            .iter()
            .flat_map(|s| &s.rows)
            .filter_map(|r| r.question.as_ref().map(|q| q.id))
            .collect();
        self.answered.retain(|id| open.contains(id));
        let list = self.merged();
        if list[..] == self.list[..] {
            return Vec::new();
        }
        self.list = list.into();
        let mut wake = Vec::new();
        self.readers.retain(|r| {
            let Some(watch) = r.upgrade() else {
                return false;
            };
            let mut watch = lock(&watch);
            if !watch.told
                && let Some(w) = watch.waker.clone()
            {
                watch.told = true;
                wake.push(w);
            }
            true
        });
        wake
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The list. Clones are the same one.
#[derive(Clone)]
pub struct Agents(Arc<Mutex<Inner>>);

impl Default for Agents {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            seats: Vec::new(),
            readers: Vec::new(),
            answered: BTreeSet::new(),
            list: Arc::new([]),
        })))
    }
}

impl std::fmt::Debug for Agents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agents").finish_non_exhaustive()
    }
}

impl Agents {
    /// Changes the list, then wakes who reads it: nobody is called while it
    /// is locked.
    fn change(&self, f: impl FnOnce(&mut Inner)) {
        let wake = {
            let mut inner = lock(&self.0);
            f(&mut inner);
            inner.changed()
        };
        for w in wake {
            w.wake();
        }
    }

    fn sit(&self, acts: Option<Arc<Acts>>) -> Seat {
        let seat = next_id();
        lock(&self.0).seats.push(Written {
            seat,
            rows: Vec::new(),
            acts: acts.as_ref().map(Arc::downgrade),
        });
        Seat {
            agents: self.clone(),
            seat,
            _acts: acts,
        }
    }

    /// A place for a writer whose agents are only shown.
    pub fn seat(&self) -> Seat {
        self.sit(None)
    }

    /// A place for a writer that does what the user says. `acts` lives as
    /// long as the seat: what it holds must not keep the writer itself
    /// alive. It is called on the reader's thread, so it only passes the
    /// word on, and says whether it could.
    pub fn seat_with(&self, acts: impl Fn(Act) -> bool + Send + Sync + 'static) -> Seat {
        self.sit(Some(Arc::new(acts)))
    }

    /// Every agent once, those that need the user first ([`order`]).
    pub fn rows(&self) -> Arc<[Row]> {
        Arc::clone(&lock(&self.0).list)
    }

    /// A place for a window that shows the list.
    pub fn reader(&self) -> Reader {
        let watch = Arc::new(Mutex::new(Watch::default()));
        lock(&self.0).readers.push(Arc::downgrade(&watch));
        Reader {
            agents: self.clone(),
            watch,
        }
    }

    /// Answers exactly that question, once. Only for a person's key or click
    /// in a window of TermOS that shows it.
    pub fn answer(&self, id: QuestionId, answer: Answer) -> Result<(), Gone> {
        let acts = {
            let mut inner = lock(&self.0);
            if inner.answered.contains(&id) {
                return Err(Gone);
            }
            let now = Instant::now();
            let open = |r: &Row| {
                r.question.as_ref().is_some_and(|q| {
                    q.id == id && q.can_answer() && q.until.is_none_or(|u| now < u)
                })
            };
            let written = inner.seats.iter().find(|s| s.rows.iter().any(open));
            let acts = written
                .and_then(|s| s.acts.as_ref()?.upgrade())
                .ok_or(Gone)?;
            // The first answer counts.
            inner.answered.insert(id);
            acts
        };
        let taken = acts(Act::Answer(id, answer));
        self.change(|_| {});
        if taken { Ok(()) } else { Err(Gone) }
    }

    /// Stops what the agent does, where its row says that this can be done.
    pub fn stop(&self, key: Key) -> Result<(), Gone> {
        let acts = {
            let inner = lock(&self.0);
            let runs = |r: &Row| r.key == key && r.can_stop;
            let written = inner.seats.iter().find(|s| s.rows.iter().any(runs));
            written
                .and_then(|s| s.acts.as_ref()?.upgrade())
                .ok_or(Gone)?
        };
        if acts(Act::Stop(key)) {
            Ok(())
        } else {
            Err(Gone)
        }
    }
}

/// A writer's rows. They go when it is dropped.
pub struct Seat {
    agents: Agents,
    seat: u64,
    /// The list has only a weak reference to it.
    _acts: Option<Arc<Acts>>,
}

impl std::fmt::Debug for Seat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Seat").finish_non_exhaustive()
    }
}

impl Seat {
    /// All agents of this writer, as they are now. The same again changes
    /// nothing and wakes nobody.
    pub fn set(&self, rows: Vec<Row>) {
        let is_new = |s: &Written| s.seat == self.seat && s.rows != rows;
        if !lock(&self.agents.0).seats.iter().any(is_new) {
            return;
        }
        self.agents.change(|inner| {
            if let Some(s) = inner.seats.iter_mut().find(|s| s.seat == self.seat) {
                s.rows = rows;
            }
        });
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.agents
            .change(|inner| inner.seats.retain(|s| s.seat != self.seat));
    }
}

/// A window's view of the list.
pub struct Reader {
    agents: Agents,
    watch: Arc<Mutex<Watch>>,
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader").finish_non_exhaustive()
    }
}

impl Reader {
    /// `waker` is woken when the list changes: once, until [`Reader::rows`]
    /// is called again. A window nobody sees costs one wake at most.
    pub fn on_change(&self, waker: AppWaker) {
        lock(&self.watch).waker = Some(waker);
    }

    /// The list now ([`Agents::rows`]).
    pub fn rows(&self) -> Arc<[Row]> {
        let inner = lock(&self.agents.0);
        lock(&self.watch).told = false;
        Arc::clone(&inner.list)
    }

    /// The list itself, to answer or stop.
    pub fn agents(&self) -> &Agents {
        &self.agents
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: Kind, who: &str, state: State) -> Row {
        Row::new(Key::fresh(), kind, who, state, Instant::now())
    }

    fn at(session: &str, pane: u64) -> Option<Place> {
        Some(Place {
            session: session.into(),
            pane: PaneId(pane),
        })
    }

    /// A reader's waker that counts.
    fn counted(reader: &Reader) -> Arc<AtomicU64> {
        let n = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&n);
        reader.on_change(AppWaker::new(move || {
            c.fetch_add(1, atomic::Ordering::Relaxed);
        }));
        n
    }

    fn count(n: &AtomicU64) -> u64 {
        n.load(atomic::Ordering::Relaxed)
    }

    #[test]
    fn who_needs_the_user_comes_first_and_the_longest_of_them() {
        let start = Instant::now();
        let later = |s| start + Duration::from_secs(s);
        let states = [
            (State::Idle, 0),
            (State::Finished { seen: true }, 1),
            (State::WORKING, 2),
            (State::Finished { seen: false }, 9),
            (State::Asks, 8),
            (State::Failed, 3),
            (State::Asks, 7),
        ];
        let agents = Agents::default();
        let seat = agents.seat();
        seat.set(
            states
                .iter()
                .map(|(s, t)| Row::new(Key::fresh(), Kind::Cli, "claude", *s, later(*t)))
                .collect(),
        );
        let rows = agents.rows();
        let got: Vec<(State, u64)> = rows
            .iter()
            .map(|r| (r.state, (r.since - start).as_secs()))
            .collect();
        assert_eq!(
            got,
            [
                (State::Asks, 7),
                (State::Asks, 8),
                (State::Failed, 3),
                (State::Finished { seen: false }, 9),
                (State::WORKING, 2),
                (State::Idle, 0),
                (State::Finished { seen: true }, 1),
            ]
        );
        assert_eq!(rows.iter().filter(|r| r.state.wants_you()).count(), 4);
    }

    #[test]
    fn a_reader_is_woken_once_until_it_has_looked() {
        let agents = Agents::default();
        let reader = agents.reader();
        let woken = counted(&reader);
        let seat = agents.seat();
        let a = row(Kind::Cli, "claude", State::Idle);
        seat.set(vec![a.clone()]);
        assert_eq!(count(&woken), 1);
        // It never looks (a hidden window): no second wake.
        let mut b = a.clone();
        b.state = State::WORKING;
        seat.set(vec![b.clone()]);
        assert_eq!(count(&woken), 1);
        assert_eq!(reader.rows()[0].state, State::WORKING);
        // Nothing changed: nobody is told.
        seat.set(vec![b.clone()]);
        assert_eq!(count(&woken), 1);
        // What another writer's row hides is no change either.
        b.place = at("main", 1);
        seat.set(vec![b.clone()]);
        reader.rows();
        assert_eq!(count(&woken), 2);
        let other = agents.seat();
        let mut hidden = row(Kind::Background, "claude", State::Idle);
        hidden.place = at("main", 1);
        other.set(vec![hidden]);
        assert_eq!(count(&woken), 2);
        // A writer that goes takes its rows with it.
        drop(other);
        drop(seat);
        assert_eq!(count(&woken), 3);
        assert!(reader.rows().is_empty());
        // And a reader that went is not called.
        drop(reader);
        agents.seat().set(vec![a]);
        assert_eq!(count(&woken), 3);
    }

    /// What was done to a writer's agents.
    type Done = Arc<Mutex<Vec<Act>>>;

    fn doing(agents: &Agents) -> (Seat, Done) {
        let done = Done::default();
        let d = Arc::clone(&done);
        let seat = agents.seat_with(move |act| {
            lock(&d).push(act);
            true
        });
        (seat, done)
    }

    #[test]
    fn an_answer_is_for_one_question_and_once() {
        let agents = Agents::default();
        let (seat, done) = doing(&agents);
        let ask = |text: &str| Question::new(Asks::Permission, text).answerable(None);
        let mut r = row(Kind::Own, "termos", State::Asks);
        let (ls, rm) = (ask("ls"), ask("rm -rf build"));
        r.question = Some(ls.clone());
        seat.set(vec![r.clone()]);
        // It asks something else by the time the user answers.
        r.question = Some(rm.clone());
        seat.set(vec![r.clone()]);
        assert_eq!(agents.answer(ls.id(), Answer::Allow), Err(Gone));
        assert!(lock(&done).is_empty());

        let reader = agents.reader();
        let woken = counted(&reader);
        assert_eq!(agents.answer(rm.id(), Answer::Deny), Ok(()));
        assert_eq!(agents.answer(rm.id(), Answer::Allow), Err(Gone), "once");
        assert_eq!(*lock(&done), [Act::Answer(rm.id(), Answer::Deny)]);
        // The list says so before the writer has moved on, and also when it
        // writes the same question again.
        assert_eq!(count(&woken), 1);
        let answered = |rows: &[Row]| !rows[0].question.as_ref().expect("asks").can_answer();
        assert!(answered(&reader.rows()));
        r.model = "fixture".into();
        seat.set(vec![r.clone()]);
        assert!(answered(&reader.rows()));

        // Nobody waits any more; nobody ever did; not all of it is known.
        let late = ask("late").answerable(Some(Instant::now()));
        let shown = Question::new(Asks::Permission, "only shown");
        let long = ask(&"x".repeat(LONGEST + 1));
        assert!(long.cut() && !long.can_answer());
        for q in [late, shown, long] {
            let id = q.id();
            r.question = Some(q);
            seat.set(vec![r.clone()]);
            assert_eq!(agents.answer(id, Answer::Allow), Err(Gone));
        }
        // The writer is gone.
        let last = ask("last");
        r.question = Some(last.clone());
        seat.set(vec![r]);
        drop(seat);
        assert_eq!(agents.answer(last.id(), Answer::Allow), Err(Gone));
        assert_eq!(lock(&done).len(), 1);
    }

    #[test]
    fn only_what_can_be_stopped_is() {
        let agents = Agents::default();
        let (seat, done) = doing(&agents);
        let mut r = row(Kind::Own, "termos", State::WORKING);
        seat.set(vec![r.clone()]);
        assert_eq!(agents.stop(r.key), Err(Gone));
        r.can_stop = true;
        seat.set(vec![r.clone()]);
        assert_eq!(agents.stop(r.key), Ok(()));
        assert_eq!(agents.stop(Key::fresh()), Err(Gone));
        assert_eq!(*lock(&done), [Act::Stop(r.key)]);
    }

    #[test]
    fn one_agent_of_two_writers_is_one_row() {
        let agents = Agents::default();
        let (panes, others) = (agents.seat(), agents.seat());
        let mut here = row(Kind::Cli, "claude", State::Asks);
        here.conversation = Some("c1".into());
        here.place = at("main", 3);
        let mut listed = row(Kind::Background, "claude", State::WORKING);
        listed.conversation = Some("c1".into());
        listed.account = Some("default".into());
        listed.set_title("Fix the login");
        panes.set(vec![here.clone()]);
        others.set(vec![listed.clone()]);
        let rows = agents.rows();
        assert_eq!(rows.len(), 1, "{rows:?}");
        // The pane's word on what it does; the other knows its title.
        assert_eq!((rows[0].key, rows[0].state), (here.key, State::Asks));
        assert_eq!(rows[0].title(), "Fix the login");

        // Where the pane has no word for it, the other's counts.
        here.state = State::Unknown;
        panes.set(vec![here.clone()]);
        assert_eq!(agents.rows()[0].state, State::WORKING);

        // The same conversation in another account is another agent.
        listed.account = Some("work".into());
        others.set(vec![listed.clone()]);
        assert_eq!(agents.rows().len(), 2);

        // Without a conversation, the pane tells.
        here.conversation = None;
        panes.set(vec![here]);
        listed.place = at("main", 3);
        others.set(vec![listed.clone()]);
        assert_eq!(agents.rows().len(), 1);
        listed.place = at("other", 3);
        others.set(vec![listed]);
        assert_eq!(agents.rows().len(), 2);
    }

    #[test]
    fn the_harness_tasks_in_one_window_stay_apart() {
        let agents = Agents::default();
        let seat = agents.seat();
        let plan = Key::fresh();
        let mut task = row(Kind::Task { plan }, "claude", State::WORKING);
        task.place = at("main", 4);
        let mut second = task.clone();
        second.key = Key::fresh();
        seat.set(vec![task, second]);
        // A session in that window's pane is none of them.
        let mut other = row(Kind::Background, "claude", State::WORKING);
        other.place = at("main", 4);
        let listed = agents.seat();
        listed.set(vec![other]);
        assert_eq!(agents.rows().len(), 3);
    }

    #[test]
    fn keys_answer_only_after_a_rest() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut calm = Calm::starts(start);
        // A sentence goes on for longer than the rest that is asked for.
        for ms in (0..3000).step_by(150) {
            assert!(!calm.key(at(ms)), "{ms}");
        }
        assert!(!calm.is_calm(at(3349)));
        assert!(calm.key(at(3350)));
        // With nothing new to read, the next key needs no rest.
        assert!(calm.key(at(3351)));
    }

    #[test]
    fn a_question_is_whole_masked_and_hides_nothing() {
        let key = format!("ghp_{}", "a1B2c3D4".repeat(5));
        let q = Question::new(
            Asks::Permission,
            &format!("curl -H 'Authorization: token {key}' x\nrm -rf a\u{202e}b\u{1b}[2J\tend\n"),
        )
        .with("network", &format!("host {key}"));
        assert!(!q.text().contains("a1B2") && !q.more()[0].1.contains("a1B2"));
        assert!(q.text().starts_with("curl -H"), "{}", q.text());
        assert!(
            q.text().ends_with("\nrm -rf a\\u{202e}b\\u{1b}[2J    end"),
            "{}",
            q.text()
        );
        assert!(!q.cut());
    }

    #[test]
    fn logs_and_the_socket_see_no_text() {
        let mut r = row(Kind::Cli, "claude", State::Asks);
        r.conversation = Some("the-conversation".into());
        r.set_title("the title");
        r.place = at("main", 7);
        r.question =
            Some(Question::new(Asks::Permission, "the question").with("label", "the reason"));
        let socket = r.for_socket(Instant::now());
        for text in [format!("{r:?}"), socket.to_string()] {
            assert!(!text.contains("the "), "{text}");
            assert!(!text.contains("the-conversation"), "{text}");
        }
        assert_eq!(socket["asks"], "permission");
        assert_eq!(
            (&socket["cli"], &socket["pane"]),
            (&json!("claude"), &json!(7))
        );
        // An id would name the question, or open the conversation.
        let fields: Vec<&String> = socket.as_object().expect("an object").keys().collect();
        assert_eq!(
            fields,
            [
                "asks", "cli", "key", "kind", "pane", "seconds", "session", "state"
            ]
        );
    }
}
