// SPDX-License-Identifier: GPL-3.0-or-later
//! A pull request on GitHub: one question to its GraphQL interface has the
//! state, the checks and the comments, so that they are of one moment.
//!
//! The questions are in `query/`, and valid in the schemas of github.com and
//! of GitHub Enterprise Server 3.19 and 3.23.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::look::{
    self, Check, Kind as RemarkKind, Look, Remark, Said, Stand, State, Verdict, name, text, time,
};
use super::tool::{Api, Ask, Reply, Trouble};
use super::{Kind, Place, Pull};

const FOLLOW: &str = include_str!("query/pull.graphql");
const FIND: &str = include_str!("query/find.graphql");
/// The most pages of checks (100 each) and of threads (50 each).
const CHECK_PAGES: usize = 10;
const THREAD_PAGES: usize = 5;
/// How often to begin again when somebody pushes while it is read.
const AGAIN: usize = 3;

#[derive(Debug, Deserialize)]
struct Answered<T> {
    data: Option<T>,
    errors: Option<Vec<Fault>>,
}

/// A part of the question that failed. The rest has its answer.
#[derive(Debug, Deserialize)]
struct Fault {
    #[serde(rename = "type")]
    kind: Option<String>,
    message: Option<String>,
    path: Option<Vec<Value>>,
}

impl Fault {
    fn says(&self) -> String {
        name(self.message.as_deref().unwrap_or("it gave no reason"))
    }

    fn is_about(&self, part: &str) -> bool {
        let mut path = self.path.iter().flatten();
        path.any(|p| p.as_str() == Some(part))
    }
}

/// Why there is no answer at all, from the first of the faults.
fn trouble(faults: &[Fault], reset: Option<i64>) -> Trouble {
    let Some(f) = faults.first() else {
        return Trouble::Gone;
    };
    match f.kind.as_deref() {
        Some("NOT_FOUND") => Trouble::Gone,
        Some("RATE_LIMITED" | "RATE_LIMIT") => Trouble::Limited(reset),
        _ => Trouble::Refused(f.says()),
    }
}

#[derive(Debug, Deserialize)]
struct Nodes<T> {
    nodes: Option<Vec<Option<T>>>,
    #[serde(rename = "pageInfo")]
    page: Option<PageInfo>,
    #[serde(rename = "totalCount")]
    total: Option<usize>,
}

impl<T> Nodes<T> {
    /// Where the next page begins, if there is one.
    fn next(&self) -> Option<String> {
        let page = self.page.as_ref().filter(|p| p.more == Some(true))?;
        page.end.clone()
    }

    /// How many are not on this page of a question for the last ones.
    fn left_out(&self) -> usize {
        let here = self.nodes.as_ref().map_or(0, Vec::len);
        self.total.unwrap_or(0).saturating_sub(here)
    }

    fn all(self) -> impl Iterator<Item = T> {
        self.nodes.unwrap_or_default().into_iter().flatten()
    }
}

#[derive(Debug, Deserialize)]
struct PageInfo {
    #[serde(rename = "hasNextPage")]
    more: Option<bool>,
    #[serde(rename = "endCursor")]
    end: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Follow {
    rate_limit: Option<Points>,
    repository: Option<InRepository>,
}

#[derive(Debug, Deserialize)]
struct Points {
    remaining: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InRepository {
    pull_request: Option<PullRequest>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    title: Option<String>,
    state: Option<String>,
    is_draft: Option<bool>,
    mergeable: Option<String>,
    head_ref_name: Option<String>,
    head_ref_oid: Option<String>,
    commits: Option<Nodes<InCommits>>,
    review_threads: Option<Nodes<Thread>>,
    reviews: Option<Nodes<Review>>,
    comments: Option<Nodes<Comment>>,
}

#[derive(Debug, Deserialize)]
struct InCommits {
    commit: Option<Commit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    oid: Option<String>,
    status_check_rollup: Option<Rollup>,
    check_suites: Option<Nodes<Suite>>,
}

#[derive(Debug, Deserialize)]
struct Rollup {
    contexts: Option<Nodes<Context>>,
}

/// A check run or a commit status.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Context {
    #[serde(rename = "__typename")]
    typename: Option<String>,
    // Of a check run.
    name: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    started_at: Option<String>,
    details_url: Option<String>,
    title: Option<String>,
    summary: Option<String>,
    check_suite: Option<Suite>,
    // Of a status.
    context: Option<String>,
    state: Option<String>,
    description: Option<String>,
    target_url: Option<String>,
    created_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Suite {
    conclusion: Option<String>,
    workflow_run: Option<WorkflowRun>,
}

#[derive(Debug, Deserialize)]
struct WorkflowRun {
    url: Option<String>,
    event: Option<String>,
    workflow: Option<Named>,
}

#[derive(Debug, Deserialize)]
struct Named {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: Option<String>,
    is_resolved: Option<bool>,
    is_outdated: Option<bool>,
    path: Option<String>,
    line: Option<u32>,
    original_line: Option<u32>,
    comments: Option<Nodes<Comment>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    id: Option<String>,
    url: Option<String>,
    state: Option<String>,
    body: Option<String>,
    created_at: Option<String>,
    last_edited_at: Option<String>,
    is_minimized: Option<bool>,
    viewer_did_author: Option<bool>,
    author_association: Option<String>,
    author: Option<Author>,
    pull_request_review: Option<OfReview>,
}

#[derive(Debug, Deserialize)]
struct OfReview {
    #[serde(rename = "authorCanPushToRepository")]
    can_push: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Review {
    id: Option<String>,
    url: Option<String>,
    state: Option<String>,
    body: Option<String>,
    submitted_at: Option<String>,
    last_edited_at: Option<String>,
    is_minimized: Option<bool>,
    viewer_did_author: Option<bool>,
    author_association: Option<String>,
    author_can_push_to_repository: Option<bool>,
    author: Option<Author>,
}

#[derive(Debug, Deserialize)]
struct Author {
    #[serde(rename = "__typename")]
    typename: Option<String>,
    login: Option<String>,
}

fn who(author: Option<&Author>) -> (String, bool) {
    let login = author.and_then(|a| a.login.as_deref());
    // Whose account is deleted is `ghost` on the page.
    let login = login.unwrap_or("ghost");
    let bot = author.is_some_and(|a| a.typename.as_deref() == Some("Bot"));
    (name(login), bot || login.ends_with("[bot]"))
}

/// Whether they may write, where the answer has no word on it: the owner of
/// a repository may. A collaborator or member may only be allowed to read.
fn by_association(association: Option<&str>) -> Option<bool> {
    (association == Some("OWNER")).then_some(true)
}

impl Comment {
    fn said(self) -> Said {
        let (who, bot) = who(self.author.as_ref());
        let can = self.pull_request_review.and_then(|r| r.can_push);
        Said {
            id: self.id.unwrap_or_default(),
            who,
            own: self.viewer_did_author == Some(true),
            bot,
            may_write: can.or_else(|| by_association(self.author_association.as_deref())),
            at: time(self.created_at.as_deref()),
            edited: self.last_edited_at.is_some(),
            hidden: self.is_minimized == Some(true),
            text: text(self.body.as_deref().unwrap_or_default()),
        }
    }
}

/// What a check run's status and conclusion mean.
fn run_stands(status: Option<&str>, conclusion: Option<&str>) -> Stand {
    match (status, conclusion) {
        (Some("WAITING"), _) => Stand::Person,
        (Some("COMPLETED"), Some(c)) => match c {
            "SUCCESS" => Stand::Passed,
            "FAILURE" | "TIMED_OUT" | "STARTUP_FAILURE" => Stand::Failed,
            "ACTION_REQUIRED" => Stand::Person,
            "SKIPPED" | "NEUTRAL" => Stand::Skipped,
            "CANCELLED" => Stand::Cancelled,
            _ => Stand::Unknown,
        },
        (Some("IN_PROGRESS" | "QUEUED" | "PENDING" | "REQUESTED"), _) => Stand::Running,
        _ => Stand::Unknown,
    }
}

/// What a commit status' state means.
fn status_stands(state: Option<&str>) -> Stand {
    match state {
        Some("SUCCESS") => Stand::Passed,
        Some("FAILURE" | "ERROR") => Stand::Failed,
        Some("PENDING") => Stand::Running,
        _ => Stand::Unknown,
    }
}

/// Where the log of a job is asked for, from the address of its page: for
/// GitHub's own jobs in this repository. The number that GraphQL has for a
/// check run is too small for those of today.
pub fn job_of(link: &str, place: &Place) -> Option<String> {
    let rest = link.strip_prefix("https://")?;
    let rest = rest.split(['?', '#']).next()?;
    let mut parts = rest.split('/');
    let mut next = || parts.next();
    let host = next()?;
    let repo = format!("{}/{}", next()?, next()?);
    let words = (next()?, next()?, next()?, next()?, next()?);
    let ("actions", "runs", run, "job", job) = words else {
        return None;
    };
    let number = |s: &str| (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    (host.eq_ignore_ascii_case(&place.host)
        && place.has_name(&repo)
        && number(run)
        && number(job)
        && next().is_none())
    .then(|| format!("repos/{}/actions/jobs/{job}/logs", place.repo))
}

/// A check with what tells which of several runs of it is the newest.
#[derive(Debug)]
struct Run {
    check: Check,
    event: String,
    started: Option<String>,
}

impl Run {
    fn of(c: Context, place: &Place) -> Self {
        let is_run = c.typename.as_deref() == Some("CheckRun");
        let run = c.check_suite.and_then(|s| s.workflow_run);
        let (event, workflow) = run.map_or((None, None), |r| (r.event, r.workflow));
        let workflow = workflow.and_then(|w| w.name).unwrap_or_default();
        let (called, stand, says, url, started) = if is_run {
            let says = [c.title, c.summary].into_iter().flatten();
            (
                c.name,
                run_stands(c.status.as_deref(), c.conclusion.as_deref()),
                says.collect::<Vec<_>>().join("\n"),
                c.details_url,
                c.started_at,
            )
        } else {
            (
                c.context,
                status_stands(c.state.as_deref()),
                c.description.unwrap_or_default(),
                c.target_url,
                c.created_at,
            )
        };
        let link = look::link(url.as_deref().unwrap_or_default());
        let quiet = matches!(stand, Stand::Passed | Stand::Skipped | Stand::Running);
        Self {
            check: Check {
                name: name(called.as_deref().unwrap_or("a check without a name")),
                workflow: name(&workflow),
                stand,
                says: if quiet { String::new() } else { text(&says) },
                job: is_run.then(|| job_of(&link, place)).flatten(),
                link,
                log: None,
            },
            event: event.unwrap_or_default(),
            started,
        }
    }

    /// One that has not started yet was asked for last.
    fn is_newer(&self, than: &Self) -> bool {
        match (&self.started, &than.started) {
            (None, Some(_)) => true,
            (Some(a), Some(b)) => a > b,
            (_, None) => false,
        }
    }
}

/// What was read so far.
#[derive(Default)]
struct Reading {
    first: Option<Look>,
    runs: Vec<Run>,
    waiting: Vec<Check>,
    /// Why the checks cannot be told.
    no_checks: Option<String>,
    threads: Vec<Remark>,
    /// The threads there are, and those that were read.
    all_threads: usize,
    read_threads: usize,
    talk: Vec<Remark>,
}

/// What to ask for next; `None` as a cursor: from the start.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Next {
    checks: Option<Option<String>>,
    threads: Option<Option<String>>,
    talk: bool,
}

impl Next {
    const ALL: Self = Self {
        checks: Some(None),
        threads: Some(None),
        talk: true,
    };

    fn body(&self, pull: &Pull) -> String {
        let (owner, repo) = pull.place.repo.split_once('/').unwrap_or_default();
        json!({
            "query": FOLLOW,
            "variables": {
                "owner": owner,
                "repo": repo,
                "number": pull.number,
                "checks": self.checks.clone().flatten(),
                "threads": self.threads.clone().flatten(),
                "wantChecks": self.checks.is_some(),
                "wantThreads": self.threads.is_some(),
                "wantTalk": self.talk,
            },
        })
        .to_string()
    }
}

/// What a page leads to.
enum Read {
    More(Next),
    Done,
    /// Somebody pushed while it was read.
    Moved,
}

impl Reading {
    fn add(&mut self, asked: &Next, reply: &Reply, place: &Place) -> Result<Read, Trouble> {
        let page: Answered<Follow> =
            serde_json::from_slice(&reply.body).map_err(|_| Trouble::Unread)?;
        let faults = page.errors.unwrap_or_default();
        let (left, pr) = page.data.map_or((None, None), |d| {
            let left = d.rate_limit.and_then(|p| p.remaining);
            (left, d.repository.and_then(|r| r.pull_request))
        });
        let Some(pr) = pr else {
            return Err(trouble(&faults, reply.reset));
        };
        // The one part of it that GitHub may leave out.
        if asked.talk && pr.reviews.is_none() {
            return Err(match faults.is_empty() {
                true => Trouble::Unread,
                false => trouble(&faults, reply.reset),
            });
        }
        let left = left.and_then(|l| u32::try_from(l.max(0)).ok());
        let head = pr.head_ref_oid.unwrap_or_default();
        match &mut self.first {
            Some(l) if l.head != head => return Ok(Read::Moved),
            Some(l) => l.left = left,
            None => {
                self.first = Some(Look {
                    state: match pr.state.as_deref() {
                        Some("MERGED") => State::Merged,
                        Some("CLOSED") => State::Closed,
                        _ => State::Open,
                    },
                    draft: pr.is_draft == Some(true),
                    title: name(pr.title.as_deref().unwrap_or_default()),
                    head: name(&head),
                    branch: name(pr.head_ref_name.as_deref().unwrap_or_default()),
                    conflicts: pr.mergeable.as_deref() == Some("CONFLICTING"),
                    checks: Ok(Vec::new()),
                    remarks: Vec::new(),
                    resolved: 0,
                    older: 0,
                    verdicts: Vec::new(),
                    pipeline: None,
                    left,
                });
            }
        }
        let mut next = Next {
            checks: None,
            threads: None,
            talk: false,
        };
        if asked.checks.is_some() {
            // A part of the answer that is missing is not "no checks".
            let about = |f: &&Fault| f.is_about("commits");
            if let Some(f) = faults.iter().find(about) {
                self.no_checks.get_or_insert(f.says());
            }
            let commit = pr.commits.and_then(|c| c.all().next()?.commit);
            if let Some(c) = commit {
                if c.oid.as_deref().is_some_and(|o| o != head) {
                    return Ok(Read::Moved);
                }
                next.checks = self.checks(c, place);
            }
        }
        if let Some(threads) = pr.review_threads {
            next.threads = threads.next().map(Some);
            self.threads(threads);
        }
        if asked.talk {
            self.talk(pr.reviews, pr.comments);
        }
        Ok(if next.checks.is_some() || next.threads.is_some() {
            Read::More(next)
        } else {
            Read::Done
        })
    }

    /// The checks of a page, and where the next one begins.
    fn checks(&mut self, commit: Commit, place: &Place) -> Option<Option<String>> {
        for suite in commit.check_suites.into_iter().flat_map(Nodes::all) {
            // Workflows of somebody new wait for a yes, and have no checks
            // until then. Other suites can stay as they are for ever.
            let waits = suite.conclusion.as_deref() == Some("ACTION_REQUIRED");
            let Some(run) = suite.workflow_run.filter(|_| waits) else {
                continue;
            };
            let workflow = run.workflow.and_then(|w| w.name).unwrap_or_default();
            self.waiting.push(Check {
                name: name(&workflow),
                workflow: String::new(),
                stand: Stand::Person,
                says: "waits for somebody to approve it".into(),
                link: look::link(run.url.as_deref().unwrap_or_default()),
                job: None,
                log: None,
            });
        }
        let contexts = commit.status_check_rollup.and_then(|r| r.contexts)?;
        let next = contexts.next();
        let nodes = contexts.nodes.unwrap_or_default();
        if nodes.iter().any(Option::is_none) {
            self.no_checks
                .get_or_insert("some of them were left out of the answer".into());
        }
        let runs = nodes.into_iter().flatten();
        self.runs.extend(runs.map(|c| Run::of(c, place)));
        next.map(Some)
    }

    fn threads(&mut self, threads: Nodes<Thread>) {
        self.all_threads = threads.total.unwrap_or(0);
        self.read_threads += threads.nodes.as_ref().map_or(0, Vec::len);
        for t in threads.all() {
            if t.is_resolved == Some(true) {
                if let Some(l) = &mut self.first {
                    l.resolved += 1;
                }
                continue;
            }
            let comments = t.comments;
            let more = comments.as_ref().map_or(0, Nodes::left_out);
            let mut link = String::new();
            let mut says = Vec::new();
            for c in comments.into_iter().flat_map(Nodes::all) {
                // One of a review that the user has not sent yet.
                if c.state.as_deref() == Some("PENDING") {
                    continue;
                }
                if link.is_empty() {
                    link = look::link(c.url.as_deref().unwrap_or_default());
                }
                says.push(c.said());
            }
            if says.is_empty() {
                continue;
            }
            self.threads.push(Remark {
                id: t.id.unwrap_or_default(),
                kind: RemarkKind::Thread,
                place: t
                    .path
                    .map(|p| (look::line(&p, 300), t.line.or(t.original_line))),
                outdated: t.is_outdated == Some(true),
                link,
                says,
                more,
            });
        }
    }

    fn talk(&mut self, reviews: Option<Nodes<Review>>, comments: Option<Nodes<Comment>>) {
        let older = reviews.as_ref().map_or(0, Nodes::left_out)
            + comments.as_ref().map_or(0, Nodes::left_out);
        let mut verdicts: Vec<(String, Verdict)> = Vec::new();
        for r in reviews.into_iter().flat_map(Nodes::all) {
            let state = r.state.as_deref();
            if state == Some("PENDING") {
                continue;
            }
            let (who, bot) = who(r.author.as_ref());
            // The last one of each counts; a mere comment changes nothing.
            let verdict = match state {
                Some("APPROVED") => Some(Some(Verdict::Approved)),
                Some("CHANGES_REQUESTED") => Some(Some(Verdict::WantsChanges)),
                Some("DISMISSED") => Some(None),
                _ => None,
            };
            // The user knows their own.
            if let Some(v) = verdict.filter(|_| r.viewer_did_author != Some(true)) {
                verdicts.retain(|(w, _)| *w != who);
                verdicts.extend(v.map(|v| (who.clone(), v)));
            }
            let body = text(r.body.as_deref().unwrap_or_default());
            if body.is_empty() {
                continue;
            }
            let can = r.author_can_push_to_repository;
            let id = r.id.unwrap_or_default();
            self.talk.push(Remark {
                id: id.clone(),
                kind: RemarkKind::Review,
                place: None,
                outdated: false,
                link: look::link(r.url.as_deref().unwrap_or_default()),
                says: vec![Said {
                    id,
                    who,
                    own: r.viewer_did_author == Some(true),
                    bot,
                    may_write: can.or_else(|| by_association(r.author_association.as_deref())),
                    at: time(r.submitted_at.as_deref()),
                    edited: r.last_edited_at.is_some(),
                    hidden: r.is_minimized == Some(true),
                    text: body,
                }],
                more: 0,
            });
        }
        for c in comments.into_iter().flat_map(Nodes::all) {
            let link = look::link(c.url.as_deref().unwrap_or_default());
            let said = c.said();
            if said.text.is_empty() {
                continue;
            }
            self.talk.push(Remark {
                id: said.id.clone(),
                kind: RemarkKind::Talk,
                place: None,
                outdated: false,
                link,
                says: vec![said],
                more: 0,
            });
        }
        if let Some(l) = &mut self.first {
            l.older += older;
            l.verdicts = verdicts;
        }
    }

    fn done(self) -> Option<Look> {
        let mut look = self.first?;
        look.checks = match self.no_checks {
            Some(why) => Err(why),
            None => {
                let mut checks = newest(self.runs);
                checks.extend(self.waiting);
                Ok(checks)
            }
        };
        look.older += self.all_threads.saturating_sub(self.read_threads);
        look.remarks = self.threads;
        look.remarks.extend(self.talk);
        Some(look.settle())
    }
}

/// Of each check the run that was asked for last.
fn newest(runs: Vec<Run>) -> Vec<Check> {
    let mut at: HashMap<(String, String, String), usize> = HashMap::new();
    let mut out: Vec<Run> = Vec::new();
    for r in runs {
        let key = (
            r.check.name.clone(),
            r.check.workflow.clone(),
            r.event.clone(),
        );
        match at.get(&key) {
            Some(i) if r.is_newer(&out[*i]) => out[*i] = r,
            Some(_) => {}
            None => {
                at.insert(key, out.len());
                out.push(r);
            }
        }
    }
    out.into_iter().map(|r| r.check).collect()
}

/// How `pull` stands now.
pub fn look(ask: &dyn Ask, pull: &Pull) -> Result<Look, Trouble> {
    for _ in 0..AGAIN {
        if let Some(look) = once(ask, pull)? {
            return Ok(look);
        }
    }
    Err(Trouble::Offline(
        "somebody pushes to it all the time".into(),
    ))
}

fn once(ask: &dyn Ask, pull: &Pull) -> Result<Option<Look>, Trouble> {
    let mut reading = Reading::default();
    let mut next = Next::ALL;
    let (mut checks, mut threads) = (0, 0);
    loop {
        checks += usize::from(next.checks.is_some());
        threads += usize::from(next.threads.is_some());
        let reply = ask.api(&Api {
            path: "graphql",
            body: Some(next.body(pull)),
        })?;
        match reading.add(&next, &reply, &pull.place)? {
            Read::Moved => return Ok(None),
            Read::Done => break,
            Read::More(n) => next = n,
        }
        if next.checks.is_some() && checks >= CHECK_PAGES {
            next.checks = None;
            reading.no_checks = Some(format!("there are more than {}", CHECK_PAGES * 100));
        }
        if next.threads.is_some() && threads >= THREAD_PAGES {
            next.threads = None;
        }
        if next.checks.is_none() && next.threads.is_none() {
            break;
        }
    }
    Ok(reading.done())
}

/// One page of an answer as [`look`] reads it, for the fuzzer.
#[doc(hidden)]
pub fn look_in(body: &[u8], pull: &Pull) -> Option<Look> {
    let mut reading = Reading::default();
    let reply = Reply {
        body: body.to_vec(),
        ..Reply::default()
    };
    reading.add(&Next::ALL, &reply, &pull.place).ok()?;
    reading.done()
}

#[derive(Debug, Deserialize)]
struct Found {
    repository: Option<HasPulls>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HasPulls {
    name_with_owner: Option<String>,
    pull_requests: Option<Nodes<OnePull>>,
    parent: Option<Box<HasPulls>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OnePull {
    url: Option<String>,
    head_ref_name: Option<String>,
    head_repository: Option<InPlace>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InPlace {
    name_with_owner: Option<String>,
}

/// The open pull request of `branch` as it was pushed to `from`: there, or in
/// the repository that is a fork of.
pub fn find(ask: &dyn Ask, from: &Place, branch: &str) -> Result<Option<Pull>, Trouble> {
    let (owner, repo) = from.repo.split_once('/').unwrap_or_default();
    let body = json!({
        "query": FIND,
        "variables": { "owner": owner, "repo": repo, "branch": branch },
    });
    let reply = ask.api(&Api {
        path: "graphql",
        body: Some(body.to_string()),
    })?;
    let page: Answered<Found> = serde_json::from_slice(&reply.body).map_err(|_| Trouble::Unread)?;
    let faults = page.errors.unwrap_or_default();
    let Some(here) = page.data.and_then(|d| d.repository) else {
        return Err(trouble(&faults, reply.reset));
    };
    // Another person's fork can have a branch of the same name. And the
    // repository can have another name by now than the remote says.
    let name = here.name_with_owner.unwrap_or_else(|| from.repo.clone());
    let its = |p: &OnePull| {
        p.head_ref_name.as_deref() == Some(branch)
            && p.head_repository
                .as_ref()
                .and_then(|r| r.name_with_owner.as_deref())
                .is_some_and(|n| n.eq_ignore_ascii_case(&name))
    };
    let parent = here.parent;
    let all = [here.pull_requests, parent.and_then(|p| p.pull_requests)];
    let mut found = all.into_iter().flatten().flat_map(Nodes::all).filter(its);
    // The newest comes first.
    let url = found.find_map(|p| p.url);
    Ok(url
        .and_then(|u| Pull::parse(&u, Kind::GitHub))
        .filter(|p| p.place.host == from.host))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Answers one request after another, and notes what was asked.
    pub(crate) struct Script {
        answers: RefCell<Vec<Value>>,
        pub(crate) asked: RefCell<Vec<Value>>,
    }

    impl Script {
        pub(crate) fn new(answers: Vec<Value>) -> Self {
            Self {
                answers: RefCell::new(answers),
                asked: RefCell::default(),
            }
        }
    }

    impl Ask for Script {
        fn api(&self, req: &Api<'_>) -> super::super::tool::Answer {
            assert_eq!(req.path, "graphql");
            let body = req.body.as_deref().expect("a question");
            let body: Value = serde_json::from_str(body).expect("json");
            self.asked.borrow_mut().push(body["variables"].clone());
            let mut left = self.answers.borrow_mut();
            assert!(!left.is_empty(), "one question too many");
            Ok(Reply {
                body: left.remove(0).to_string().into_bytes(),
                ..Reply::default()
            })
        }
        fn log(&self, _: &str, _: &mut dyn FnMut(&[u8])) -> Result<(), Trouble> {
            Err(Trouble::Gone)
        }
    }

    pub(crate) fn pull() -> Pull {
        Pull::parse("https://github.com/o/r/pull/12", Kind::GitHub).expect("one")
    }

    /// A check run as GitHub gives it.
    fn run(name: &str, status: &str, conclusion: Option<&str>, started: Option<&str>) -> Value {
        json!({
            "__typename": "CheckRun",
            "name": name,
            "status": status,
            "conclusion": conclusion,
            "startedAt": started,
            "completedAt": null,
            "detailsUrl": "https://github.com/o/r/actions/runs/21/job/94599319428",
            "title": null,
            "summary": null,
            "checkSuite": {
                "app": { "slug": "github-actions" },
                "workflowRun": { "event": "pull_request", "workflow": { "name": "CI" } },
            },
        })
    }

    fn comment(id: &str, who: &str, can_push: bool, body: &str) -> Value {
        json!({
            "id": id,
            "url": format!("https://github.com/o/r/pull/12#discussion_r{id}"),
            "state": "SUBMITTED",
            "body": body,
            "createdAt": "2026-12-27T10:00:00Z",
            "lastEditedAt": null,
            "isMinimized": false,
            "viewerDidAuthor": false,
            "authorAssociation": "CONTRIBUTOR",
            "author": { "__typename": "User", "login": who },
            "pullRequestReview": { "authorCanPushToRepository": can_push },
        })
    }

    /// A whole answer, with these checks.
    pub(crate) fn answer(head: &str, checks: Vec<Value>, next: Option<&str>) -> Value {
        json!({ "data": {
            "rateLimit": { "cost": 1, "remaining": 4990, "resetAt": "2026-12-27T11:00:00Z" },
            "repository": { "pullRequest": {
                "url": "https://github.com/o/r/pull/12",
                "title": "Fix the login",
                "state": "OPEN",
                "isDraft": false,
                "mergeable": "MERGEABLE",
                "headRefName": "termos/fix-login",
                "headRefOid": head,
                "isCrossRepository": false,
                "headRepositoryOwner": { "login": "o" },
                "commits": { "nodes": [{ "commit": {
                    "oid": head,
                    "statusCheckRollup": { "contexts": {
                        "pageInfo": { "hasNextPage": next.is_some(), "endCursor": next },
                        "nodes": checks,
                    } },
                    "checkSuites": { "nodes": [] },
                } }] },
                "reviewThreads": {
                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                    "nodes": [],
                },
                "reviews": { "totalCount": 0, "nodes": [] },
                "comments": { "totalCount": 0, "nodes": [] },
            } },
        } })
    }

    fn pr(answer: &mut Value) -> &mut Value {
        &mut answer["data"]["repository"]["pullRequest"]
    }

    fn look_at(answers: Vec<Value>) -> Look {
        look(&Script::new(answers), &pull()).expect("an answer")
    }

    fn stands(l: &Look) -> Vec<(&str, Stand)> {
        let all = l.checks.as_ref().expect("checks").iter();
        all.map(|c| (c.name.as_str(), c.stand)).collect()
    }

    #[test]
    fn each_state_means_what_the_table_says() {
        use Stand::{Cancelled, Failed, Passed, Person, Running, Skipped, Unknown};
        for (status, conclusion, stand) in [
            ("COMPLETED", Some("SUCCESS"), Passed),
            ("COMPLETED", Some("FAILURE"), Failed),
            ("COMPLETED", Some("TIMED_OUT"), Failed),
            ("COMPLETED", Some("STARTUP_FAILURE"), Failed),
            ("COMPLETED", Some("ACTION_REQUIRED"), Person),
            ("COMPLETED", Some("SKIPPED"), Skipped),
            ("COMPLETED", Some("NEUTRAL"), Skipped),
            ("COMPLETED", Some("CANCELLED"), Cancelled),
            ("COMPLETED", Some("STALE"), Unknown),
            ("COMPLETED", Some("SOMETHING_NEW"), Unknown),
            ("COMPLETED", None, Unknown),
            ("WAITING", None, Person),
            ("QUEUED", None, Running),
            ("IN_PROGRESS", None, Running),
            ("PENDING", None, Running),
            ("REQUESTED", None, Running),
            ("SOMETHING_NEW", None, Unknown),
        ] {
            let l = look_at(vec![answer(
                "a",
                vec![run("t", status, conclusion, None)],
                None,
            )]);
            assert_eq!(stands(&l), [("t", stand)], "{status} {conclusion:?}");
        }
        for (state, stand) in [
            ("SUCCESS", Passed),
            ("FAILURE", Failed),
            ("ERROR", Failed),
            ("PENDING", Running),
            ("EXPECTED", Unknown),
            ("SOMETHING_NEW", Unknown),
        ] {
            let status = json!({
                "__typename": "StatusContext",
                "context": "ci/other",
                "state": state,
                "description": "3 of them",
                "targetUrl": "https://ci.example.com/7",
                "createdAt": "2026-12-27T10:00:00Z",
            });
            let l = look_at(vec![answer("a", vec![status], None)]);
            assert_eq!(stands(&l), [("ci/other", stand)], "{state}");
            let c = &l.checks()[0];
            assert_eq!(c.link, "https://ci.example.com/7");
            assert_eq!(c.job, None, "of another service");
            let quiet = matches!(stand, Passed | Running);
            assert_eq!(c.says, if quiet { "" } else { "3 of them" });
        }
    }

    #[test]
    fn a_rerun_takes_the_place_of_the_old_one() {
        let (early, late) = ("2026-12-27T10:00:00Z", "2026-12-27T10:05:00Z");
        let failed = || run("test", "COMPLETED", Some("FAILURE"), Some(early));
        let fine = || run("test", "COMPLETED", Some("SUCCESS"), Some(late));
        for checks in [vec![failed(), fine()], vec![fine(), failed()]] {
            assert_eq!(
                stands(&look_at(vec![answer("a", checks, None)])),
                [("test", Stand::Passed)]
            );
        }
        // One that waits for a runner has not started, and is the newest.
        let queued = || run("test", "QUEUED", None, None);
        for checks in [vec![failed(), queued()], vec![queued(), failed()]] {
            assert_eq!(
                stands(&look_at(vec![answer("a", checks, None)])),
                [("test", Stand::Running)]
            );
        }
        // The same name in another workflow is another check.
        let mut other = fine();
        other["checkSuite"]["workflowRun"]["workflow"]["name"] = "Nightly".into();
        let l = look_at(vec![answer("a", vec![failed(), other], None)]);
        assert_eq!(l.checks().len(), 2);
        assert_eq!(l.checks()[0].label(), "test (CI)");
    }

    #[test]
    fn a_check_on_the_second_page_fails_the_pull_request() {
        let ok = |n: &str| run(n, "COMPLETED", Some("SUCCESS"), None);
        let bad = run("last", "COMPLETED", Some("FAILURE"), None);
        let ask = Script::new(vec![
            answer("a", vec![ok("one")], Some("c1")),
            answer("a", vec![bad], None),
        ]);
        let l = look(&ask, &pull()).expect("fine");
        assert_eq!(
            stands(&l),
            [("last", Stand::Failed), ("one", Stand::Passed)]
        );
        let asked = ask.asked.borrow();
        assert_eq!(asked[1]["checks"], "c1");
        assert_eq!(
            (&asked[1]["wantTalk"], &asked[1]["wantThreads"]),
            (&json!(false), &json!(false)),
            "what is there is not asked again"
        );
        // Pages of two commits do not go together.
        let l = look_at(vec![
            answer("a", vec![ok("one")], Some("c1")),
            answer("b", vec![ok("two")], None),
            answer("b", vec![ok("new")], None),
        ]);
        assert_eq!(
            (l.head.as_str(), stands(&l)),
            ("b", vec![("new", Stand::Passed)])
        );
        // Of more threads than are read it is said how many.
        let page = |i: usize| {
            let mut a = answer("a", Vec::new(), None);
            let threads = &mut pr(&mut a)["reviewThreads"];
            let resolved = json!({ "id": i.to_string(), "isResolved": true });
            threads["nodes"] = json!([resolved, resolved]);
            threads["totalCount"] = 100.into();
            threads["pageInfo"] = json!({ "hasNextPage": true, "endCursor": "t" });
            a
        };
        let ask = Script::new((0..THREAD_PAGES).map(page).collect());
        let l = look(&ask, &pull()).expect("fine");
        assert_eq!(
            (l.resolved, l.older),
            (2 * THREAD_PAGES, 100 - 2 * THREAD_PAGES)
        );
        assert_eq!(ask.asked.borrow()[1]["wantChecks"], false);
        // There are always more.
        let endless = (0..CHECK_PAGES).map(|i| answer("a", vec![ok(&i.to_string())], Some("c")));
        let l = look_at(endless.collect());
        assert_eq!(l.checks, Err("there are more than 1000".into()));
    }

    #[test]
    fn an_error_is_not_no_checks() {
        // GitHub gives what the token may see, and says what it may not.
        let mut some = answer("a", Vec::new(), None);
        pr(&mut some)["commits"]["nodes"][0]["commit"]["statusCheckRollup"] = Value::Null;
        let none = look_at(vec![some.clone()]);
        assert_eq!(none.checks, Ok(Vec::new()));
        some["errors"] = json!([{
            "type": "FORBIDDEN",
            "path": ["repository", "pullRequest", "commits", "nodes", 0, "commit", "statusCheckRollup"],
            "message": "Resource not accessible by personal access token",
        }]);
        let l = look_at(vec![some]);
        assert_eq!(
            l.checks,
            Err("Resource not accessible by personal access token".into())
        );
        assert_eq!(l.title, "Fix the login", "the rest is there");
        let l = look_at(vec![answer("a", vec![Value::Null], None)]);
        assert!(l.checks.is_err());

        let fails = |answer: Value| look(&Script::new(vec![answer]), &pull()).expect_err("none");
        let nothing = |kind: &str| {
            json!({
                "data": { "repository": null },
                "errors": [{ "type": kind, "message": "no" }],
            })
        };
        assert_eq!(fails(nothing("NOT_FOUND")), Trouble::Gone);
        assert_eq!(fails(nothing("RATE_LIMITED")), Trouble::Limited(None));
        assert_eq!(fails(nothing("OTHER")), Trouble::Refused("no".into()));
        assert_eq!(fails(json!([1])), Trouble::Unread);
        // Nor is it no reviews: a verdict would go, and be news when it is back.
        let mut some = answer("a", Vec::new(), None);
        pr(&mut some)["reviews"] = Value::Null;
        assert_eq!(fails(some.clone()), Trouble::Unread);
        some["errors"] =
            json!([{ "path": ["repository", "pullRequest", "reviews"], "message": "no" }]);
        assert_eq!(fails(some), Trouble::Refused("no".into()));
    }

    #[test]
    fn a_run_that_waits_for_approval_is_said() {
        let mut a = answer("a", Vec::new(), None);
        let run = |url: &str| json!({ "url": url, "event": "pull_request", "workflow": { "name": "CI" } });
        pr(&mut a)["commits"]["nodes"][0]["commit"]["checkSuites"]["nodes"] = json!([
            { "conclusion": "ACTION_REQUIRED", "workflowRun": run("https://github.com/o/r/actions/runs/21") },
            // One of an app that never says a word.
            { "conclusion": null, "workflowRun": null },
            { "conclusion": "ACTION_REQUIRED", "workflowRun": null },
        ]);
        let l = look_at(vec![a]);
        assert_eq!(stands(&l), [("CI", Stand::Person)]);
        assert_eq!(l.checks()[0].link, "https://github.com/o/r/actions/runs/21");
    }

    #[test]
    fn an_unsent_review_stays_private() {
        let mut a = answer("a", Vec::new(), None);
        let mut draft = comment("9", "you", true, "not sent yet");
        draft["state"] = "PENDING".into();
        draft["viewerDidAuthor"] = true.into();
        let thread = |id: &str, resolved: bool, comments: Vec<Value>| {
            json!({
                "id": id,
                "isResolved": resolved,
                "isOutdated": false,
                "path": "src/login.rs",
                "line": null,
                "originalLine": 12,
                "comments": { "totalCount": comments.len(), "nodes": comments },
            })
        };
        let alice = || comment("1", "alice", true, "use a constant");
        pr(&mut a)["reviewThreads"]["nodes"] = json!([
            thread("t1", false, vec![alice(), draft.clone()]),
            thread("t2", false, vec![draft]),
            thread("t3", true, vec![alice()]),
            thread(
                "t4",
                false,
                vec![alice(), comment("2", "eve", false, "and this")]
            ),
        ]);
        let review = |who: &str, state: &str, body: &str| {
            json!({
                "id": format!("{who} {state}"),
                "url": "https://github.com/o/r/pull/12#pullrequestreview-1",
                "state": state,
                "body": body,
                "submittedAt": "2026-12-27T10:00:00Z",
                "lastEditedAt": null,
                "isMinimized": false,
                "viewerDidAuthor": who == "you",
                "authorAssociation": "MEMBER",
                "authorCanPushToRepository": true,
                "author": { "__typename": "User", "login": who },
            })
        };
        pr(&mut a)["reviews"] = json!({ "totalCount": 61, "nodes": [
            review("alice", "CHANGES_REQUESTED", "see below"),
            review("bob", "APPROVED", ""),
            review("alice", "COMMENTED", ""),
            review("carol", "APPROVED", ""),
            review("carol", "DISMISSED", ""),
            review("you", "APPROVED", ""),
            review("you", "PENDING", "my draft"),
        ] });
        let mut bot = comment("5", "helper", false, "coverage is 80 %");
        bot["author"]["__typename"] = "Bot".into();
        bot["pullRequestReview"] = Value::Null;
        let mut gone = comment("6", "x", false, "hello");
        gone["author"] = Value::Null;
        gone["pullRequestReview"] = Value::Null;
        pr(&mut a)["comments"] = json!({ "totalCount": 2, "nodes": [bot, gone] });

        let l = look_at(vec![a]);
        let is: Vec<(&str, RemarkKind, usize, bool)> = l
            .remarks
            .iter()
            .map(|r| (r.id.as_str(), r.kind, r.says.len(), r.chosen()))
            .collect();
        assert_eq!(
            is,
            [
                ("t1", RemarkKind::Thread, 1, true),
                ("t4", RemarkKind::Thread, 2, false),
                ("alice CHANGES_REQUESTED", RemarkKind::Review, 1, false),
                ("5", RemarkKind::Talk, 1, false),
                ("6", RemarkKind::Talk, 1, false),
            ]
        );
        assert_eq!(l.remarks[0].place, Some(("src/login.rs".into(), Some(12))));
        assert!(l.remarks[3].says[0].bot && l.remarks[4].says[0].who == "ghost");
        assert_eq!((l.resolved, l.older), (1, 54));
        assert_eq!(
            l.verdicts,
            [
                ("alice".into(), Verdict::WantsChanges),
                ("bob".into(), Verdict::Approved)
            ]
        );
    }

    #[test]
    fn the_job_is_read_from_its_link() {
        let place = pull().place;
        let of = |link: &str| job_of(link, &place);
        let log = Some("repos/o/r/actions/jobs/94599319428/logs".to_owned());
        assert_eq!(
            of("https://github.com/o/r/actions/runs/21/job/94599319428"),
            log
        );
        assert_eq!(
            of("https://github.com/O/R/actions/runs/21/job/94599319428?pr=12#step:4:7"),
            log
        );
        for none in [
            "https://github.com/x/r/actions/runs/21/job/9",
            "https://evil.example.com/o/r/actions/runs/21/job/9",
            "https://github.com/o/r/actions/runs/21/job/9/../../x",
            "https://github.com/o/r/actions/runs/21/job/-9",
            "https://github.com/o/r/actions/runs/21",
            "https://github.com/o/r/runs/9",
            "http://github.com/o/r/actions/runs/21/job/9",
            "",
        ] {
            assert_eq!(of(none), None, "{none}");
        }
    }

    #[test]
    fn a_pull_request_is_found_by_its_branch() {
        let one = |url: &str, branch: &str, from: &str| {
            json!({
                "url": url,
                "number": 1,
                "headRefName": branch,
                "headRefOid": "a",
                "headRepository": { "nameWithOwner": from },
            })
        };
        let place = Place {
            repo: "You/r".into(),
            ..pull().place
        };
        let found = |here: Vec<Value>, parent: Value| {
            let a = json!({ "data": { "repository": {
                "pullRequests": { "nodes": here },
                "parent": parent,
            } } });
            find(&Script::new(vec![a]), &place, "fix").expect("fine")
        };
        let parent =
            |all: Vec<Value>| json!({ "nameWithOwner": "up/r", "pullRequests": { "nodes": all } });
        assert_eq!(found(Vec::new(), Value::Null), None);
        let up = "https://github.com/up/r/pull/7";
        // Another one's fork has a branch of that name too.
        let other = one("https://github.com/up/r/pull/8", "fix", "eve/r");
        assert_eq!(
            found(
                Vec::new(),
                parent(vec![other.clone(), one(up, "fix", "you/r")])
            ),
            Pull::parse(up, Kind::GitHub)
        );
        assert_eq!(found(vec![other], Value::Null), None);
        assert_eq!(
            found(
                vec![one("https://evil.example.com/o/r/pull/7", "fix", "you/r")],
                Value::Null
            ),
            None
        );
        let gone = json!({ "data": { "repository": null }, "errors": [{ "type": "NOT_FOUND" }] });
        assert_eq!(
            find(&Script::new(vec![gone]), &place, "fix"),
            Err(Trouble::Gone)
        );
        // The remote has a name that GitHub only forwards from.
        let url = "https://github.com/you/new/pull/9";
        let renamed = json!({ "data": { "repository": {
            "nameWithOwner": "you/new",
            "pullRequests": { "nodes": [one(url, "fix", "you/new")] },
            "parent": null,
        } } });
        assert_eq!(
            find(&Script::new(vec![renamed]), &place, "fix"),
            Ok(Pull::parse(url, Kind::GitHub))
        );
    }
}
