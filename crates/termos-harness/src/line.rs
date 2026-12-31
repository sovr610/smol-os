// SPDX-License-Identifier: GPL-3.0-or-later
//! The line between the user and an agent at work on a task (M12e, D-176): the
//! user's messages to it, and what it asks for.
//!
//! - **A message** waits here until the agent's program takes it, also while
//!   another one begins with the task.
//! - **A question** is open for a limited time. Then, and where nobody can be
//!   asked, the answer is no. After one that nobody answered the task's later
//!   ones are not put any more: an agent that is refused tries the next way, and
//!   each would wait as long.
//! - **Only a person says yes:** [`Line::reply`] is for the list of agents
//!   (`termos_core::agents`), which takes answers from keys and clicks only.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use termos_core::agents::QuestionId;
use tokio::sync::{Notify, oneshot};

use crate::backends::Progress;
use crate::live::{MessageId, Shown};

/// How a request was settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    Allowed,
    Refused,
    /// The time was over.
    Unanswered,
    /// Nobody was asked: why.
    NotAsked(&'static str),
    /// It is not wanted any more: the agent went on, or ended.
    Withdrawn,
}

impl Settled {
    pub fn is_yes(self) -> bool {
        self == Self::Allowed
    }

    /// What the agent is told.
    pub fn told(self) -> &'static str {
        match self {
            Self::Allowed => "",
            Self::Refused => {
                "The user said no. Do not try it another way: go on without it, and say at the end what is missing."
            }
            Self::Unanswered => {
                "The user is not there to answer. Go on without it, and say at the end what is missing."
            }
            Self::NotAsked(_) | Self::Withdrawn => "This is not allowed here. Go on without it.",
        }
    }
}

/// Later questions of a task are not put.
const NOBODY: &str = "an earlier question of this task was not answered";
const UNSEEN: &str = "it cannot be shown whole, so nobody can say yes to it";
const NEVER: &str = "tasks do not ask ([harness] ask-minutes = 0, or there is no command center)";

#[derive(Default)]
struct State {
    next: MessageId,
    messages: VecDeque<(MessageId, String)>,
    open: Vec<(QuestionId, oneshot::Sender<bool>)>,
    unanswered: bool,
    /// When the oldest open question came, and how long others were open before.
    since: Option<Instant>,
    waited: Duration,
}

struct Inner {
    state: Mutex<State>,
    new: Notify,
    /// No question is open any more.
    none_open: Notify,
    /// How long a question is open; `None`: none is put.
    limit: Option<Duration>,
}

/// One for each task. The clones are the same line.
#[derive(Clone)]
pub struct Line(Arc<Inner>);

/// Messages of the user and questions of an agent: for no log.
impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Line").finish_non_exhaustive()
    }
}

/// Takes a question back when nobody waits for its answer any more.
struct Open<'a> {
    line: &'a Line,
    id: QuestionId,
    show: &'a (dyn Fn(Progress) + Send + Sync),
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        let mut s = self.line.state();
        s.open.retain(|(i, _)| *i != self.id);
        if s.open.is_empty()
            && let Some(since) = s.since.take()
        {
            s.waited += since.elapsed();
            self.line.0.none_open.notify_waiters();
        }
        drop(s);
        (self.show)(Progress::Settled(self.id));
    }
}

impl Line {
    /// `limit`: how long a question is open; `None`: nobody is asked.
    pub fn new(limit: Option<Duration>) -> Self {
        Self(Arc::new(Inner {
            state: Mutex::default(),
            new: Notify::new(),
            none_open: Notify::new(),
            limit: limit.filter(|l| !l.is_zero()),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether questions are put at all.
    pub fn asks(&self) -> bool {
        self.0.limit.is_some()
    }

    /// The user tells the agent something.
    pub fn tell(&self, text: &str) -> MessageId {
        let mut s = self.state();
        s.next += 1;
        let id = s.next;
        s.messages.push_back((id, text.to_owned()));
        // Who writes is there again.
        s.unanswered = false;
        drop(s);
        self.0.new.notify_one();
        id
    }

    /// The next message, when there is one. Can be given up at any time.
    pub async fn message(&self) -> (MessageId, String) {
        loop {
            let new = self.0.new.notified();
            if let Some(m) = self.state().messages.pop_front() {
                return m;
            }
            new.await;
        }
    }

    /// All messages that no program has taken.
    pub fn left(&self) -> Vec<(MessageId, String)> {
        self.state().messages.drain(..).collect()
    }

    /// Gives one back that its program did not come to.
    pub fn give_back(&self, id: MessageId, text: String) {
        let mut s = self.state();
        let at = s.messages.iter().take_while(|(i, _)| *i < id).count();
        s.messages.insert(at, (id, text));
        drop(s);
        self.0.new.notify_one();
    }

    /// The user's answer. Whether that question was open.
    pub fn reply(&self, id: QuestionId, yes: bool) -> bool {
        let mut s = self.state();
        let Some(at) = s.open.iter().position(|(i, _)| *i == id) else {
            return false;
        };
        s.unanswered = false;
        s.open.remove(at).1.send(yes).is_ok()
    }

    /// How long the agent has waited for the user in all: that is not its time.
    pub fn waited(&self) -> Duration {
        let s = self.state();
        s.waited + s.since.map_or(Duration::ZERO, |t| t.elapsed())
    }

    /// Ends as soon as no question is open.
    pub async fn is_answered(&self) {
        loop {
            let none = self.0.none_open.notified();
            tokio::pin!(none);
            // Before the look: what ends in between is not missed.
            none.as_mut().enable();
            if self.state().since.is_none() {
                return;
            }
            none.await;
        }
    }

    /// Puts a question and waits for its answer. When this is dropped, the
    /// question is taken back.
    pub async fn ask(
        &self,
        shown: Option<&Shown>,
        show: &(dyn Fn(Progress) + Send + Sync),
    ) -> Settled {
        let Some(limit) = self.0.limit else {
            return Settled::NotAsked(NEVER);
        };
        let until = Instant::now() + limit;
        let Some(question) = shown.and_then(|s| s.question(Some(until))) else {
            return Settled::NotAsked(UNSEEN);
        };
        let id = question.id();
        let (tx, answer) = oneshot::channel();
        {
            let mut s = self.state();
            if s.unanswered {
                return Settled::NotAsked(NOBODY);
            }
            s.since.get_or_insert_with(Instant::now);
            s.open.push((id, tx));
        }
        let open = Open {
            line: self,
            id,
            show,
        };
        show(Progress::Asks(Box::new(question)));
        let settled = match tokio::time::timeout(limit, answer).await {
            Ok(Ok(true)) => Settled::Allowed,
            Ok(Ok(false)) => Settled::Refused,
            Ok(Err(_)) => Settled::Withdrawn,
            Err(_) => {
                self.state().unanswered = true;
                Settled::Unanswered
            }
        };
        drop(open);
        settled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(text: &str) -> Shown {
        Shown {
            text: text.into(),
            more: Vec::new(),
        }
    }

    type Seen = Arc<Mutex<Vec<Progress>>>;

    fn seen() -> (Seen, impl Fn(Progress) + Send + Sync) {
        let all = Seen::default();
        let s = Arc::clone(&all);
        (all, move |p| s.lock().expect("lock").push(p))
    }

    fn id_of(seen: &Seen, n: usize) -> QuestionId {
        match &seen.lock().expect("lock")[n] {
            Progress::Asks(q) => q.id(),
            p => panic!("{p:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_question_is_answered_once_or_in_time() {
        let line = Line::new(Some(Duration::from_secs(900)));
        let (all, show) = seen();
        for yes in [true, false] {
            let n = all.lock().expect("lock").len();
            let s = shown("cargo add x");
            let (settled, ()) = tokio::join!(line.ask(Some(&s), &show), async {
                tokio::time::sleep(Duration::from_secs(899)).await;
                let id = id_of(&all, n);
                assert!(line.reply(id, yes) && !line.reply(id, !yes));
            });
            assert_eq!(settled.is_yes(), yes);
        }
        let s = shown("curl x");
        assert_eq!(line.ask(Some(&s), &show).await, Settled::Unanswered);
        // The next ones do not wait, until the user says something.
        let next = line.ask(Some(&s), &show).await;
        assert_eq!(next, Settled::NotAsked(NOBODY));
        line.tell("I am back");
        assert_eq!(line.ask(Some(&s), &show).await, Settled::Unanswered);
        let all = all.lock().expect("lock");
        let settled = all.iter().filter(|p| matches!(p, Progress::Settled(_)));
        assert_eq!((settled.count(), all.len()), (4, 8), "each goes away again");
    }

    #[tokio::test]
    async fn what_nobody_can_judge_is_refused() {
        let (all, show) = seen();
        let line = Line::new(Some(Duration::from_secs(9)));
        assert_eq!(line.ask(None, &show).await, Settled::NotAsked(UNSEEN));
        let long = shown(&"x".repeat(termos_core::agents::LONGEST + 1));
        assert_eq!(
            line.ask(Some(&long), &show).await,
            Settled::NotAsked(UNSEEN)
        );
        let never = Line::new(Some(Duration::ZERO));
        assert_eq!(
            never.ask(Some(&shown("ls")), &show).await,
            Settled::NotAsked(NEVER)
        );
        assert!(all.lock().expect("lock").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn whoever_waits_for_an_answer_is_told_when_there_is_none_open() {
        let line = Line::new(Some(Duration::from_secs(60)));
        line.is_answered().await;
        let (_, show) = seen();
        let s = shown("ls");
        let began = tokio::time::Instant::now();
        let (_, ()) = tokio::join!(line.ask(Some(&s), &show), async {
            tokio::task::yield_now().await;
            line.is_answered().await;
            assert_eq!(began.elapsed(), Duration::from_secs(60));
        });
    }

    #[tokio::test]
    async fn messages_keep_their_order() {
        let line = Line::new(None);
        let (one, two) = (line.tell("one"), line.tell("two"));
        let first = line.message().await;
        assert_eq!(first, (one, "one".into()));
        line.give_back(first.0, first.1);
        assert_eq!(line.left(), [(one, "one".into()), (two, "two".into())]);
    }
}
