// SPDX-License-Identifier: GPL-3.0-or-later
//! Plans that stop in the middle and go on, and those that wait their turn
//! (M12f, D-179), with stand-ins for the CLIs.
#![cfg(unix)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Fixture, coding, file, finished, fixture, git, until};
use serde_json::json;
use termos_harness::kept::{Kept, Stand, Start, now};
use termos_harness::plan::Plan;
use termos_harness::queue::Plans;
use termos_harness::runner::{Context, Harness, Phase, RunView, TaskState};

/// Its first round does the half, and reaches the limit.
const HALF: &str = "case $round in\n\
    1) echo half > work; echo LIMIT;;\n\
    *) cat work > whole; echo rest >> whole; echo finished;;\n\
    esac\n";

const CLAUDE: &str = "[harness]\nchecks = false\n[harness.backends.codex]\ndisabled = true\n";

/// Its plans are kept.
fn keeping(work: &str, config: &str) -> (Fixture, Plans) {
    let mut f = fixture(work, &[], config);
    let plans = Plans::new(&f.ctx.state_dir);
    f.ctx.plans = Some(plans.clone());
    f.allow();
    (f, plans)
}

fn resets(f: &Fixture, at: i64) {
    std::fs::write(f.bin.join("resets"), at.to_string()).expect("write");
}

fn kept(plans: &Plans, id: &str) -> Kept {
    plans.store().load(id).expect("kept")
}

/// The file of a plan once it is so: it is written just after the window shows
/// it.
fn kept_when(plans: &Plans, id: &str, ok: impl Fn(&Kept) -> bool) -> Kept {
    let start = std::time::Instant::now();
    loop {
        let k = kept(plans, id);
        if ok(&k) {
            return k;
        }
        assert!(start.elapsed() < common::T, "{k:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn kept_over(plans: &Plans, id: &str) -> Kept {
    kept_when(plans, id, |k| k.is_over() && plans.get(id).is_none())
}

fn paused(h: &Harness) -> RunView {
    until(h, "a pause", |v| matches!(v.phase, Phase::Paused { .. }))
}

fn phase(v: &RunView) -> (bool, bool, &str) {
    match &v.phase {
        Phase::Paused { why, until, waits } => (*waits, until.is_some(), why),
        p => panic!("{p:?}"),
    }
}

/// The settings and stand-ins of `f`, for plans without a window.
fn can_run(f: &Fixture, plans: &Plans) {
    let ctx = Context {
        plans: None,
        ..f.ctx.clone()
    };
    plans.can_run(Arc::new(move |project| {
        Ok(Context {
            project: project.to_owned(),
            ..ctx.clone()
        })
    }));
}

#[test]
fn at_a_limit_it_waits_and_goes_on_where_it_was() {
    let (f, plans) = keeping("", CLAUDE);
    // With the margin: two seconds after each.
    let soon = format!(
        "echo $(($(date +%s) - 28)) > '{}'\n{HALF}",
        f.bin.join("resets").display()
    );
    common::script(&f.bin.join("do"), &soon);
    let h = f.start(json!([coding("t1", &[]), coding("t2", &["t1"])]));
    let v = paused(&h);
    assert_eq!(
        phase(&v),
        (true, true, "Claude Code reached its plan's limit")
    );
    let t = &v.tasks[0];
    assert_eq!(t.state, TaskState::Waiting);
    assert_eq!(t.pause.as_ref().expect("pause").who, "Claude Code");
    let k = kept_when(&plans, &v.id, |k| matches!(k.stand, Stand::Waits { .. }));
    let begun = k.tasks[0].begun.clone().expect("begun");
    assert_eq!(begun.session.as_deref(), Some("s-t1"));
    assert!(begun.limit && begun.worktree.is_some());
    assert!(plans.store().is_held(&v.id) && plans.get(&v.id).is_some());

    // The second one reaches it as well, and it waits again.
    let v = finished(&h);
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    assert_eq!(file(&v, "whole"), "half\nrest\n");
    let calls = f.calls();
    let t1: Vec<&str> = calls.lines().filter(|l| l.contains(" t1 ")).collect();
    assert_eq!(t1.len(), 2, "{calls}");
    assert!(!t1[0].contains("resume") && t1[1].contains("--resume s-t1"));
    let told = f.prompt("t1", 2);
    assert!(told.starts_with("You were stopped in the middle of this task: your plan's"));
    let k = kept_over(&plans, &v.id);
    assert_eq!(k.stand, Stand::Finished { failed: 0 });
    assert_eq!(k.done(), 2);
    assert!(!plans.store().is_held(&v.id) && plans.get(&v.id).is_none());
    let audit = f.audit();
    assert!(audit.contains("paused: Claude Code reached") && audit.contains("goes on"));
    // Nothing is left of its worktrees but the plan's.
    let trees = git(&f.project, &["worktree", "list"]);
    assert_eq!(trees.lines().count(), 2, "{trees}");
}

#[test]
fn another_backend_takes_it_before_anybody_waits() {
    let config = "[harness]\norder = [\"claude\", \"codex\"]\nchecks = false\n";
    let (f, _plans) = keeping(HALF, config);
    resets(&f, now() + 3600);
    let v = finished(&f.start(json!([coding("t1", &[])])));
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    assert_eq!(v.tasks[0].backend.as_deref(), Some("codex"));
}

#[test]
fn a_far_reset_is_asked_about_and_a_plan_can_be_left_for_later() {
    let (f, plans) = keeping(HALF, CLAUDE);
    resets(&f, now() + 3 * 24 * 3600);
    let h = f.start(json!([coding("t1", &[])]));
    let v = paused(&h);
    assert!(!phase(&v).0);
    assert!(v.attention().is_some());
    let id = v.id.clone();
    // Not now: the window is free, and the plan is still there.
    h.leave();
    until(&h, "nothing", |v| v.phase == Phase::Idle);
    let k = kept_when(&plans, &id, |k| k.held.is_some());
    assert_eq!(k.held.as_deref(), Some("you said not now"));
    assert!(!plans.store().is_held(&id));
    drop(h);
    can_run(&f, &plans);
    let h = plans.take(&id, true).expect("taken");
    let v = finished(&h);
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    assert_eq!(file(&v, "whole"), "half\nrest\n");
}

#[test]
fn a_paused_plan_can_be_stopped_and_its_work_brought_back() {
    let (f, plans) = keeping(HALF, CLAUDE);
    let h = f.start(json!([coding("t1", &[]), coding("t2", &["t1"])]));
    let v = paused(&h);
    // An older one does not say when it resets.
    assert!(!phase(&v).1);
    h.stop(None);
    let v = finished(&h);
    assert_eq!(v.phase, Phase::Finished { failed: 2 });
    let k = kept_over(&plans, &v.id);
    assert_eq!(k.stand, Stand::Finished { failed: 2 });
    let refs = git(&f.project, &["for-each-ref", "--format=%(refname)"]);
    let left = refs
        .lines()
        .find(|r| r.contains("archive") || r.ends_with("-t1"));
    let left = left.unwrap_or_else(|| panic!("{refs}"));
    assert_eq!(
        git(&f.project, &["show", &format!("{left}:work")]),
        "half\n"
    );
}

/// A closed window does not end what it began.
#[test]
fn it_goes_on_without_its_window() {
    let (f, plans) = keeping("sleep 1\necho x > a\necho done\n", CLAUDE);
    let h = f.start(json!([coding("t1", &[])]));
    let id = until(&h, "a start", |v| v.phase == Phase::Running).id;
    let mut app = termos_harness::app::HarnessApp::show(h.clone());
    termos_core::app::App::catch_up(&mut app);
    drop((app, h));
    let h = plans.get(&id).expect("it runs");
    assert_eq!(finished(&h).phase, Phase::Finished { failed: 0 });
}

/// Not a test: a TermOS that is killed while a plan runs.
#[test]
#[ignore = "started by the one below"]
fn a_termos_that_is_killed() {
    let get = |n: &str| std::path::PathBuf::from(std::env::var_os(n).expect(n));
    let mut f = fixture("", &[], CLAUDE);
    // The other's world.
    f.ctx.state_dir = get("KILLED_STATE");
    f.ctx.data_dir = Some(get("KILLED_DATA"));
    f.ctx.project = get("KILLED_PROJECT");
    f.ctx.programs = common::stand_ins(get("KILLED_BIN"));
    f.ctx.plans = Some(Plans::new(&f.ctx.state_dir));
    let h = f.start(json!([coding("t1", &[]), coding("t2", &["t1"])]));
    finished(&h);
}

#[test]
fn what_was_cut_off_asks_and_goes_on() {
    const WORK: &str = "case $task$round in\n\
        t11) echo first > a; echo done;;\n\
        t21) echo half > work; exec sleep 300;;\n\
        t22) cat work > whole; echo rest >> whole; echo finished;;\n\
        esac\n";
    let (f, plans) = keeping(WORK, CLAUDE);
    let mut child = std::process::Command::new(std::env::current_exe().expect("me"))
        .args(["--exact", "a_termos_that_is_killed", "--ignored"])
        .env("KILLED_STATE", &f.ctx.state_dir)
        .env("KILLED_DATA", f.ctx.data_dir.as_ref().expect("data"))
        .env("KILLED_PROJECT", &f.project)
        .env("KILLED_BIN", &f.bin)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("child");
    let start = std::time::Instant::now();
    let there = || {
        let trees = git(&f.project, &["worktree", "list", "--porcelain"]);
        let mut trees = trees.lines().filter_map(|l| l.strip_prefix("worktree "));
        let began = trees.any(|t| std::path::Path::new(t).join("work").exists());
        let known = |k: &Kept| k.tasks[1].begun.as_ref()?.session.clone();
        began
            && plans
                .store()
                .all()
                .first()
                .is_some_and(|k| known(k).is_some())
    };
    while !there() {
        assert!(start.elapsed() < common::T, "it does not begin");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Hard, as when a computer is switched off.
    child.kill().expect("kill");
    child.wait().expect("wait");
    let k = plans.store().all().remove(0);
    assert_eq!((&k.stand, k.done()), (&Stand::Running, 1));
    assert!(!plans.store().is_held(&k.id));
    // The agent is still at work.
    let marks = || {
        let all = std::fs::read_dir(plans.store().dir())
            .expect("plans")
            .flatten();
        let all = all.filter(|e| e.file_name().to_string_lossy().ends_with(".agent"));
        all.map(|e| std::fs::read_to_string(e.path()).expect("read"))
            .collect::<Vec<_>>()
    };
    let [pid] = &marks()[..] else {
        panic!("{:?}", marks())
    };
    let pid = rustix::process::Pid::from_raw(pid.parse().expect("a number")).expect("an id");
    assert!(rustix::process::test_kill_process_group(pid).is_ok());

    can_run(&f, &plans);
    plans.serve().expect("queue");
    let start = std::time::Instant::now();
    let h = loop {
        if let Some(h) = plans.get(&k.id) {
            break h;
        }
        assert!(start.elapsed() < common::T, "nobody takes it up");
        std::thread::sleep(Duration::from_millis(20));
    };
    let v = paused(&h);
    assert_eq!(phase(&v), (false, false, "TermOS ended while it ran"));
    assert_eq!(v.tasks[0].state, TaskState::Done);
    h.go_on();
    let v = finished(&h);
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    assert_eq!(
        (file(&v, "a"), file(&v, "whole")),
        ("first\n".into(), "half\nrest\n".into())
    );
    let calls = f.calls();
    assert_eq!(calls.lines().count(), 3, "what is done stays: {calls}");
    assert!(
        calls
            .lines()
            .last()
            .expect("a call")
            .contains("--resume s-t2")
    );
    assert!(marks().is_empty());
}

fn approve(ctx: &Context, id: &str, start: Start) -> String {
    let h = Harness::start(ctx.clone()).expect("start");
    let plan: Plan = serde_json::from_value(json!({
        "goal": format!("goal {id}"), "summary": "s", "tasks": [coding(id, &[])],
    }))
    .expect("plan");
    h.load(plan).expect("load");
    let id = h.view.lock().expect("view").id.clone();
    h.queue(start);
    until(&h, "the queue", |v| v.phase == Phase::Idle);
    id
}

#[test]
fn queued_plans_run_one_after_the_other() {
    const WORK: &str = "[ -f $bin/busy ] && echo both >> $bin/wrong\n\
        touch $bin/busy; sleep 0.3; ls > seen; echo x > $task; rm $bin/busy; echo done\n";
    let mut f = fixture("", &[], CLAUDE);
    let work = WORK.replace("$bin", &f.bin.display().to_string());
    common::script(&f.bin.join("do"), &work);
    let plans = Plans::new(&f.ctx.state_dir);
    f.ctx.plans = Some(plans.clone());
    f.allow();
    let first = approve(&f.ctx, "a1", Start::At(now() + 1));
    let second = approve(&f.ctx, "a2", Start::After(first.clone()));
    let third = approve(&f.ctx, "a3", Start::After("gone".into()));
    assert_eq!(f.calls(), "", "nothing starts before somebody serves them");
    can_run(&f, &plans);
    plans.serve().expect("queue");
    let start = std::time::Instant::now();
    let over = |id: &str| kept(&plans, id).is_over();
    while !over(&second) {
        assert!(start.elapsed() < common::T, "{:?}", plans.store().all());
        std::thread::sleep(Duration::from_millis(50));
    }
    // One that comes later is seen as well.
    let fourth = approve(&f.ctx, "a4", Start::Turn);
    while !over(&fourth) {
        assert!(start.elapsed() < common::T, "{:?}", plans.store().all());
        std::thread::sleep(Duration::from_millis(50));
    }
    let order: Vec<String> = f
        .calls()
        .lines()
        .map(|l| l.split(' ').nth(1).expect("a task").to_owned())
        .collect();
    assert_eq!(order, ["a1", "a2", "a4"]);
    assert!(!f.bin.join("wrong").exists());
    let result = |id: &str, name: &str| {
        let branch = kept(&plans, id).branch.expect("a branch");
        git(&f.project, &["show", &format!("{branch}:{name}")])
    };
    assert!(result(&second, "seen").contains("a1"), "on top of it");
    assert!(!result(&fourth, "seen").contains("a1"));
    let k = kept(&plans, &third);
    assert_eq!(k.held.as_deref(), Some("the plan gone is gone"));
}
