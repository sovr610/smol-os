// SPDX-License-Identifier: GPL-3.0-or-later
//! A question of an agent in a plan, out of TermOS's real sandbox (D-176): the
//! real binary as its helper and as the server that Claude Code asks, bubblewrap,
//! and the list of addresses. Claude Code itself is `talker.py` of the harness's
//! tests.
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use termos_ai::agent::SecretSlot;
use termos_core::agents::{Agents, Answer, Kind, Row};
use termos_core::config::Config;
use termos_core::config::agents::SecretStoreKind;
use termos_core::config::harness::BackendKind;
use termos_core::paths::Paths;
use termos_harness::backends::{ApiContext, Program, Programs};
use termos_harness::claude_box::Around;
use termos_harness::plan::Plan;
use termos_harness::runner::{Context, Harness, Phase};

const TERMOS: &str = env!("CARGO_BIN_EXE_termos");
const T: Duration = Duration::from_secs(60);

struct Claude(Program);

impl Programs for Claude {
    fn cli(&self, kind: BackendKind, _: Option<&str>) -> Result<Program, String> {
        match kind {
            BackendKind::Claude => Ok(self.0.clone()),
            _ => Err("not here".into()),
        }
    }
}

fn usable() -> bool {
    let out = Command::new(TERMOS).args(["sandbox", "status"]).output();
    let said = String::from_utf8_lossy(&out.expect("termos").stdout).into_owned();
    let works = said.contains("sandbox: bubblewrap") && !said.contains("older than");
    let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
    assert!(works || !must, "no sandbox here: {said}");
    if !works {
        eprintln!("skipped: {said}");
    }
    works
}

fn asked(list: &Agents, h: &Harness) -> Row {
    let start = Instant::now();
    loop {
        let rows = list.rows();
        // One that was answered stays in the list until its row is told.
        let open = |r: &&Row| r.question.as_ref().is_some_and(|q| q.can_answer());
        let of_a_task = |r: &&Row| open(r) && matches!(r.kind, Kind::Task { .. });
        if let Some(r) = rows.iter().find(of_a_task) {
            return r.clone();
        }
        let v = h.view.lock().expect("view").clone();
        let over = matches!(v.phase, Phase::Finished { .. });
        assert!(!over && start.elapsed() < T, "nothing is asked: {v:#?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_question_comes_out_of_the_sandbox() {
    if !usable() {
        return;
    }
    if termos_core::paths::current_uid() == 0 {
        eprintln!("skipped: root's Claude Code gets no sandbox");
        return;
    }
    // Not in `/tmp`, of which the sandbox has its own.
    let dir = tempfile::tempdir_in("/var/tmp").expect("tempdir");
    let at = |n: &str| dir.path().join(n);
    let (bin, project, account) = (at("bin"), at("project"), at("home/.claude"));
    for d in [&bin, &project, &account] {
        std::fs::create_dir_all(d).expect("mkdir");
    }
    let talker =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../termos-harness/tests/live/talker.py");
    let talker = std::fs::read_to_string(talker).expect("talker");
    // What it keeps has to be where it may write.
    let talker = talker.replace(
        "HERE = os.path.dirname(os.path.abspath(sys.argv[0]))",
        &format!("HERE = {:?}", account.display().to_string()),
    );
    common::write_script(
        &bin.join("claude"),
        &format!("#!/usr/bin/env python3\n{talker}"),
    );
    std::fs::write(
        account.join("script"),
        "ask cargo add x\nask cargo add y\nsay done\n",
    )
    .expect("write");
    let paths = Paths {
        config_dir: at("c"),
        state_dir: at("s"),
        runtime_dir: at("r"),
        data_dir: at("d"),
    };
    let program = Program {
        path: bin.join("claude"),
        version: Some("2.1.358".into()),
        config_dir: Some(account.clone()),
        around: Some(Around {
            helper: PathBuf::from(TERMOS),
            paths: paths.clone(),
            home: Some(at("home")),
            record_dir: None,
            state_file: Some(at("home/.claude.json")),
            shared: Vec::new(),
            profile: None,
        }),
        ..Program::default()
    };
    let config = "[harness]\norder = [\"claude\"]\nfallback = false\nclaude-box = \"required\"\nclaude-sandbox = \"off\"\n";
    let config = Config::parse(config, Path::new("config.toml")).expect("config");
    let list = Agents::default();
    let ctx = Context {
        api: Some(ApiContext {
            agents: config.agents.clone(),
            secrets: Arc::new(SecretSlot::new(SecretStoreKind::File, at("secrets"))),
            paths: paths.clone(),
            helper: Some(TERMOS.into()),
            config_file: None,
            home: Some(at("home")),
            record_dir: None,
            journal: None,
        }),
        config,
        programs: Arc::new(Claude(program)),
        state_dir: paths.state_dir.clone(),
        data_dir: Some(paths.data_dir.clone()),
        sandbox: None,
        list: Some(list.clone()),
        plans: None,
        journal: None,
        project,
    };
    let h = Harness::start(ctx).expect("start");
    let plan: Plan = serde_json::from_value(serde_json::json!({
        "goal": "g", "summary": "s",
        "tasks": [{"id": "t1", "kind": "search", "title": "Look", "prompt": "Look."}],
    }))
    .expect("plan");
    h.load(plan).expect("load");
    h.run();
    for (command, answer) in [
        ("cargo add x", Answer::Allow),
        ("cargo add y", Answer::Deny),
    ] {
        let q = asked(&list, &h).question.expect("a question");
        assert_eq!((q.text(), q.can_answer()), (command, true));
        // It is in a sandbox: nothing else is said of it.
        assert!(
            !q.more().iter().any(|(l, _)| l.contains("no sandbox")),
            "{:?}",
            q.more()
        );
        list.answer(q.id(), answer).expect("open");
        // The next one is another question.
        let start = Instant::now();
        while h.view.lock().expect("view").tasks[0]
            .asks
            .iter()
            .any(|(o, _)| o.id() == q.id())
        {
            assert!(start.elapsed() < T);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let start = Instant::now();
    let v = loop {
        let v = h.view.lock().expect("view").clone();
        if matches!(v.phase, Phase::Finished { .. }) {
            break v;
        }
        assert!(start.elapsed() < T, "{v:#?}");
        std::thread::sleep(Duration::from_millis(20));
    };
    let log = v.tasks[0]
        .log
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        v.tasks[0].result.as_deref(),
        Some("done / yes / no"),
        "{log}"
    );
    assert!(
        log.contains("Claude Code runs in TermOS's sandbox"),
        "{log}"
    );
    assert!(log.contains("reaches only what it needs"), "{log}");
    // What it left behind: no endpoint, no copy.
    let left = std::fs::read_dir(paths.runtime_dir.join("claude-box"));
    let left: Vec<_> = left
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}
