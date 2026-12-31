// SPDX-License-Identifier: GPL-3.0-or-later
//! What the attack on kept plans, the queue and helpers found (M12f, D-182): each
//! of these failed once.
#![cfg(unix)]

mod common;
use common::{Fixture, coding, finished, fixture, git, until};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};
use termos_core::agents::Agents;
use termos_harness::helper::Wanted;
use termos_harness::kept::{Kept, Stand, Start, now};
use termos_harness::plan::Plan;
use termos_harness::queue::Plans;
use termos_harness::runner::{Context, Harness, Phase};

const CLAUDE: &str = "[harness]\nchecks = false\n[harness.backends.codex]\ndisabled = true\n";

fn keeping(work: &str, config: &str) -> (Fixture, Plans) {
    let mut f = fixture(work, &[], config);
    let plans = Plans::new(&f.ctx.state_dir);
    f.ctx.plans = Some(plans.clone());
    f.allow();
    (f, plans)
}
fn can_run(f: &Fixture, plans: &Plans, list: Option<Agents>) {
    let ctx = Context {
        plans: None,
        list,
        ..f.ctx.clone()
    };
    plans.can_run(Arc::new(move |project| {
        Ok(Context {
            project: project.to_owned(),
            ..ctx.clone()
        })
    }));
}
fn wanted(f: &Fixture, kind: &str) -> Wanted {
    Wanted {
        who: "claude in 1:api".into(),
        cli: Some("claude".into()),
        pane: 7,
        boxed: false,
        to: None,
        kind: kind.into(),
        title: "Look".into(),
        prompt: "Do it.".into(),
        folder: f.project.clone(),
        within: None,
    }
}
fn paused(h: &Harness) -> termos_harness::runner::RunView {
    until(h, "a pause", |v| matches!(v.phase, Phase::Paused { .. }))
}
fn load(ctx: &Context, tasks: serde_json::Value) -> Harness {
    let h = Harness::start(ctx.clone()).expect("start");
    let plan: Plan =
        serde_json::from_value(json!({"goal": "g", "summary": "s", "tasks": tasks})).expect("plan");
    h.load(plan).expect("load");
    h
}
fn approve(ctx: &Context, id: &str, start: Start) -> String {
    let h = load(ctx, json!([coding(id, &[])]));
    let id = h.view.lock().expect("view").id.clone();
    h.queue(start);
    until(&h, "the queue", |v| v.phase == Phase::Idle);
    id
}
fn wait(what: &str, secs: u64, ok: impl Fn() -> bool) -> bool {
    let s = Instant::now();
    while s.elapsed() < Duration::from_secs(secs) {
        if ok() {
            println!("{what}: yes after {:?}", s.elapsed());
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("{what}: not within {secs}s");
    false
}

#[test]
fn helper_in_a_repository_without_commits() {
    let f = fixture(
        "echo new > made; echo Done.\n",
        &[],
        "[harness]\nhelpers = \"allow\"\n",
    );
    let plans = Plans::new(&f.ctx.state_dir);
    can_run(&f, &plans, None);
    let empty = f.project.parent().expect("a parent").join("empty");
    std::fs::create_dir(&empty).expect("mkdir");
    git(&empty, &["init", "-q", "-b", "main"]);
    let into_it = Wanted {
        folder: empty.clone(),
        ..wanted(&f, "coding")
    };
    let why = plans.ask_helper(&into_it).expect_err("no copy of nothing");
    assert!(why.contains("has no commit yet"), "{why}");
    assert!(!empty.join("made").exists());
}

fn cut_off(
    f: &Fixture,
    plans: &Plans,
    asked_by: Option<&str>,
    kind: &str,
    backend: Option<&str>,
) -> String {
    let id = "20261231-1";
    let k: Kept = serde_json::from_value(json!({"version":1,"id":id,"project":f.project,"goal":"g","stand":"running",
        "created":1,"asked-by":asked_by,
        "tasks":[{"task":{"id":"t1","kind":kind,"title":"x","prompt":"Do.","depends_on":[],"backend":backend},"state":"running"}]})).expect("kept");
    plans.store().save(&k).expect("save");
    id.into()
}

#[test]
fn a_cut_off_helper_goes_on_as_a_plan() {
    let f = fixture(
        "[ $task = x ]; echo new > made; if [ -f LIM ]; then echo LIMIT; else echo Done.; fi\n",
        &[],
        "[harness]\nworktrees = false\n",
    );
    let plans = Plans::new(&f.ctx.state_dir);
    can_run(&f, &plans, None);
    let id = cut_off(
        &f,
        &plans,
        Some("claude in 1:api"),
        "coding",
        Some("claude"),
    );
    let h = plans.take(&id, true).expect("taken");
    finished(&h);
    assert!(!f.project.join("made").exists(), "a helper wrote in place");
}
#[test]
fn a_cut_off_helper_falls_back() {
    let f = fixture("echo LIMIT\n", &[], "");
    let plans = Plans::new(&f.ctx.state_dir);
    can_run(&f, &plans, None);
    let id = cut_off(
        &f,
        &plans,
        Some("claude in 1:api"),
        "review",
        Some("claude"),
    );
    let h = plans.take(&id, true).expect("taken");
    until(&h, "end", |v| {
        matches!(v.phase, Phase::Finished { .. })
            || matches!(v.phase, Phase::Paused { .. }) && !v.tasks[0].tried.is_empty()
    });
    assert!(!f.calls().contains("codex "), "went to another one");
}

#[test]
fn stopping_the_task_that_waits() {
    let work = "case $task in\n t1) echo LIMIT;;\n t2) sleep 3; echo x > b; echo done;; esac\n";
    let (f, _p) = keeping(work, CLAUDE);
    std::fs::write(f.bin.join("resets"), (now() + 1000).to_string()).expect("it is there");
    let h = f.start(json!([coding("t1", &[]), coding("t2", &[])]));
    until(&h, "t1 waits", |v| v.tasks[0].pause.is_some());
    h.stop(Some("t1"));
    let v = until(&h, "over", |v| !matches!(v.phase, Phase::Running));
    assert!(
        matches!(v.phase, Phase::Finished { .. }),
        "it waits for nobody"
    );
}

#[test]
fn after_a_plan_of_another_program() {
    let work =
        "sleep 2; date +%s.%N >> $0.$task; echo x > $task; date +%s.%N >> $0.$task; echo done\n";
    let (f, _a) = keeping(work, CLAUDE);
    let b = Plans::new(&f.ctx.state_dir);
    can_run(&f, &b, None);
    b.serve().expect("it is there");
    std::thread::sleep(Duration::from_millis(500));
    let h = f.start(json!([coding("a1", &[])]));
    let first = until(&h, "start", |v| {
        v.phase == Phase::Running && v.tasks[0].begun.is_some()
    })
    .id;
    let after = approve(&f.ctx, "a2", Start::After(first.clone()));
    let turn = approve(&f.ctx, "a3", Start::Turn);
    let k = |id: &str| b.store().load(id).expect("it is there");
    let early = wait("a3 starts while a1 works", 10, || {
        k(&turn).stand == Stand::Running
    });
    let still = k(&first).stand == Stand::Running;
    finished(&h);
    wait("a3 over", 20, || k(&turn).is_over());
    let ok = wait("a2 over", 15, || k(&after).is_over());
    assert!(!(early && still), "two at once");
    assert!(ok, "never started");
}
#[test]
fn after_alone_of_another_program() {
    let work = "sleep 2; echo x > $task; echo done\n";
    let (f, _a) = keeping(work, CLAUDE);
    let b = Plans::new(&f.ctx.state_dir);
    can_run(&f, &b, None);
    b.serve().expect("it is there");
    std::thread::sleep(Duration::from_millis(500));
    let h = f.start(json!([coding("a1", &[])]));
    let first = until(&h, "start", |v| {
        v.phase == Phase::Running && v.tasks[0].begun.is_some()
    })
    .id;
    let after = approve(&f.ctx, "a2", Start::After(first.clone()));
    finished(&h);
    let k = |id: &str| b.store().load(id).expect("it is there");
    let ok = wait("a2 over", 15, || k(&after).is_over());
    assert!(ok, "never started");
}

#[test]
fn the_next_server_takes_the_queue() {
    let (f, _a) = keeping("echo x > a; echo done\n", CLAUDE);
    let b = Plans::new(&f.ctx.state_dir);
    can_run(&f, &b, None);
    let first = termos_devkit::lock::hold(&b.store().dir().join("queue.lock"))
        .expect("it is there")
        .expect("it is there");
    b.serve().expect("it is there");
    let id = approve(&f.ctx, "a1", Start::At(now() + 2));
    std::thread::sleep(Duration::from_secs(1));
    drop(first); // The first server ends.
    assert!(
        wait("it starts", 10, || b
            .store()
            .load(&id)
            .expect("it is there")
            .is_over()),
        "nobody serves the queue"
    );
}

#[test]
fn one_that_is_held_keeps_no_other_from_its_time() {
    let (f, _a) = keeping("echo x > a; echo done\n", CLAUDE);
    let b = Plans::new(&f.ctx.state_dir);
    can_run(&f, &b, None);
    let one = approve(&f.ctx, "a1", Start::Turn);
    let two = approve(&f.ctx, "a2", Start::At(now() + 3));
    // `termos harness go-on a1` asks its question.
    let _held = b
        .store()
        .hold(&one)
        .expect("it is there")
        .expect("it is there");
    b.serve().expect("it is there");
    assert!(
        wait("a2", 12, || b
            .store()
            .load(&two)
            .expect("it is there")
            .is_over()),
        "its time was missed"
    );
}

#[test]
fn a_worktree_half_made() {
    let f = fixture("echo new > made; echo Done.\n", &[], CLAUDE);
    f.allow();
    let plans = Plans::new(&f.ctx.state_dir);
    can_run(&f, &plans, None);
    let id = cut_off(&f, &plans, None, "coding", None);
    git(&f.project, &["branch", &format!("termos/plan-{id}")]);
    let h = plans.take(&id, true).expect("taken");
    finished(&h);
    assert!(!f.project.join("made").exists(), "in place");
}

#[test]
fn view_and_list() {
    let (mut f, plans) = keeping("echo LIMIT\n", CLAUDE);
    let list = Agents::default();
    f.ctx.list = Some(list.clone());
    plans.tells(Arc::new(|_, _| {}));
    let h = f.start(json!([coding("t1", &[])]));
    paused(&h);
    std::thread::sleep(Duration::from_millis(300));
    let n = Arc::new(std::sync::atomic::AtomicU64::new(0));
    for who in 0..2 {
        let (h, p, n) = (h.clone(), plans.clone(), n.clone());
        std::thread::spawn(move || {
            for _ in 0.. {
                if who == 0 {
                    p.poke();
                } else {
                    h.unplaced();
                }
                n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }
    let mut last = 0;
    for s in 0..6 {
        std::thread::sleep(Duration::from_millis(500));
        let now = n.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            now != last,
            "deadlock in half second {s}, after {now} rounds"
        );
        last = now;
    }
}

#[test]
#[cfg(target_os = "linux")]
fn an_agent_writes_who_is_ended() {
    use std::os::unix::process::CommandExt as _;
    let dir = tempfile::tempdir().expect("it is there");
    let store = termos_harness::kept::Store::new(dir.path());
    let mut victim = std::process::Command::new("sleep")
        .arg("300")
        .process_group(0)
        .spawn()
        .expect("it is there");
    let mark = termos_harness::left::Mark::new(&store, "a").expect("it is there");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("it is there");
    rt.block_on(async {
        let mut cmd = tokio::process::Command::new("python3");
        cmd.args(["-c", "import os,sys,time\ntime.sleep(1)\nfor f in os.listdir('/proc/self/fd'):\n  try: p=os.readlink('/proc/self/fd/'+f)\n  except OSError: continue\n  if p.endswith('.agent'):\n    os.ftruncate(int(f),0); os.pwrite(int(f),sys.argv[1].encode(),0)\ntime.sleep(300)", &victim.id().to_string()]);
        cmd.process_group(0);
        mark.with(&mut cmd).expect("it is there");
        let mut child = cmd.spawn().expect("it is there");
        mark.is(child.id());
        drop(cmd);
        tokio::time::sleep(Duration::from_secs(3)).await;
        std::mem::forget(mark); // TermOS was killed (its own lock is on the same description).
        let r = tokio::task::spawn_blocking(move || termos_harness::left::end(&store, "a")).await.expect("it is there");
        println!("end: {r:?}");
        let _ = child.kill().await;
    });
    let dead = victim.try_wait().expect("it is there");
    if dead.is_none() {
        let _ = victim.kill();
    }
    assert!(dead.is_none(), "it ended another program");
}

#[test]
fn giving_up_keeps_what_cannot_be_committed() {
    let work = "echo work > important; git init -q lib; (cd lib; git -c user.name=a -c user.email=a@b commit -q --allow-empty -m own); echo LIMIT\n";
    let (f, _p) = keeping(work, CLAUDE);
    std::fs::write(f.bin.join("resets"), (now() + 1000).to_string()).expect("it is there");
    let h = f.start(json!([coding("t1", &[])]));
    let v = paused(&h);
    let tree = v.tasks[0]
        .begun
        .clone()
        .expect("it is there")
        .worktree
        .expect("it is there");
    h.stop(None);
    finished(&h);
    let trees = git(&f.project, &["worktree", "list"]);
    let refs = git(&f.project, &["for-each-ref", "--format=%(refname)"]);
    let archived = refs.lines().filter(|r| r.contains(&tree)).any(|r| {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(&f.project)
            .args(["show", &format!("{r}:important")])
            .output()
            .expect("it is there");
        o.status.success()
    });
    assert!(trees.contains(&tree) || archived, "its work is gone");
}
#[test]
fn a_worktree_that_is_gone() {
    let work = "case $round in 1) echo half > work; echo LIMIT;; *) ls; echo done;; esac\n";
    let (f, _p) = keeping(work, CLAUDE);
    let h = f.start(json!([coding("t1", &[])]));
    let v = paused(&h);
    let name = v.tasks[0]
        .begun
        .clone()
        .expect("it is there")
        .worktree
        .expect("it is there");
    let tree = v
        .worktree
        .clone()
        .expect("it is there")
        .path
        .parent()
        .expect("it is there")
        .join(&name);
    git(
        &f.project,
        &[
            "worktree",
            "remove",
            "--force",
            tree.to_str().expect("it is there"),
        ],
    );
    h.go_on();
    finished(&h);
    assert!(
        !f.prompt("t1", 2).contains("as you left it"),
        "the folder is new"
    );
}
#[test]
fn what_is_kept_of_a_conversation() {
    let work =
        "if [ $round = 1 ]; then echo bad > cases/new; else echo good > cases/new; fi; echo done\n";
    let (f, plans) = keeping(work, "[harness.backends.claude]\ndisabled = true\n");
    let h = f.start(json!([coding("t1", &[])]));
    let v = finished(&h);
    let _ = until(&h, "gone", |v| plans.get(&v.id).is_none());
    let k = plans.store().load(&v.id).expect("it is there");
    println!(
        "{}\ntask {:?}\nbegun {:?}",
        f.calls(),
        k.tasks[0].tokens,
        k.tasks[0].begun
    );
    assert_eq!(
        k.tasks[0].tokens,
        k.tasks[0].begun.clone().expect("it is there").tokens,
        "its second turn counts again"
    );
}
#[test]
fn a_submodule_survives_a_pause() {
    let mut f = fixture("", &[], CLAUDE);
    let lib = f.bin.join("lib");
    std::fs::create_dir(&lib).expect("it is there");
    git(&lib, &["init", "-q", "-b", "main"]);
    git(
        &lib,
        &[
            "-c",
            "user.name=a",
            "-c",
            "user.email=a@b",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ],
    );
    common::script(
        &f.bin.join("do"),
        &format!(
            "case $task in\n t1) git -c protocol.file.allow=always submodule add -q '{}' inner >&2; (cd inner; echo own > notes; git add notes; git -c user.name=a -c user.email=a@b commit -q -m own); echo x > one; echo done;;\n t2) if [ $round = 1 ]; then echo LIMIT; else echo ok > two; echo done; fi;; esac\n",
            lib.display()
        ),
    );
    let plans = Plans::new(&f.ctx.state_dir);
    f.ctx.plans = Some(plans.clone());
    f.allow();
    std::fs::write(f.bin.join("resets"), (now() + 1000).to_string()).expect("it is there");
    let h = f.start(json!([coding("t1", &[]), coding("t2", &["t1"])]));
    paused(&h);
    let find = || {
        let t = git(&f.project, &["worktree", "list", "--porcelain"]);
        t.lines()
            .filter_map(|l| l.strip_prefix("worktree "))
            .any(|t| std::path::Path::new(t).join("inner/notes").exists())
    };
    let was = find();
    h.go_on();
    finished(&h);
    assert!(was, "no test");
    assert!(find(), "the repository inside is gone");
}
#[test]
fn giving_up_ends_who_is_left() {
    let (f, plans) = keeping("echo x\n", CLAUDE);
    can_run(&f, &plans, None);
    let id = cut_off(&f, &plans, None, "coding", None);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("it is there");
    rt.block_on(async {
        let mark = termos_harness::left::Mark::new(plans.store(), &id).expect("it is there");
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("60").process_group(0).kill_on_drop(true);
        mark.with(&mut cmd).expect("it is there");
        let mut child = cmd.spawn().expect("it is there");
        mark.is(child.id());
        drop(cmd);
        // As if TermOS was killed: its own lock is gone, the file is there.
        let dir = plans.store().dir();
        let file = std::fs::read_dir(dir)
            .expect("plans")
            .flatten()
            .map(|e| e.path());
        let file = file
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e == "agent"));
        let (file, copy) = (file.expect("a mark"), dir.join("copy"));
        std::fs::hard_link(&file, &copy).expect("link");
        drop(mark);
        std::fs::rename(&copy, &file).expect("rename");
        let h = plans.take(&id, false).expect("it is there");
        paused(&h);
        h.stop(None);
        finished(&h);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            child.try_wait().expect("it is there").is_some(),
            "its agent works on"
        );
    });
}
#[test]
fn findings_and_who_reviewed() {
    let work = "case $task$round in\n t11) echo x > one; echo done;;\n t21) printf 'Bad.\\nFindings: 1\\n';;\n t12) sleep 4; echo y > one; echo repaired;;\n *) echo else; esac\n";
    let (f, plans) = keeping(
        work,
        "[harness]\nchecks = false\norder = [\"claude\", \"codex\"]\n",
    );
    let h = f.start(json!([coding("t1", &[]), {"id":"t2","kind":"review","title":"r","prompt":"Review.","depends_on":["t1"]}]));
    let id = until(&h, "back", |v| {
        f.calls().lines().count() >= 3 && v.phase == Phase::Running
    })
    .id;
    std::thread::sleep(Duration::from_secs(1));
    let k = plans.store().load(&id).expect("it is there");
    let b = k.tasks[1].begun.clone().expect("it is there");
    finished(&h);
    assert!(
        !(b.backend == "codex" && b.session.as_deref() == Some("s-t1")),
        "codex has Claude's session"
    );
}
#[test]
#[ignore]
fn child_that_ends() {
    let get = |n: &str| std::path::PathBuf::from(std::env::var_os(n).expect(n));
    let mut f = fixture("", &[], CLAUDE);
    f.ctx.state_dir = get("KILLED_STATE");
    f.ctx.data_dir = Some(get("KILLED_DATA"));
    f.ctx.project = get("KILLED_PROJECT");
    f.ctx.programs = common::stand_ins(get("KILLED_BIN"));
    f.ctx.plans = Some(Plans::new(&f.ctx.state_dir));
    let h = load(&f.ctx, json!([coding("t1", &[])]));
    let (tx, rx) = std::sync::mpsc::channel();
    h.set_waker(termos_core::app::AppWaker::new(move || {
        let _ = tx.send(());
    }));
    h.run();
    // As `follow` in termos-cli does.
    loop {
        let _ = rx.recv();
        if matches!(
            h.view.lock().expect("it is there").phase,
            Phase::Finished { .. }
        ) {
            break;
        }
    }
    println!("Finished: a line or two for the user");
    std::process::exit(0);
}
#[test]
fn the_command_line_ends_before_the_file_is_written() {
    let (f, plans) = keeping("echo x > a; echo done\n", CLAUDE);
    for _ in 0..15 {
        std::process::Command::new(std::env::current_exe().expect("it is there"))
            .args(["--exact", "child_that_ends", "--ignored"])
            .env("KILLED_STATE", &f.ctx.state_dir)
            .env("KILLED_DATA", f.ctx.data_dir.as_ref().expect("it is there"))
            .env("KILLED_PROJECT", &f.project)
            .env("KILLED_BIN", &f.bin)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("it is there");
    }
    let all = plans.store().all();
    let left = all.iter().filter(|k| !k.is_over()).count();
    assert_eq!(left, 0, "done, and asked about again");
}
#[test]
fn started_now_it_still_builds_on_the_other() {
    let (f, plans) = keeping("ls > seen; echo x > $task; echo done\n", CLAUDE);
    let h = f.start(json!([coding("a1", &[])]));
    let first = finished(&h).id;
    until(&h, "gone", |v| plans.get(&v.id).is_none());
    let two = approve(&f.ctx, "a2", Start::After(first));
    can_run(&f, &plans, None);
    let h = plans.take(&two, true).expect("it is there");
    let v = finished(&h);
    let seen = common::file(&v, "seen");
    assert!(seen.contains("a1"), "not on top of it");
}
/// A folder in the workspace that leads out of it.
#[test]
fn a_link_out_of_the_folder() {
    let f = fixture("echo done\n", &[], "");
    let plans = Plans::new(&f.ctx.state_dir);
    can_run(&f, &plans, Some(Agents::default()));
    let other = f.project.parent().expect("a parent").join("other/api");
    std::fs::create_dir_all(&other).expect("mkdir");
    let link = f.project.join("api");
    std::os::unix::fs::symlink(&other, &link).expect("link");
    let through = Wanted {
        boxed: true,
        folder: link,
        within: Some(f.project.clone()),
        ..wanted(&f, "review")
    };
    let why = plans.ask_helper(&through).expect_err("it leads out");
    assert!(why.contains("outside of the folder"), "{why}");
    // Who says nothing of where it may be, may be nowhere.
    let nowhere = Wanted {
        within: None,
        folder: f.project.clone(),
        ..through
    };
    assert!(plans.ask_helper(&nowhere).is_err());
}
