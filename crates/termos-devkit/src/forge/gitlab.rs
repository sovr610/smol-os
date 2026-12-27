// SPDX-License-Identifier: GPL-3.0-or-later
//! A merge request on GitLab, through its REST interface: the request, the
//! jobs of its newest pipeline, and the discussions.
//!
//! The pipeline's own status decides: only it knows which jobs count. The
//! jobs give the names, and the logs.

use std::collections::HashMap;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::look::{
    self, Check, Kind as RemarkKind, Look, Remark, Said, Stand, State, name, text, time,
};
use super::tool::{Api, Ask, Trouble};
use super::{Kind, Place, Pull, encoded};

/// The most pages of jobs (100 each), and of discussions: the last ones.
const JOB_PAGES: u32 = 10;
const TALK_PAGES: u32 = 5;
/// The most people whose rights are asked for in one look.
const PEOPLE: usize = 30;
/// GitLab's number for the role from which on one may push.
const DEVELOPER: i64 = 30;

/// What is asked only once.
#[derive(Debug, Default)]
pub struct Known {
    /// Whether somebody may write to the project.
    may_write: HashMap<u64, bool>,
    me: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct Request {
    title: Option<String>,
    state: Option<String>,
    draft: Option<bool>,
    sha: Option<String>,
    source_branch: Option<String>,
    has_conflicts: Option<bool>,
    head_pipeline: Option<Pipeline>,
}

#[derive(Debug, Deserialize)]
struct Pipeline {
    id: u64,
    sha: Option<String>,
    #[serde(rename = "ref")]
    of: Option<String>,
    status: Option<String>,
    /// A fork's pipeline is in the fork.
    project_id: Option<u64>,
    web_url: Option<String>,
}

impl Pipeline {
    /// Whether it ran on `head`. One on the merged result has a commit of its
    /// own.
    fn is_of(&self, head: &str) -> bool {
        let merged = |r: &str| r.ends_with("/merge") || r.ends_with("/train");
        self.sha.as_deref() == Some(head) || self.of.as_deref().is_some_and(merged)
    }
}

#[derive(Debug, Deserialize)]
struct Job {
    id: u64,
    name: Option<String>,
    stage: Option<String>,
    status: Option<String>,
    allow_failure: Option<bool>,
    web_url: Option<String>,
    failure_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Discussion {
    id: Option<String>,
    individual_note: Option<bool>,
    notes: Option<Vec<Note>>,
}

#[derive(Debug, Deserialize)]
struct Note {
    id: u64,
    body: Option<String>,
    author: Option<Person>,
    created_at: Option<String>,
    system: Option<bool>,
    resolvable: Option<bool>,
    resolved: Option<bool>,
    position: Option<Position>,
}

#[derive(Debug, Deserialize)]
struct Person {
    id: Option<u64>,
    username: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Position {
    old_path: Option<String>,
    new_path: Option<String>,
    old_line: Option<u32>,
    new_line: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct Member {
    access_level: Option<i64>,
}

fn read<T: DeserializeOwned>(body: &[u8]) -> Result<T, Trouble> {
    serde_json::from_slice(body).map_err(|_| Trouble::Unread)
}

fn get<T: DeserializeOwned>(ask: &dyn Ask, path: &str) -> Result<T, Trouble> {
    read(&ask.api(&Api::get(path))?.body)
}

/// What a pipeline's or a job's status means.
fn stands(status: Option<&str>) -> Stand {
    match status {
        Some("success") => Stand::Passed,
        Some("failed") => Stand::Failed,
        Some("skipped") => Stand::Skipped,
        Some("canceled") => Stand::Cancelled,
        Some("manual") => Stand::Person,
        Some(
            "created"
            | "waiting_for_resource"
            | "waiting_for_callback"
            | "preparing"
            | "pending"
            | "running"
            | "scheduled"
            | "canceling",
        ) => Stand::Running,
        _ => Stand::Unknown,
    }
}

/// Bots of a project or a group have such names; GitLab has no other word
/// for it here.
fn is_bot(name: &str) -> bool {
    let rest = name
        .strip_prefix("project_")
        .or_else(|| name.strip_prefix("group_"));
    let after = rest.map(|r| r.trim_start_matches(|c: char| c.is_ascii_digit()));
    rest.is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        && after.is_some_and(|a| a == "_bot" || a.starts_with("_bot"))
}

/// The checks of a pipeline: its jobs, as far as they agree with it.
fn checks(pipeline: &Pipeline, project: u64, jobs: Vec<Job>) -> Vec<Check> {
    let all = stands(pipeline.status.as_deref());
    let mut out: Vec<Check> = jobs
        .into_iter()
        .map(|j| {
            let stand = match stands(j.status.as_deref()) {
                Stand::Failed if j.allow_failure == Some(true) => Stand::Allowed,
                // Nobody has to start it: the pipeline goes on.
                Stand::Person if j.allow_failure == Some(true) => Stand::Skipped,
                s @ (Stand::Passed | Stand::Skipped | Stand::Failed) => s,
                // It has ended, whatever they say.
                _ if all == Stand::Passed || all == Stand::Failed => Stand::Skipped,
                s => s,
            };
            let failed = stand == Stand::Failed;
            Check {
                name: name(j.name.as_deref().unwrap_or("a job without a name")),
                workflow: name(j.stage.as_deref().unwrap_or_default()),
                stand,
                says: if failed {
                    text(&j.failure_reason.unwrap_or_default().replace('_', " "))
                } else {
                    String::new()
                },
                link: look::link(j.web_url.as_deref().unwrap_or_default()),
                job: Some(format!("projects/{project}/jobs/{}/trace", j.id)),
                log: None,
            }
        })
        .collect();
    let missing = match all {
        Stand::Passed | Stand::Skipped => None,
        s if out.iter().any(|c| c.stand == s) => None,
        Stand::Failed => Some("a pipeline it started"),
        _ => Some("the pipeline"),
    };
    if let Some(called) = missing {
        out.push(Check {
            name: called.into(),
            workflow: String::new(),
            stand: all,
            says: String::new(),
            link: look::link(pipeline.web_url.as_deref().unwrap_or_default()),
            job: None,
            log: None,
        });
    }
    out
}

fn jobs(ask: &dyn Ask, project: u64, pipeline: u64) -> Result<Vec<Job>, Trouble> {
    let mut out: Vec<Job> = Vec::new();
    for page in 1..=JOB_PAGES {
        let path = format!("projects/{project}/pipelines/{pipeline}/jobs?per_page=100&page={page}");
        let more: Vec<Job> = get(ask, &path)?;
        let last = more.len() < 100;
        out.extend(more);
        if last {
            break;
        }
    }
    Ok(out)
}

/// The last pages of the discussions, and how many are before them.
fn discussions(ask: &dyn Ask, mr: &str) -> Result<(Vec<Discussion>, usize), Trouble> {
    let path = |page: u32| format!("{mr}/discussions?per_page=100&page={page}");
    let first = ask.api(&Api::get(&path(1)))?;
    let pages = first.pages.unwrap_or(1).max(1);
    let from = pages.saturating_sub(TALK_PAGES - 1).max(1);
    let mut out = if from == 1 {
        read(&first.body)?
    } else {
        Vec::new()
    };
    for page in from.max(2)..=pages {
        let more: Vec<Discussion> = get(ask, &path(page))?;
        out.extend(more);
    }
    Ok((out, (from as usize - 1) * 100))
}

/// How `pull` stands now.
pub fn look(ask: &dyn Ask, pull: &Pull, known: &mut Known) -> Result<Look, Trouble> {
    let project = format!("projects/{}", encoded(&pull.place.repo, b""));
    let mr = format!("{project}/merge_requests/{}", pull.number);
    let request: Request = get(ask, &mr)?;
    let head = request.sha.unwrap_or_default();
    let mut its = None;
    let checks = match request.head_pipeline.filter(|p| p.is_of(&head)) {
        None => Ok(Vec::new()),
        Some(p) => {
            its = Some(p.id);
            match p.project_id {
                // Without the right to see them the pipeline has a status.
                Some(id) => match jobs(ask, id, p.id) {
                    Ok(all) => Ok(checks(&p, id, all)),
                    Err(Trouble::Gone | Trouble::Refused(_)) => Ok(checks(&p, id, Vec::new())),
                    Err(e) => return Err(e),
                },
                None => Err("GitLab does not say where its pipeline is".into()),
            }
        }
    };
    if known.me.is_none() {
        let me: Result<Person, Trouble> = get(ask, "user");
        match me {
            Ok(p) => known.me = p.id,
            // An account of a project's token has none.
            Err(Trouble::Gone | Trouble::Refused(_)) => {}
            Err(e) => return Err(e),
        }
    }
    let (all, older) = discussions(ask, &mr)?;
    let mut look = Look {
        state: match request.state.as_deref() {
            Some("merged") => State::Merged,
            Some("closed") => State::Closed,
            _ => State::Open,
        },
        draft: request.draft == Some(true),
        title: name(request.title.as_deref().unwrap_or_default()),
        head: name(&head),
        branch: name(request.source_branch.as_deref().unwrap_or_default()),
        conflicts: request.has_conflicts == Some(true),
        checks,
        remarks: Vec::new(),
        resolved: 0,
        older,
        verdicts: Vec::new(),
        pipeline: its,
        left: None,
    };
    let mut asked = 0;
    let mut may_write = |id: u64| -> Result<Option<bool>, Trouble> {
        if let Some(may) = known.may_write.get(&id) {
            return Ok(Some(*may));
        }
        asked += 1;
        if asked > PEOPLE {
            return Ok(None);
        }
        let member: Result<Member, Trouble> = get(ask, &format!("{project}/members/all/{id}"));
        let may = match member {
            Ok(m) => m.access_level.is_some_and(|l| l >= DEVELOPER),
            // No member of it.
            Err(Trouble::Gone) => false,
            Err(Trouble::Refused(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        known.may_write.insert(id, may);
        Ok(Some(may))
    };
    let me = known.me;
    for d in all {
        let mut notes = d.notes.unwrap_or_default();
        // What GitLab writes itself: "added 1 commit".
        notes.retain(|n| n.system != Some(true));
        let Some(first) = notes.first() else {
            continue;
        };
        let thread = d.individual_note != Some(true) && first.resolvable == Some(true);
        let open = |n: &Note| n.resolvable == Some(true) && n.resolved != Some(true);
        if thread && !notes.iter().any(open) {
            look.resolved += 1;
            continue;
        }
        let place = first.position.as_ref().and_then(|p| {
            let path = p.new_path.as_deref().or(p.old_path.as_deref())?;
            Some((look::line(path, 300), p.new_line.or(p.old_line)))
        });
        let link = look::link(&format!("{}#note_{}", pull.url(), first.id));
        let mut says = Vec::new();
        for n in notes {
            let (id, who) = n.author.map_or((None, None), |a| (a.id, a.username));
            let who = who.unwrap_or_else(|| "ghost".into());
            says.push(Said {
                id: n.id.to_string(),
                own: id.is_some() && id == me,
                bot: is_bot(&who),
                may_write: id.map(&mut may_write).transpose()?.flatten(),
                who: name(&who),
                at: time(n.created_at.as_deref()),
                edited: false,
                hidden: false,
                text: text(n.body.as_deref().unwrap_or_default()),
            });
        }
        look.remarks.push(Remark {
            id: d.id.unwrap_or_default(),
            kind: if thread {
                RemarkKind::Thread
            } else {
                RemarkKind::Talk
            },
            place,
            outdated: false,
            link,
            says,
            more: 0,
        });
    }
    // As on GitHub: what is on the code comes first.
    look.remarks.sort_by_key(|r| r.kind != RemarkKind::Thread);
    Ok(look.settle())
}

#[derive(Debug, Deserialize)]
struct Project {
    id: u64,
    forked_from_project: Option<Box<Project>>,
}

#[derive(Debug, Deserialize)]
struct Listed {
    web_url: Option<String>,
    source_project_id: Option<u64>,
}

/// The open merge request of `branch` as it was pushed to `from`: there, or
/// in the project that is a fork of.
pub fn find(ask: &dyn Ask, from: &Place, branch: &str) -> Result<Option<Pull>, Trouble> {
    let its: Project = get(ask, &format!("projects/{}", encoded(&from.repo, b"")))?;
    let parent = its.forked_from_project.map(|p| p.id);
    let branch = encoded(branch, b"");
    for project in [Some(its.id), parent].into_iter().flatten() {
        let path = format!(
            "projects/{project}/merge_requests?state=opened&source_branch={branch}&order_by=created_at&sort=desc&per_page=100"
        );
        let all: Vec<Listed> = get(ask, &path)?;
        let mut same = all
            .into_iter()
            .filter(|m| m.source_project_id == Some(its.id));
        let found = same
            .find_map(|m| m.web_url)
            .and_then(|u| Pull::parse(&u, Kind::GitLab))
            .filter(|p| p.place.host == from.host);
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// An answer to each question as [`look`] reads them, for the fuzzer.
#[doc(hidden)]
pub fn look_in(body: &[u8], pull: &Pull) -> Option<Look> {
    struct Same<'a>(&'a [u8]);
    impl Ask for Same<'_> {
        fn api(&self, req: &Api<'_>) -> super::tool::Answer {
            // One array of answers, by what is asked.
            let all: Vec<serde_json::Value> = read(self.0)?;
            let which = match req.path {
                p if p.contains("/discussions") => 1,
                p if p.contains("/jobs") => 2,
                p if p.contains("/members/") => 3,
                "user" => 4,
                _ => 0,
            };
            let body = all.get(which).ok_or(Trouble::Gone)?;
            Ok(super::tool::Reply {
                body: body.to_string().into_bytes(),
                ..super::tool::Reply::default()
            })
        }
        fn log(&self, _: &str, _: &mut dyn FnMut(&[u8])) -> Result<(), Trouble> {
            Err(Trouble::Gone)
        }
    }
    look(&Same(body), pull, &mut Known::default()).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::forge::tool::Reply;
    use serde_json::{Value, json};
    use std::cell::RefCell;

    /// Answers by what is asked, and counts.
    pub(crate) struct Lab {
        answers: Vec<(String, Value)>,
        pages: u32,
        pub(crate) asked: RefCell<Vec<String>>,
    }

    impl Lab {
        fn new(answers: &[(&str, Value)]) -> Self {
            Self {
                answers: answers
                    .iter()
                    .map(|(p, v)| ((*p).into(), v.clone()))
                    .collect(),
                pages: 1,
                asked: RefCell::default(),
            }
        }

        fn with(mut self, path: &str, answer: Value) -> Self {
            self.answers.insert(0, (path.into(), answer));
            self
        }

        fn count(&self, part: &str) -> usize {
            self.asked
                .borrow()
                .iter()
                .filter(|p| p.contains(part))
                .count()
        }
    }

    impl Ask for Lab {
        fn api(&self, req: &Api<'_>) -> super::super::tool::Answer {
            self.asked.borrow_mut().push(req.path.to_owned());
            let found = self
                .answers
                .iter()
                .find(|(p, _)| req.path.starts_with(p.as_str()));
            let (_, answer) = found.ok_or(Trouble::Gone)?;
            Ok(Reply {
                body: answer.to_string().into_bytes(),
                pages: Some(self.pages),
                reset: None,
            })
        }
        fn log(&self, _: &str, _: &mut dyn FnMut(&[u8])) -> Result<(), Trouble> {
            Err(Trouble::Gone)
        }
    }

    fn pull() -> Pull {
        Pull::parse("https://gitlab.com/g/s/r/-/merge_requests/3", Kind::GitLab).expect("one")
    }

    const MR: &str = "projects/g%2Fs%2Fr/merge_requests/3";

    fn request(pipeline: Value) -> Value {
        json!({
            "iid": 3,
            "title": "Fix the login",
            "state": "opened",
            "draft": false,
            "sha": "abc",
            "source_branch": "fix",
            "has_conflicts": false,
            "web_url": "https://gitlab.com/g/s/r/-/merge_requests/3",
            "head_pipeline": pipeline,
        })
    }

    fn pipeline(status: &str) -> Value {
        json!({
            "id": 70,
            "sha": "abc",
            "ref": "fix",
            "status": status,
            "project_id": 5,
            "web_url": "https://gitlab.com/g/s/r/-/pipelines/70",
        })
    }

    fn job(id: u64, name: &str, status: &str, may_fail: bool) -> Value {
        json!({
            "id": id,
            "name": name,
            "stage": "test",
            "status": status,
            "allow_failure": may_fail,
            "web_url": format!("https://gitlab.com/g/s/r/-/jobs/{id}"),
            "failure_reason": (status == "failed").then_some("script_failure"),
        })
    }

    /// A merge request with this pipeline and these jobs.
    fn lab(pipeline: Value, jobs: Vec<Value>) -> Lab {
        Lab::new(&[
            ("projects/g%2Fs%2Fr/merge_requests/3/discussions", json!([])),
            (MR, request(pipeline)),
            ("projects/5/pipelines/70/jobs", Value::Array(jobs)),
            ("user", json!({ "id": 1, "username": "you" })),
        ])
    }

    fn look_at(lab: &Lab) -> Look {
        look(lab, &pull(), &mut Known::default()).expect("an answer")
    }

    fn stands_in(l: &Look) -> Vec<(&str, Stand)> {
        let all = l.checks.as_ref().expect("checks").iter();
        all.map(|c| (c.name.as_str(), c.stand)).collect()
    }

    #[test]
    fn each_state_means_what_the_table_says() {
        use Stand::{Cancelled, Failed, Passed, Person, Running, Skipped, Unknown};
        for (status, stand) in [
            ("success", Passed),
            ("failed", Failed),
            ("created", Running),
            ("waiting_for_resource", Running),
            ("waiting_for_callback", Running),
            ("preparing", Running),
            ("pending", Running),
            ("running", Running),
            ("scheduled", Running),
            ("canceling", Running),
            ("manual", Person),
            ("skipped", Skipped),
            ("canceled", Cancelled),
            ("something_new", Unknown),
        ] {
            let l = look_at(&lab(pipeline(status), vec![job(1, "test", status, false)]));
            assert_eq!(stands_in(&l), [("test", stand)], "{status}");
        }
    }

    #[test]
    fn a_merged_results_pipeline_counts() {
        for of in ["refs/merge-requests/3/merge", "refs/merge-requests/3/train"] {
            let mut p = pipeline("failed");
            p["sha"] = "a commit of its own".into();
            p["ref"] = of.into();
            let l = look_at(&lab(p, vec![job(1, "test", "failed", false)]));
            assert_eq!(stands_in(&l), [("test", Stand::Failed)]);
            assert_eq!(l.pipeline, Some(70));
        }
    }

    #[test]
    fn an_old_pipeline_does_not() {
        let mut p = pipeline("success");
        p["sha"] = "the commit before".into();
        let ask = lab(p, vec![job(1, "test", "success", false)]);
        let l = look_at(&ask);
        assert_eq!((l.checks.clone(), l.pipeline), (Ok(Vec::new()), None));
        assert_eq!(ask.count("/jobs"), 0);
        assert_eq!(
            look_at(&lab(Value::Null, Vec::new())).checks,
            Ok(Vec::new())
        );
    }

    #[test]
    fn a_failure_that_is_allowed_fails_nothing() {
        let jobs = || {
            vec![
                job(1, "test", "success", false),
                job(2, "flaky", "failed", true),
                job(3, "deploy", "manual", true),
            ]
        };
        let l = look_at(&lab(pipeline("success"), jobs()));
        assert_eq!(
            stands_in(&l),
            [
                ("flaky", Stand::Allowed),
                ("deploy", Stand::Skipped),
                ("test", Stand::Passed)
            ]
        );
        // One it started, whose jobs are elsewhere, does fail it.
        let l = look_at(&lab(pipeline("failed"), jobs()));
        assert_eq!(stands_in(&l)[0], ("a pipeline it started", Stand::Failed));
        // All that is there has ended, and more is to come.
        let l = look_at(&lab(pipeline("running"), jobs()));
        assert_eq!(stands_in(&l)[0], ("the pipeline", Stand::Running));
        // It waits for somebody to start a job.
        let l = look_at(&lab(
            pipeline("manual"),
            vec![job(3, "deploy", "manual", false)],
        ));
        assert_eq!(stands_in(&l), [("deploy", Stand::Person)]);
    }

    #[test]
    fn a_forks_jobs_are_asked_of_the_fork() {
        let mut p = pipeline("failed");
        p["project_id"] = 99.into();
        let ask = lab(p, Vec::new()).with(
            "projects/99/pipelines/70/jobs",
            json!([job(8, "test", "failed", false)]),
        );
        let l = look_at(&ask);
        let c = &l.checks()[0];
        assert_eq!(c.job.as_deref(), Some("projects/99/jobs/8/trace"));
        // `test` in the stage `test` is named once.
        assert_eq!(c.label(), "test");
        assert_eq!(c.says, "script failure");
    }

    fn note(id: u64, who: (u64, &str), body: &str, more: &Value) -> Value {
        let mut n = json!({
            "id": id,
            "type": "DiffNote",
            "body": body,
            "author": { "id": who.0, "username": who.1 },
            "created_at": "2026-12-27T10:00:00.000Z",
            "updated_at": "2026-12-27T10:00:00.000Z",
            "system": false,
            "resolvable": true,
            "resolved": false,
        });
        if let (Some(n), Some(more)) = (n.as_object_mut(), more.as_object()) {
            n.extend(more.clone());
        }
        n
    }

    #[test]
    fn who_may_write_is_asked_once() {
        let at = json!({ "position": { "new_path": "src/login.rs", "new_line": 12, "old_path": "src/login.rs", "old_line": null } });
        let none = json!({});
        let talk = json!({ "resolvable": false, "type": null });
        let thread = |id: &str, notes: Vec<Value>| json!({ "id": id, "individual_note": false, "notes": notes });
        let (alice, eve, you) = ((7, "alice"), (8, "eve"), (1, "you"));
        let discussions = json!([
            { "id": "d0", "individual_note": true, "notes": [note(1, alice, "added 1 commit", &json!({ "system": true }))] },
            { "id": "d1", "individual_note": true, "notes": [note(2, alice, "nice", &talk)] },
            thread("d2", vec![note(3, alice, "use a constant", &at), note(4, you, "ok", &none)]),
            thread("d3", vec![note(5, alice, "why?", &at), note(6, eve, "and run this", &none)]),
            thread("d4", vec![note(7, alice, "done", &json!({ "resolved": true }))]),
            thread("d5", vec![note(8, (9, "project_5_bot_a1b2"), "lint", &none)]),
        ]);
        let ask = lab(Value::Null, Vec::new())
            .with(
                "projects/g%2Fs%2Fr/merge_requests/3/discussions",
                discussions,
            )
            .with(
                "projects/g%2Fs%2Fr/members/all/7",
                json!({ "access_level": 30 }),
            )
            .with(
                "projects/g%2Fs%2Fr/members/all/9",
                json!({ "access_level": 40 }),
            );
        let mut known = Known::default();
        let l = look(&ask, &pull(), &mut known).expect("fine");
        let is: Vec<(&str, bool)> = l
            .remarks
            .iter()
            .map(|r| (r.id.as_str(), r.chosen()))
            .collect();
        assert_eq!(
            is,
            [("d2", true), ("d3", false), ("d5", false), ("d1", false)]
        );
        assert_eq!(l.resolved, 1);
        let first = &l.remarks[0];
        assert_eq!(first.place, Some(("src/login.rs".into(), Some(12))));
        assert_eq!(first.link, format!("{}#note_3", pull().url()));
        assert!(first.says[1].own && l.remarks[2].says[0].bot);
        assert_eq!(l.remarks[1].says[1].may_write, Some(false), "no member");
        let asked = |ask: &Lab| (ask.count("/members/"), ask.count("user"));
        assert_eq!(asked(&ask), (4, 1));
        look(&ask, &pull(), &mut known).expect("fine");
        assert_eq!(asked(&ask), (4, 1), "each only once");
    }

    #[test]
    fn of_a_long_talk_the_last_pages_are_read() {
        let mut ask = lab(Value::Null, Vec::new());
        ask.pages = 9;
        let l = look_at(&ask);
        assert_eq!(l.older, 400);
        assert_eq!(ask.count("/discussions"), 6);
        assert_eq!(ask.count("page=9"), 1);
        assert_eq!(ask.count("&page=2"), 0);
    }

    #[test]
    fn a_merge_request_is_found_by_its_branch() {
        let from = Place {
            repo: "you/r".into(),
            ..pull().place
        };
        let mr = |n: u32, source: u64| json!({ "web_url": format!("https://gitlab.com/g/r/-/merge_requests/{n}"), "source_project_id": source });
        let ask = Lab::new(&[
            (
                "projects/you%2Fr",
                json!({ "id": 20, "forked_from_project": { "id": 5 } }),
            ),
            ("projects/20/merge_requests", json!([])),
            (
                "projects/5/merge_requests?state=opened&source_branch=fix%2Fa&",
                json!([mr(8, 21), mr(7, 20)]),
            ),
        ]);
        let found = find(&ask, &from, "fix/a").expect("fine").expect("one");
        assert_eq!((found.number, found.place.repo.as_str()), (7, "g/r"));
        assert_eq!(find(&Lab::new(&[]), &from, "x"), Err(Trouble::Gone));
    }
}
