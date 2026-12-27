// SPDX-License-Identifier: GPL-3.0-or-later
//! Following a pull request (M14g, D-157): what is remembered of it, and what
//! is new enough to tell the user.
//!
//! `termos pr follow` asks the forge, gives each answer to
//! [`Following::step`], keeps the [`Record`] where the review window reads it
//! ([`Follows`]), and tells the user. Nothing here waits, asks or tells by
//! itself, and the time is given, so that tests need none.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use termos_core::redact::Redactor;
use termos_core::runs::RunLogs;

use crate::follow_words as words;
use crate::forge::look::{Check, Look, Stand, State, Verdict};
use crate::forge::tool::{Ask, Trouble};
use crate::forge::{Pull, logs};
use crate::lock;

/// Milliseconds.
const MINUTE: i64 = 60_000;
/// Between two looks, in minutes: while checks run, afterwards, and after
/// errors at the longest.
const RUNNING: i64 = 1;
const QUIET: i64 = 5;
const LONGEST: i64 = 15;
/// For so long a new commit without checks is one that has none *yet*.
const YET: i64 = 3;
/// So long after the first failure it is told, though others still run: a
/// check can wait for ever.
const PATIENCE: i64 = 10;
/// With fewer requests left this hour the user's other tools go first.
const SPARE: u32 = 500;
/// The logs read for one commit: only so many runs are kept.
const LOGS: usize = 8;
/// How often one is asked for.
const TRIES: u8 = 3;
/// The comments and sent things that are remembered. Of comments all that
/// are still there.
const KNOWN: usize = 4000;
/// A file larger than this is not TermOS's.
const MAX_FILE: u64 = 16 * 1024 * 1024;

/// What the user knows already of the commit that is looked at.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Told {
    /// The checks whose failure was told last: the name, and which run of it.
    failed: Vec<(String, String)>,
    passed: bool,
    /// That there is no result, and why.
    other: bool,
    /// When the first one failed, and when all had passed for the first time.
    failed_at: Option<i64>,
    passed_at: Option<i64>,
    /// The pipeline of the commit before.
    old_pipeline: Option<u64>,
}

/// What is known of the pull request of a checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub pull: Pull,
    /// The last answer, and when that was (Unix milliseconds, as all here).
    pub look: Option<Look>,
    pub at: i64,
    /// Since when its commit is the newest one.
    pub since: i64,
    /// Until when it is followed.
    pub until: Option<i64>,
    /// Why it is not followed any more.
    pub ended: Option<String>,
    /// Why there was no answer the last time.
    pub trouble: Option<String>,
    told: Told,
    /// The comments that are not new.
    known: Vec<String>,
}

impl Record {
    pub fn new(pull: Pull) -> Self {
        Self {
            pull,
            look: None,
            at: 0,
            since: 0,
            until: None,
            ended: None,
            trouble: None,
            told: Told::default(),
            known: Vec::new(),
        }
    }

    /// Whether it is about the worktree that was made at `created` (Unix
    /// seconds). One that is gone can have had the same folder.
    pub fn is_of(&self, created: u64) -> bool {
        u64::try_from(self.at.max(self.since) / 1000).is_ok_and(|at| at >= created)
    }

    /// How its checks stand, all in all, at the time `now`.
    pub fn whole(&self, now: i64) -> Option<Whole> {
        let look = self.look.as_ref()?;
        Some(whole(look, now - self.since < YET * MINUTE))
    }
}

/// How the checks of a commit stand, all in all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whole {
    /// Some have failed; others can still run.
    Failed,
    Running,
    /// They wait for a person.
    Person,
    /// Some were cancelled, or say something TermOS does not know.
    Unsure,
    Passed,
    /// All were skipped.
    Nothing,
    /// There are none.
    None,
    /// They could not be read.
    Unread,
}

/// `new`: the commit has just been pushed, so its checks may still come.
fn whole(look: &Look, new: bool) -> Whole {
    let Ok(checks) = &look.checks else {
        return Whole::Unread;
    };
    let any = |of: &[Stand]| checks.iter().any(|c| of.contains(&c.stand));
    if checks.is_empty() {
        return if new { Whole::Running } else { Whole::None };
    }
    if any(&[Stand::Failed]) {
        Whole::Failed
    } else if any(&[Stand::Running]) {
        Whole::Running
    } else if any(&[Stand::Person]) {
        Whole::Person
    } else if any(&[Stand::Cancelled, Stand::Unknown]) {
        Whole::Unsure
    } else if any(&[Stand::Passed, Stand::Allowed]) {
        Whole::Passed
    } else {
        Whole::Nothing
    }
}

/// Something the user should know, without the pull request's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tell {
    Failed(String),
    Passed(String),
    /// Comments, verdicts, and that there is no result.
    News(String),
    /// There is a new commit. It is not worth a notification: the user, or
    /// their agent, pushed it.
    Head(String),
    /// It is not followed any more.
    Over(String),
}

/// A pull request that is followed.
#[derive(Debug)]
pub struct Following {
    pub record: Record,
    /// How often in a row there was no answer.
    troubles: u32,
    /// From when on the forge answers again.
    limited: Option<i64>,
    /// When the last answer was taken.
    last: Option<i64>,
    /// How often each log was asked for.
    tries: HashMap<String, u8>,
    /// How long a minute is: tests have none to wait.
    minute: i64,
}

impl Following {
    /// Goes on with what is known, until the time `until`. Who asks for it
    /// anew is told how the checks stand, whatever was told before.
    pub fn new(mut record: Record, until: Option<i64>) -> Self {
        record.until = until;
        record.told = Told {
            old_pipeline: record.told.old_pipeline,
            ..Told::default()
        };
        record.ended = None;
        record.trouble = None;
        Self {
            record,
            troubles: 0,
            limited: None,
            last: None,
            tries: HashMap::new(),
            minute: MINUTE,
        }
    }

    /// With minutes of so many milliseconds.
    pub fn with_minutes_of(mut self, ms: i64) -> Self {
        self.minute = ms.clamp(1, MINUTE);
        self
    }

    fn end(&mut self, why: String, tell: &mut Vec<Tell>) {
        tell.push(Tell::Over(why.clone()));
        self.record.ended = Some(why);
    }

    fn whole(&self, now: i64) -> Option<Whole> {
        let look = self.record.look.as_ref()?;
        Some(whole(look, now - self.record.since < YET * self.minute))
    }

    /// The clock can be set back, as when a computer gets the right time
    /// after its start: what was counted from goes back with it, or nothing
    /// would ever be over.
    fn follow_clock(&mut self, now: i64) {
        let r = &mut self.record;
        if let Some(back) = self.last.map(|l| l - now).filter(|b| *b > 0) {
            let times = [&mut r.until, &mut r.told.failed_at, &mut r.told.passed_at];
            for at in times.into_iter().flatten().chain([&mut r.since]) {
                *at = at.saturating_sub(back);
            }
        }
        // Of an earlier time that it was followed.
        r.since = r.since.min(now);
        self.last = Some(now);
    }

    /// Takes the next answer: what to tell the user of it.
    pub fn step(&mut self, found: Result<Look, Trouble>, now: i64) -> Vec<Tell> {
        self.follow_clock(now);
        let mut tell = Vec::new();
        match found {
            Ok(look) => {
                self.troubles = 0;
                self.limited = None;
                self.record.trouble = None;
                self.take(look, now, &mut tell);
            }
            Err(t) => {
                self.troubles += 1;
                self.limited = match t {
                    Trouble::Limited(at) => at,
                    _ => None,
                };
                let place = &self.record.pull.place;
                let says = t.says(place.kind, &place.host);
                self.record.trouble = Some(says.clone());
                if t.is_final() {
                    self.end(says, &mut tell);
                }
            }
        }
        if self.record.ended.is_none() && self.record.until.is_some_and(|u| now >= u) {
            self.end("the time is up".into(), &mut tell);
        }
        tell
    }

    fn take(&mut self, mut look: Look, now: i64, tell: &mut Vec<Tell>) {
        let r = &mut self.record;
        let before = r.look.take();
        match &before {
            Some(b) if b.head == look.head => {
                // Read already: a job's log does not change.
                for c in look.checks.iter_mut().flatten() {
                    let same = |o: &&Check| o.run_id() == c.run_id() && o.name == c.name;
                    c.log = b.checks().iter().find(same).and_then(|o| o.log.clone());
                }
            }
            Some(b) => {
                tell.push(Tell::Head(format!(
                    "a new commit, {}: its checks begin anew",
                    words::short(&look.head)
                )));
                r.told = Told {
                    old_pipeline: b.pipeline.or(r.told.old_pipeline),
                    ..Told::default()
                };
                r.since = now;
                self.tries.clear();
            }
            None => r.since = now,
        }
        // For a moment GitLab still names the one of the commit before.
        if look.pipeline.is_some() && look.pipeline == r.told.old_pipeline {
            look.pipeline = None;
            look.checks = Ok(Vec::new());
        }
        news(r, before.as_ref(), &look, tell);
        r.look = Some(look);
        r.at = now;
        let state = r.look.as_ref().map(|l| l.state);
        match state {
            Some(State::Merged) => self.end("it was merged".into(), tell),
            Some(State::Closed) => self.end("it was closed".into(), tell),
            _ => self.results(now, tell),
        }
    }

    /// Whether the checks have an end that the user does not know.
    fn results(&mut self, now: i64, tell: &mut Vec<Tell>) {
        let minute = self.minute;
        let Some(whole) = self.whole(now) else {
            return;
        };
        let Record { look, told, .. } = &mut self.record;
        let Some(look) = look else {
            return;
        };
        if whole != Whole::Passed {
            told.passed_at = None;
        }
        match whole {
            Whole::Running => {}
            Whole::Failed => {
                let runs = look.checks().iter().any(|c| c.stand == Stand::Running);
                let failed: Vec<(String, String)> = look
                    .checks()
                    .iter()
                    .filter(|c| c.stand == Stand::Failed)
                    .map(|c| (c.label(), c.run_id().to_owned()))
                    .collect();
                let first = *told.failed_at.get_or_insert(now);
                // Early only once. At the end again, when others failed too,
                // or one that was started again.
                let news = if runs {
                    told.failed.is_empty() && now - first >= PATIENCE * minute
                } else {
                    failed.iter().any(|f| !told.failed.contains(f))
                };
                if news {
                    tell.push(Tell::Failed(words::failed(look)));
                    told.failed = failed;
                    // A pass after this is news again.
                    told.passed = false;
                }
            }
            Whole::Passed => {
                // Some checks are only asked for when others have ended: it
                // counts when nothing came for a while.
                let since = *told.passed_at.get_or_insert(now);
                if !told.passed && now - since >= minute * 9 / 10 {
                    told.passed = true;
                    tell.push(Tell::Passed(words::passed(look)));
                }
            }
            Whole::Person | Whole::Unsure | Whole::Nothing | Whole::None | Whole::Unread => {
                if !std::mem::replace(&mut told.other, true) {
                    tell.push(Tell::News(words::no_result(look, whole)));
                }
            }
        }
    }

    /// A minute, which tests make shorter.
    pub fn minute(&self) -> Duration {
        Duration::from_millis(self.minute.unsigned_abs())
    }

    /// Whether what is known is about another commit than `head`, the last one
    /// in the checkout.
    pub fn is_of_other_code(&self, head: Option<&str>) -> bool {
        let look = self.record.look.as_ref();
        look.is_some_and(|l| head.is_some_and(|h| h != l.head))
    }

    /// How long to wait before the next look. `None`: it is over. `ahead`: the
    /// checkout has another commit than the one that is known: it may be
    /// pushed any moment, and its checks are what is waited for.
    pub fn wait(&self, now: i64, ahead: bool) -> Option<Duration> {
        if self.record.ended.is_some() {
            return None;
        }
        let look = self.record.look.as_ref();
        let told = &self.record.told;
        let runs = match self.whole(now) {
            None | Some(Whole::Running) => true,
            Some(Whole::Passed) => !told.passed,
            Some(_) => {
                let mut checks = look.into_iter().flat_map(Look::checks);
                checks.any(|c| c.stand == Stand::Running)
            }
        };
        let few = look.and_then(|l| l.left).is_some_and(|l| l < SPARE);
        let mut minutes = if (runs || ahead) && !few {
            RUNNING
        } else {
            QUIET
        };
        if self.troubles > 0 {
            minutes = minutes
                .saturating_mul(1 << self.troubles.min(10))
                .min(LONGEST);
        }
        let mut wait = minutes * self.minute;
        if let Some(at) = self.limited {
            // A little later: the two clocks are not the same.
            wait = wait.max(at.saturating_sub(now).saturating_add(5 * self.minute / 60));
        }
        let left = self
            .record
            .until
            .map_or(i64::MAX, |u| u.saturating_sub(now));
        Some(Duration::from_millis(wait.min(left).max(1).unsigned_abs()))
    }

    /// Whether checks still run, and how far they are in percent.
    pub fn progress(&self, now: i64) -> Option<u8> {
        let checks = self.record.look.as_ref()?.checks();
        let runs = self.whole(now) == Some(Whole::Running)
            || checks.iter().any(|c| c.stand == Stand::Running);
        let done = checks.iter().filter(|c| c.stand != Stand::Running).count();
        let percent = (done * 100).checked_div(checks.len()).unwrap_or(0);
        runs.then(|| u8::try_from(percent).unwrap_or(100))
    }

    /// Reads the logs of jobs that have failed, and that were not read yet.
    pub fn read_logs(&mut self, ask: &dyn Ask, dir: &Path, runs: &RunLogs, mask: &Redactor) {
        let kind = self.record.pull.place.kind;
        let Some(Ok(checks)) = self.record.look.as_mut().map(|l| l.checks.as_mut()) else {
            return;
        };
        let read = |c: &&Check| matches!(c.log, Some(Ok(_)));
        let mut left = LOGS.saturating_sub(checks.iter().filter(read).count());
        for c in checks.iter_mut().filter(|c| c.stand == Stand::Failed) {
            let Some(job) = c.job.clone().filter(|_| !matches!(c.log, Some(Ok(_)))) else {
                continue;
            };
            if left == 0 {
                c.log = Some(Err(format!("only {LOGS} logs are read for a commit")));
                continue;
            }
            let tries = self.tries.entry(job.clone()).or_default();
            if *tries >= TRIES {
                continue;
            }
            *tries += 1;
            left -= 1;
            let place = &self.record.pull.place;
            c.log = Some(
                logs::read(ask, kind, &job, dir, runs, mask).map_err(|t| match t {
                    // It is said of the pull request otherwise.
                    Trouble::Gone => "it is not there (any more)".to_owned(),
                    t => t.says(place.kind, &place.host),
                }),
            );
        }
    }
}

/// Comments and verdicts of others that were not there before.
fn news(r: &mut Record, before: Option<&Look>, look: &Look, tell: &mut Vec<Tell>) {
    let known: HashSet<&str> = r.known.iter().map(String::as_str).collect();
    let all = || look.remarks.iter().flat_map(|m| &m.says);
    let new: Vec<_> = all().filter(|s| !known.contains(s.id.as_str())).collect();
    // The first time everything is new, and nothing is news.
    if before.is_some() {
        let by: Vec<&str> = new
            .iter()
            .filter(|s| !s.own)
            .map(|s| s.who.as_str())
            .collect();
        let mut parts = Vec::new();
        if !by.is_empty() {
            parts.push(words::comments(&by));
        }
        let was = before.map_or(&[][..], |b| &b.verdicts);
        for v in look.verdicts.iter().filter(|v| !was.contains(v)) {
            let who = words::name(&v.0);
            parts.push(match v.1 {
                Verdict::Approved => format!("{who} approved it"),
                Verdict::WantsChanges => format!("{who} wants changes"),
            });
        }
        if !parts.is_empty() {
            tell.push(Tell::News(parts.join(", ")));
        }
    }
    // Those that are there last: they are never forgotten.
    let here: HashSet<&str> = all().map(|s| s.id.as_str()).collect();
    r.known.retain(|id| !here.contains(id.as_str()));
    let extra = (r.known.len() + here.len()).saturating_sub(KNOWN);
    r.known.drain(..extra.min(r.known.len()));
    r.known.extend(all().map(|s| s.id.clone()));
}

/// The record of one checkout, in `<state>/follows`.
#[derive(Debug, Clone)]
pub struct Follows {
    file: PathBuf,
    top: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
struct OnDisk {
    /// Which checkout, for whoever looks into the file.
    checkout: String,
    record: Record,
}

fn read_file(file: &Path) -> Option<Vec<u8>> {
    let small = std::fs::metadata(file).is_ok_and(|m| m.len() <= MAX_FILE);
    small.then(|| std::fs::read(file).ok()).flatten()
}

impl Follows {
    /// Of the checkout whose top folder is `top`.
    pub fn new(state_dir: &Path, top: &Path) -> Self {
        let (id, top) = lock::id_of(top);
        Self {
            file: state_dir.join("follows").join(format!("{id}.json")),
            top,
        }
    }

    /// What is known. A file that cannot be read has nothing.
    pub fn get(&self) -> Option<Record> {
        let kept: OnDisk = serde_json::from_slice(&read_file(&self.file)?).ok()?;
        Some(kept.record)
    }

    pub fn put(&self, record: &Record) -> io::Result<()> {
        let body = serde_json::to_vec(&OnDisk {
            checkout: self.top.display().to_string(),
            record: record.clone(),
        })?;
        if body.len() as u64 > MAX_FILE {
            return Err(io::Error::other("there is too much to keep"));
        }
        lock::write_whole(&self.file, &body)
    }

    /// TermOS has opened `pull` for this checkout, or found it. An open review
    /// learns of it, and who follows another one ends.
    pub fn opened(&self, pull: &Pull) -> io::Result<()> {
        if self.get().is_some_and(|r| r.pull == *pull) {
            return Ok(());
        }
        self.put(&Record {
            since: jiff::Timestamp::now().as_millisecond(),
            ..Record::new(pull.clone())
        })
    }

    fn lock_file(&self) -> PathBuf {
        self.file.with_extension("lock")
    }

    /// Says that it is followed now; `None` when somebody does already.
    pub fn begin(&self) -> io::Result<Option<lock::Held>> {
        lock::hold(&self.lock_file())
    }

    /// Since when it is followed.
    pub fn running(&self) -> Option<i64> {
        lock::since(&self.lock_file())
    }

    // Written by the review window alone, so not in the record, which who
    // follows writes.
    fn sent_file(&self) -> PathBuf {
        self.file.with_extension("sent")
    }

    /// The prints of what went to an agent.
    pub fn sent(&self) -> Vec<String> {
        read_file(&self.sent_file())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn mark_sent(&self, prints: &[String]) -> io::Result<()> {
        let mut all = self.sent();
        all.retain(|p| !prints.contains(p));
        all.extend_from_slice(prints);
        let extra = all.len().saturating_sub(KNOWN);
        all.drain(..extra);
        lock::write_whole(&self.sent_file(), &serde_json::to_vec(&all)?)
    }
}

/// What the review window knows of its checkout's pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pulled {
    pub record: Option<Record>,
    /// Somebody follows it now, since when.
    pub running: Option<i64>,
    /// The last commit in the checkout.
    pub head: Option<String>,
    /// The prints of what was sent.
    pub sent: Vec<String>,
}

impl Pulled {
    /// `head` is asked for only when there is something to hold it against.
    pub fn of(follows: &Follows, head: impl FnOnce() -> Option<String>) -> Self {
        let record = follows.get();
        let looked = record.as_ref().is_some_and(|r| r.look.is_some());
        Self {
            running: record.as_ref().and_then(|_| follows.running()),
            head: looked.then(head).flatten(),
            sent: if looked { follows.sent() } else { Vec::new() },
            record,
        }
    }

    pub fn look(&self) -> Option<&Look> {
        self.record.as_ref()?.look.as_ref()
    }

    /// As far as is known.
    pub fn is_open(&self) -> bool {
        self.look().is_none_or(|l| l.state == State::Open)
    }

    /// Whether it is about the last commit here.
    pub fn is_here(&self) -> bool {
        // Without git's word nobody can say otherwise.
        self.head.is_none() || self.head.as_deref() == self.look().map(|l| l.head.as_str())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::forge::Kind;
    use crate::forge::look::tests::{check, look, said, thread};
    use crate::forge::look::{Remark, Said};
    use crate::forge::tool::{Answer, Api};

    /// Any time will do.
    pub(crate) const T: i64 = 1_766_829_600_000;
    const HOURS: i64 = 60 * MINUTE;

    pub(crate) fn pull() -> Pull {
        Pull::parse("https://github.com/o/r/pull/12", Kind::GitHub).expect("one")
    }

    fn following() -> Following {
        Following::new(Record::new(pull()), Some(T + 2 * HOURS))
    }

    fn after(minutes: i64) -> i64 {
        T + minutes * MINUTE
    }

    fn wait(f: &Following, minutes: i64) -> u64 {
        f.wait(after(minutes), false).expect("it goes on").as_secs()
    }

    #[test]
    fn passed_needs_a_second_look() {
        let mut f = following();
        let runs = || vec![check("test", Stand::Running), check("lint", Stand::Passed)];
        let fine = || vec![check("test", Stand::Passed), check("lint", Stand::Passed)];
        assert_eq!(f.step(Ok(look("a", runs())), after(0)), []);
        assert_eq!(f.progress(after(0)), Some(50));
        assert_eq!(f.step(Ok(look("a", fine())), after(1)), []);
        assert_eq!(wait(&f, 1), 60, "another one can still come");
        // It did.
        let late = || [fine(), vec![check("late", Stand::Running)]].concat();
        assert_eq!(f.step(Ok(look("a", late())), after(2)), []);
        assert_eq!(f.step(Ok(look("a", fine())), after(3)), []);
        assert_eq!(
            f.step(Ok(look("a", fine())), after(4)),
            [Tell::Passed("all 2 checks".into())]
        );
        assert_eq!(f.step(Ok(look("a", fine())), after(9)), [], "once");
        assert_eq!((wait(&f, 9), f.progress(after(9))), (300, None));
        assert_eq!(f.record.whole(after(9)), Some(Whole::Passed));
    }

    /// Nobody tells who follows it of a push, and the last checks are of the
    /// commit before it.
    #[test]
    fn a_commit_made_here_is_waited_for_by_the_minute() {
        let mut f = following();
        assert!(!f.is_of_other_code(Some("b")), "nothing is known yet");
        f.step(Ok(look("a", vec![check("test", Stand::Failed)])), after(0));
        assert!(!f.is_of_other_code(Some("a")) && !f.is_of_other_code(None));
        assert_eq!(wait(&f, 0), 300);
        assert!(f.is_of_other_code(Some("b")));
        let soon = f.wait(after(0), true).expect("it goes on");
        assert_eq!(soon.as_secs(), 60);
    }

    #[test]
    fn a_failure_is_told_once_a_commit() {
        let mut f = following();
        let run = |id: &str, stand| Check {
            job: Some(id.into()),
            ..check("test", stand)
        };
        let of = |c: Check| Ok(look("a", vec![c, check("lint", Stand::Passed)]));
        assert_eq!(
            f.step(of(run("1", Stand::Failed)), after(0)),
            [Tell::Failed("1 of 2 checks: test (CI)".into())]
        );
        assert_eq!(f.step(of(run("1", Stand::Failed)), after(5)), []);
        assert_eq!(wait(&f, 5), 300);
        // Somebody starts it again: that has an end of its own.
        assert_eq!(f.step(of(run("2", Stand::Running)), after(10)), []);
        assert_eq!(wait(&f, 10), 60);
        assert_eq!(f.step(of(run("2", Stand::Failed)), after(11)).len(), 1);
        assert_eq!(f.step(of(run("2", Stand::Failed)), after(12)), []);
        assert_eq!(f.step(of(run("3", Stand::Passed)), after(13)), []);
        assert_eq!(
            f.step(of(run("3", Stand::Passed)), after(14)),
            [Tell::Passed("all 2 checks".into())]
        );
    }

    #[test]
    fn a_check_that_never_ends_does_not_hide_a_failure() {
        let mut f = following();
        let now = || {
            let all = ["one", "two"].map(|n| check(n, Stand::Running));
            Ok(look(
                "a",
                [vec![check("lint", Stand::Failed)], all.to_vec()].concat(),
            ))
        };
        for minute in 0..10 {
            assert_eq!(f.step(now(), after(minute)), [], "after {minute}");
            assert_eq!(wait(&f, minute), 60);
        }
        assert_eq!(
            f.step(now(), after(10)),
            [Tell::Failed("1 of 3 checks so far: lint (CI)".into())]
        );
        assert_eq!(f.step(now(), after(11)), []);
    }

    /// Told early that one failed, the user still learns of the others.
    #[test]
    fn what_fails_after_the_first_word_is_told_at_the_end() {
        let mut f = following();
        let now = |test: Stand, docs: Stand| {
            let lint = check("lint", Stand::Failed);
            let all = vec![lint, check("test", test), check("docs", docs)];
            Ok(look("a", all))
        };
        f.step(now(Stand::Running, Stand::Running), after(0));
        let first = f.step(now(Stand::Running, Stand::Running), after(10));
        assert_eq!(
            first,
            [Tell::Failed("1 of 3 checks so far: lint (CI)".into())]
        );
        assert_eq!(
            f.step(now(Stand::Failed, Stand::Running), after(11)),
            [],
            "not each one"
        );
        assert_eq!(
            f.step(now(Stand::Failed, Stand::Passed), after(12)),
            [Tell::Failed("2 of 3 checks: lint (CI), test (CI)".into())]
        );
        assert_eq!(f.step(now(Stand::Failed, Stand::Passed), after(17)), []);
    }

    /// The last word is the true one.
    #[test]
    fn a_pass_after_a_late_failure_is_told_again() {
        let mut f = following();
        let of = |id: &str, stand| {
            let late = Check {
                job: Some(id.into()),
                ..check("late", stand)
            };
            Ok(look("a", vec![check("lint", Stand::Passed), late]))
        };
        let first = || Ok(look("a", vec![check("lint", Stand::Passed)]));
        f.step(first(), after(0));
        assert_eq!(
            f.step(first(), after(1)),
            [Tell::Passed("its check".into())]
        );
        assert_eq!(f.step(of("1", Stand::Failed), after(6)).len(), 1);
        f.step(of("2", Stand::Running), after(11));
        f.step(of("2", Stand::Passed), after(12));
        assert_eq!(
            f.step(of("2", Stand::Passed), after(13)),
            [Tell::Passed("all 2 checks".into())]
        );
    }

    /// A clock that was wrong is set right: the wait has its end, and a pass
    /// is still told.
    #[test]
    fn a_clock_that_is_set_back_changes_nothing() {
        const DAY: i64 = 24 * 60;
        let fine = || Ok(look("a", vec![check("test", Stand::Passed)]));
        let mut f = following();
        f.step(fine(), after(0));
        let told = f.step(fine(), after(1 - DAY));
        assert_eq!(told, [], "how long it was is not known");
        assert_eq!(
            f.step(fine(), after(2 - DAY)),
            [Tell::Passed("its check".into())]
        );
        let told = f.step(fine(), after(121 - DAY));
        assert_eq!(told, [Tell::Over("the time is up".into())]);
        // And of one that was looked at while it was wrong.
        let mut f = following();
        f.step(Ok(look("a", Vec::new())), after(DAY));
        let mut f = Following::new(f.record, Some(after(120)));
        f.step(Ok(look("a", Vec::new())), after(0));
        let none = f.step(Ok(look("a", Vec::new())), after(4));
        assert_eq!(none, [Tell::News("no checks run on it".into())]);
    }

    /// The forge counts them for all of the user's tools together.
    #[test]
    fn two_hours_ask_no_more_than_was_said() {
        let asks = |run_for: i64| {
            let (mut f, mut now, mut asked) = (following(), T, 0);
            loop {
                let runs = now - T < run_for * MINUTE;
                let stand = if runs { Stand::Running } else { Stand::Passed };
                asked += 1;
                f.step(Ok(look("a", vec![check("test", stand)])), now);
                let Some(wait) = f.wait(now, false) else {
                    return asked;
                };
                now += i64::try_from(wait.as_millis()).expect("no year");
            }
        };
        assert_eq!(asks(1000), 121, "once a minute");
        // Then the second look, and every five minutes.
        assert_eq!(asks(10), 11 + 1 + 22);
    }

    /// However many there are: each is news once.
    #[test]
    fn a_flood_of_comments_is_news_once() {
        let flood = |n: usize| {
            let says = |i: usize| said(&i.to_string(), "eve", None, "x");
            let remarks = vec![thread("t", (0..n).map(says).collect())];
            Ok(Look {
                remarks,
                ..look("a", vec![check("test", Stand::Running)])
            })
        };
        let mut f = following();
        f.step(flood(0), after(0));
        assert_eq!(f.step(flood(KNOWN + 100), after(1)).len(), 1);
        assert_eq!(f.step(flood(KNOWN + 100), after(2)), []);
    }

    #[test]
    fn a_new_commit_starts_over() {
        let mut f = following();
        let bad = || vec![check("test", Stand::Failed)];
        assert_eq!(f.step(Ok(look("aaaaaaaaaa", bad())), after(0)).len(), 1);
        // Its checks do not come at once.
        assert_eq!(
            f.step(Ok(look("bbbbbbbbbb", Vec::new())), after(5)),
            [Tell::Head(
                "a new commit, bbbbbbb: its checks begin anew".into()
            )]
        );
        assert_eq!(f.record.whole(after(6)), Some(Whole::Running));
        assert_eq!(wait(&f, 5), 60);
        assert_eq!(f.step(Ok(look("bbbbbbbbbb", bad())), after(6)).len(), 1);
        // Or never, which is said once.
        f.step(Ok(look("c", Vec::new())), after(10));
        assert_eq!(f.step(Ok(look("c", Vec::new())), after(12)), []);
        let none = f.step(Ok(look("c", Vec::new())), after(13));
        assert_eq!(none, [Tell::News("no checks run on it".into())]);
        assert_eq!(f.step(Ok(look("c", Vec::new())), after(18)), []);
    }

    /// GitLab names the pipeline of the old commit for a while.
    #[test]
    fn the_pipeline_of_the_commit_before_says_nothing() {
        let mut f = following();
        let of = |head: &str, id: u64, stand| Look {
            pipeline: Some(id),
            ..look(head, vec![check("test", stand)])
        };
        f.step(Ok(of("a", 70, Stand::Failed)), after(0));
        for minute in 1..3 {
            let told = f.step(Ok(of("b", 70, Stand::Failed)), after(minute));
            assert!(told.iter().all(|t| matches!(t, Tell::Head(_))), "{told:?}");
            assert_eq!(f.record.whole(after(minute)), Some(Whole::Running));
        }
        assert_eq!(f.step(Ok(of("b", 71, Stand::Failed)), after(3)).len(), 1);
    }

    #[test]
    fn other_ends_are_told_as_what_they_are() {
        for (checks, says) in [
            (
                vec![check("a", Stand::Person), check("b", Stand::Passed)],
                "1 check waits for somebody to approve or start it",
            ),
            (
                vec![check("a", Stand::Cancelled), check("b", Stand::Passed)],
                "not all checks have a result: 1 was cancelled",
            ),
            (vec![check("a", Stand::Skipped)], "all checks were skipped"),
        ] {
            let mut f = following();
            let l = look("a", checks);
            assert_eq!(f.step(Ok(l.clone()), after(0)), [Tell::News(says.into())]);
            assert_eq!(f.step(Ok(l), after(1)), []);
        }
        let mut f = following();
        let l = Look {
            checks: Err("not with this token".into()),
            ..look("a", Vec::new())
        };
        assert_eq!(
            f.step(Ok(l), after(0)),
            [Tell::News(
                "its checks cannot be read: not with this token".into()
            )]
        );
    }

    #[test]
    fn comments_written_meanwhile_are_news() {
        let with = |remarks: Vec<Remark>| {
            Ok(Look {
                remarks,
                ..look("a", vec![check("test", Stand::Running)])
            })
        };
        let alice = || said("1", "alice", Some(true), "use a constant");
        let mut f = following();
        assert_eq!(f.step(with(vec![thread("t", vec![alice()])]), after(0)), []);
        // Later, by somebody who follows it again.
        let mut f = Following::new(f.record, Some(after(300)));
        let own = Said {
            own: true,
            ..said("2", "you", None, "ok")
        };
        let now = || {
            vec![
                thread(
                    "t",
                    vec![alice(), own.clone(), said("3", "bob", None, "no")],
                ),
                thread("u", vec![said("4", "bob", None, "and this")]),
            ]
        };
        assert_eq!(
            f.step(with(now()), after(200)),
            [Tell::News("2 new comments from bob".into())]
        );
        assert_eq!(f.step(with(now()), after(201)), []);
        // An edited one is no new one.
        let mut edited = now();
        edited[1].says[0].text = "other words".into();
        assert_eq!(f.step(with(edited), after(202)), []);
        let approved = || Look {
            verdicts: vec![("alice".into(), Verdict::Approved)],
            remarks: now(),
            ..look("a", vec![check("test", Stand::Running)])
        };
        assert_eq!(
            f.step(Ok(approved()), after(203)),
            [Tell::News("alice approved it".into())]
        );
        assert_eq!(f.step(Ok(approved()), after(204)), []);
    }

    #[test]
    fn limits_are_waited_for() {
        let mut f = following();
        let runs = || Ok(look("a", vec![check("test", Stand::Running)]));
        f.step(runs(), after(0));
        let trouble = || Err(Trouble::Offline("no route".into()));
        let waits: Vec<u64> = (1..7)
            .map(|m| {
                assert_eq!(f.step(trouble(), after(m)), [], "it may pass");
                wait(&f, m) / 60
            })
            .collect();
        assert_eq!(waits, [2, 4, 8, 15, 15, 15]);
        assert_eq!(
            f.record.trouble.as_deref(),
            Some("no answer from github.com: no route")
        );
        assert!(f.record.look.is_some(), "the last answer stays");
        f.step(Err(Trouble::Limited(Some(after(40)))), after(10));
        assert_eq!(wait(&f, 10), 30 * 60 + 5);
        f.step(runs(), after(41));
        assert_eq!((wait(&f, 41), f.record.trouble.as_deref()), (60, None));
        // The user's other tools need some too.
        let few = Look {
            left: Some(SPARE - 1),
            ..look("a", vec![check("test", Stand::Running)])
        };
        f.step(Ok(few), after(42));
        assert_eq!(wait(&f, 42), 300);
    }

    #[test]
    fn it_ends_when_merged_or_out_of_time() {
        let runs = || look("a", vec![check("test", Stand::Running)]);
        for (state, says) in [
            (State::Merged, "it was merged"),
            (State::Closed, "it was closed"),
        ] {
            let mut f = following();
            let l = Look { state, ..runs() };
            assert_eq!(f.step(Ok(l), after(0)), [Tell::Over(says.into())]);
            assert_eq!(f.wait(after(0), false), None);
            assert_eq!(f.record.ended.as_deref(), Some(says));
        }
        let mut f = following();
        assert_eq!(f.step(Ok(runs()), after(119)), []);
        assert_eq!(wait(&f, 119), 60);
        assert_eq!(
            f.step(Ok(runs()), after(120)),
            [Tell::Over("the time is up".into())]
        );
        assert_eq!(f.wait(after(120), false), None);
        // Also when nobody answers, and at once when nobody will.
        let mut f = following();
        assert_eq!(f.step(Err(Trouble::Limited(None)), after(121)).len(), 1);
        let mut f = following();
        f.step(Ok(runs()), after(0));
        let told = f.step(Err(Trouble::SignedOut), after(1));
        assert!(matches!(&told[..], [Tell::Over(w)] if w.contains("gh auth login")));
        assert!(f.record.look.is_some() && f.wait(after(1), false).is_none());
        // It can be followed again.
        assert!(
            Following::new(f.record, Some(after(500)))
                .wait(after(2), false)
                .is_some()
        );
    }

    /// Gives a log, or none, and counts.
    struct Logs(std::cell::RefCell<Vec<String>>, bool);

    impl Ask for Logs {
        fn api(&self, _: &Api<'_>) -> Answer {
            unreachable!("only logs")
        }
        fn log(&self, path: &str, to: &mut dyn FnMut(&[u8])) -> Result<(), Trouble> {
            self.0.borrow_mut().push(path.to_owned());
            if self.1 {
                to(b"2026-12-27T10:00:00.1Z --- FAIL: TestLogin (0.00s)\n");
                Ok(())
            } else {
                Err(Trouble::Gone)
            }
        }
    }

    #[test]
    fn the_logs_of_failed_jobs_are_read_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runs = RunLogs::new(dir.path());
        let job = |i: usize, stand| Check {
            job: Some(format!("jobs/{i}")),
            ..check(&format!("job{i:02}"), stand)
        };
        let all = |stand| (0..10).map(|i| job(i, stand)).collect::<Vec<_>>();
        let mut f = following();
        let ask = Logs(std::cell::RefCell::default(), true);
        let read = |f: &mut Following, checks, minute, ask: &Logs| {
            f.step(Ok(look("a", checks)), after(minute));
            f.read_logs(ask, dir.path(), &runs, &Redactor::new());
            ask.0.borrow().len()
        };
        assert_eq!(read(&mut f, all(Stand::Running), 0, &ask), 0);
        assert_eq!(read(&mut f, all(Stand::Failed), 1, &ask), LOGS);
        assert_eq!(read(&mut f, all(Stand::Failed), 2, &ask), LOGS, "kept");
        let checks = f.record.look.as_ref().expect("a look").checks();
        let log = checks[0].log.clone().expect("read").expect("a log");
        assert_eq!(log.failing, ["TestLogin"]);
        assert!(checks[9].log.as_ref().is_some_and(Result::is_err));
        // One that is not there is asked for three times.
        let mut f = following();
        let none = Logs(std::cell::RefCell::default(), false);
        for minute in 0..5 {
            read(&mut f, vec![job(1, Stand::Failed)], minute, &none);
        }
        assert_eq!(none.0.borrow().len(), usize::from(TRIES));
        assert_eq!(
            std::fs::read_dir(dir.path().join("runs"))
                .expect("runs")
                .count(),
            LOGS
        );
    }

    #[test]
    fn a_record_is_kept_and_told_of() {
        let dir = tempfile::tempdir().expect("tempdir");
        let follows = Follows::new(dir.path(), dir.path());
        assert!(follows.get().is_none() && follows.running().is_none());
        follows.opened(&pull()).expect("kept");
        let mut f = Following::new(follows.get().expect("it"), Some(after(60)));
        f.step(Ok(look("a", vec![check("test", Stand::Failed)])), after(0));
        follows.put(&f.record).expect("kept");
        assert_eq!(follows.get().as_ref(), Some(&f.record));
        // Opened again: nothing is forgotten.
        follows.opened(&pull()).expect("kept");
        assert_eq!(follows.get().as_ref(), Some(&f.record));

        let held = follows.begin().expect("a file").expect("nobody else");
        assert!(follows.begin().expect("a file").is_none(), "one at a time");
        assert!(follows.running().is_some());
        drop(held);
        assert!(follows.running().is_none());

        let marks = |all: &[&str]| all.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        follows.mark_sent(&marks(&["a", "b"])).expect("kept");
        follows.mark_sent(&marks(&["b", "c"])).expect("kept");
        assert_eq!(follows.sent(), ["a", "b", "c"]);
        let p = Pulled::of(&follows, || Some("a".into()));
        assert!(p.is_here() && p.sent.len() == 3);
        assert!(!Pulled::of(&follows, || Some("b".into())).is_here());
        // Another one takes its place.
        let next = Pull {
            number: 13,
            ..pull()
        };
        follows.opened(&next).expect("kept");
        assert!(
            follows
                .get()
                .is_some_and(|r| r.pull == next && r.look.is_none())
        );
        let p = Pulled::of(&follows, || panic!("there is nothing to hold it against"));
        assert!(p.record.is_some());
        std::fs::write(&follows.file, "{").expect("write");
        assert!(follows.get().is_none());
    }
}
