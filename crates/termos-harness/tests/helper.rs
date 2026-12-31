// SPDX-License-Identifier: GPL-3.0-or-later
//! A task that an agent in a window hands to another CLI (D-179), with
//! stand-ins for the CLIs.
#![cfg(unix)]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fixture, fixture, git};
use serde_json::Value;
use termos_core::agents::{Agents, Answer, Kind, Question, Row};
use termos_harness::helper::Wanted;
use termos_harness::queue::Plans;
use termos_harness::runner::Context;

const NOW: Duration = Duration::ZERO;

struct World {
    f: Fixture,
    plans: Plans,
    list: Agents,
}

fn world(work: &str, config: &str) -> World {
    let f = fixture(work, &[], config);
    let plans = Plans::new(&f.ctx.state_dir);
    let list = Agents::default();
    let ctx = Context {
        list: Some(list.clone()),
        ..f.ctx.clone()
    };
    plans.can_run(Arc::new(move |project| {
        Ok(Context {
            project: project.to_owned(),
            ..ctx.clone()
        })
    }));
    World { f, plans, list }
}

impl World {
    fn wanted(&self, kind: &str) -> Wanted {
        Wanted {
            who: "claude in 1:api".into(),
            cli: Some("claude".into()),
            pane: 7,
            boxed: false,
            to: None,
            kind: kind.into(),
            title: "Look at it".into(),
            prompt: "Look at all of main.rs.".into(),
            folder: self.f.project.clone(),
            within: None,
        }
    }

    fn asked(&self) -> (Row, Question) {
        let start = Instant::now();
        loop {
            let rows = self.list.rows();
            let mut open = rows.iter().filter(|r| r.question.is_some());
            if let Some(r) = open.next() {
                return (r.clone(), r.question.clone().expect("one"));
            }
            assert!(start.elapsed() < common::T, "nothing is asked");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn end(&self, id: &str) -> Value {
        self.plans.wait_for_helper(7, id, common::T).expect("known")
    }
}

#[test]
fn it_starts_with_a_yes_and_who_asked_hears_the_answer() {
    let w = world("echo 'Two bugs.'\n", "");
    let id = w.plans.ask_helper(&w.wanted("review")).expect("asked");
    let (row, q) = w.asked();
    assert_eq!(row.kind, Kind::Plan);
    assert!(
        q.text()
            .starts_with("a helper, Codex CLI: Look at it\nLook at all of main.rs.")
    );
    let more: Vec<String> = q.more().iter().map(|(l, t)| format!("{l}: {t}")).collect();
    let at = w.f.project.canonicalize().expect("path");
    let may = format!("it may: read {}, and change nothing", at.display());
    assert_eq!(more, ["asked by: claude in 1:api", &may]);
    let now = w.plans.wait_for_helper(7, &id, NOW).expect("known");
    assert_eq!(now["state"], "asking");
    assert_eq!(w.f.calls(), "", "nothing runs before the answer");
    // Only the window that asked.
    assert!(w.plans.wait_for_helper(8, &id, NOW).is_err());
    w.list.answer(q.id(), Answer::Allow).expect("open");
    let end = w.end(&id);
    assert_eq!(
        (&end["state"], &end["text"]),
        (&"done".into(), &"Two bugs.\n".into())
    );
    assert!(end["branch"].is_null());
    assert!(w.f.calls().starts_with("codex t1 1 "), "the other one");
    // It can be fetched again, and the plan is in the list.
    assert_eq!(w.end(&id), end);
    let k = w.plans.store().load(&id).expect("kept");
    assert_eq!(k.asked_by.as_deref(), Some("claude in 1:api"));
    let audit = w.f.audit();
    assert!(audit.contains("asks for a helper") && audit.contains("you said yes"));
}

#[test]
fn a_no_and_silence_are_the_same() {
    let w = world("echo never\n", "");
    let id = w.plans.ask_helper(&w.wanted("review")).expect("asked");
    let (row, q) = w.asked();
    w.list.answer(q.id(), Answer::Deny).expect("open");
    assert_eq!(w.end(&id)["state"], "refused");
    assert!(w.list.answer(q.id(), Answer::Allow).is_err(), "once");
    let start = Instant::now();
    while w.list.rows().iter().any(|r| r.key == row.key) {
        assert!(start.elapsed() < common::T, "its row stays");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Nobody may be asked at all.
    let w = world("echo never\n", "[harness]\nask-minutes = 0\n");
    let id = w.plans.ask_helper(&w.wanted("review")).expect("asked");
    let end = w.end(&id);
    assert_eq!(end["state"], "refused");
    assert_eq!(w.f.calls(), "");
    // Nor about more than can be read.
    let w = world("echo never\n", "");
    let long = Wanted {
        prompt: "x\n".repeat(60_000),
        ..w.wanted("review")
    };
    let id = w.plans.ask_helper(&long).expect("asked");
    assert_eq!(w.end(&id)["state"], "refused");
}

#[test]
fn what_it_changes_waits_for_the_user() {
    let w = world(
        "echo new > made; echo Done.\n",
        "[harness]\nhelpers = \"allow\"\nworktrees = false\n",
    );
    std::fs::write(w.f.project.join("mine"), "x").expect("write");
    let id = w.plans.ask_helper(&w.wanted("coding")).expect("asked");
    let end = w.end(&id);
    assert_eq!(end["state"], "done", "{end}");
    assert!(
        !w.f.project.join("made").exists(),
        "not in the user's folder"
    );
    let branch = end["branch"].as_str().expect("a branch");
    assert_eq!(
        git(&w.f.project, &["show", &format!("{branch}:made")]),
        "new\n"
    );
    assert!(end["notes"].to_string().contains("not committed"), "{end}");
}

#[test]
fn a_sandboxed_agent_always_asks() {
    let w = world("echo x\n", "[harness]\nhelpers = \"allow\"\n");
    let boxed = Wanted {
        boxed: true,
        within: Some(w.f.project.clone()),
        ..w.wanted("review")
    };
    let id = w.plans.ask_helper(&boxed).expect("asked");
    let (_, q) = w.asked();
    w.list.answer(q.id(), Answer::Deny).expect("open");
    assert_eq!(w.end(&id)["state"], "refused");
}

#[test]
fn what_no_helper_is_for() {
    let api = "[agents.providers.paid]\nkind = \"openai\"\nbase-url = \"http://127.0.0.1:9/v1\"\n\
        [harness.backends.paid]\nmodels = { balanced = \"fixture\", frontier = \"fixture\", fast = \"fixture\" }\n";
    let w = world("echo x\n", api);
    let err = |x: Wanted| w.plans.ask_helper(&x).expect_err("refused");
    assert!(
        err(Wanted {
            to: Some("paid".into()),
            ..w.wanted("review")
        })
        .contains("neither")
    );
    assert!(err(w.wanted("everything")).contains("no kind of task"));
    assert!(
        err(Wanted {
            prompt: " ".into(),
            ..w.wanted("review")
        })
        .contains("empty")
    );
    let nowhere = Wanted {
        folder: "/nowhere".into(),
        ..w.wanted("review")
    };
    assert!(err(nowhere).contains("not a folder"));
    let plain = tempfile::tempdir().expect("tempdir");
    let no_git = |kind| Wanted {
        folder: plain.path().to_owned(),
        ..w.wanted(kind)
    };
    assert!(err(no_git("coding")).contains("git repository"));
    // No CLI is left, and the API is no substitute.
    for cli in ["claude", "codex"] {
        std::fs::remove_file(w.f.bin.join(cli)).expect("remove");
    }
    assert!(err(w.wanted("review")).contains("is not installed"));
    let off = world("echo x\n", "[harness]\nhelpers = \"off\"\n");
    let e = off
        .plans
        .ask_helper(&off.wanted("review"))
        .expect_err("off");
    assert!(e.contains("switched this off"));
}

#[test]
fn only_so_many_at_once() {
    let w = world("echo x\n", "");
    let ids: Vec<String> = (0..3)
        .map(|_| w.plans.ask_helper(&w.wanted("review")).expect("asked"))
        .collect();
    assert!(
        w.plans
            .ask_helper(&w.wanted("review"))
            .expect_err("a fourth")
            .contains("3 helpers")
    );
    let (_, q) = w.asked();
    w.list.answer(q.id(), Answer::Deny).expect("open");
    let start = Instant::now();
    let refused =
        |id: &String| w.plans.wait_for_helper(7, id, NOW).expect("known")["state"] == "refused";
    while !ids.iter().any(refused) {
        assert!(start.elapsed() < common::T);
        std::thread::sleep(Duration::from_millis(10));
    }
    w.plans.ask_helper(&w.wanted("review")).expect("room again");
}

/// Its CLI's limit is told, not waited for: who asked decides.
#[test]
fn a_helper_at_its_limit_is_over() {
    let w = world("echo LIMIT\n", "[harness]\nhelpers = \"allow\"\n");
    std::fs::write(w.f.bin.join("resets"), "4000000000").expect("write");
    let to = Wanted {
        to: Some("claude".into()),
        ..w.wanted("review")
    };
    let id = w.plans.ask_helper(&to).expect("asked");
    let end = w.end(&id);
    assert_eq!(end["state"], "failed");
    assert!(end["text"].to_string().contains("limit"), "{end}");
    assert_eq!(w.f.calls().lines().count(), 1, "no other one instead");
}
