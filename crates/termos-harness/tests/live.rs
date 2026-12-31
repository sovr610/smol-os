// SPDX-License-Identifier: GPL-3.0-or-later
//! Talking with the CLIs while they work (D-176): sessions of the real ones,
//! recorded by `.github/scripts/trial-live` (Claude Code 2.1.307 and 2.1.358,
//! Codex 0.148.0 and 0.180.0, against a stand-in for the model), played to TermOS's side; and
//! whole plans with stand-ins that hold up their end of the talk.

use std::collections::BTreeMap;

use serde_json::Value;
use termos_harness::events::{Event, Failure};
use termos_harness::live::{Step, Talk, claude, codex};

/// Plays a recorded session. TermOS's own lines take the place of the recorded
/// ones: what was answered to the `turn/start` there is answered to ours. Before
/// the recording's line `at` the user says `text`.
struct Player {
    talk: Talk,
    /// Our requests: method and id, those without an answer yet.
    ours: Vec<(String, Value)>,
    /// The recording's: the method of each id.
    theirs: BTreeMap<String, String>,
    /// The ids that Claude Code's messages have there and here.
    names: Vec<String>,
    all: Vec<Step>,
    sent: Vec<Value>,
}

impl Player {
    fn new(talk: Talk) -> Self {
        let mut p = Self {
            talk,
            ours: Vec::new(),
            theirs: BTreeMap::new(),
            names: Vec::new(),
            all: Vec::new(),
            sent: Vec::new(),
        };
        let first = p.talk.begin();
        p.send(&first);
        p
    }

    fn send(&mut self, line: &str) {
        let v: Value = serde_json::from_str(line).expect("a line of JSON");
        assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
        if let (Some(m), Some(id)) = (v["method"].as_str(), v.get("id")) {
            self.ours.push((m.to_owned(), id.clone()));
        }
        if let Some(name) = v["uuid"].as_str() {
            self.names.push(name.to_owned());
        }
        self.sent.push(v);
    }

    fn say(&mut self, text: &str) {
        for line in self.talk.say(7, text) {
            self.send(&line);
        }
    }

    fn play(&mut self, recorded: &str, before: impl Fn(&Value) -> bool, text: &str) {
        let mut said = text.is_empty();
        for line in recorded.lines() {
            let (from, json) = line.split_at(2);
            let mut v: Value = serde_json::from_str(json).expect("recorded JSON");
            if !said && before(&v) {
                said = true;
                self.say(text);
            }
            if from == "> " {
                if let (Some(m), Some(id)) = (v["method"].as_str(), v.get("id")) {
                    self.theirs.insert(id.to_string(), m.to_owned());
                }
                continue;
            }
            if v["isReplay"] == true {
                // In the order in which they were sent.
                v["uuid"] = self.names.remove(0).into();
            }
            if v.get("method").is_none()
                && let Some(id) = v.get("id")
            {
                let method = &self.theirs[&id.to_string()];
                let Some(at) = self.ours.iter().position(|(m, _)| m == method) else {
                    continue;
                };
                // Of two of the same kind the recording's first was a wrong one.
                if method == "turn/steer" && v.get("error").is_some() {
                    continue;
                }
                v["id"] = self.ours.remove(at).1;
            }
            let step = self.talk.line(&v.to_string());
            for line in &step.send {
                self.send(line);
            }
            let over = step.over;
            self.all.push(step);
            if over {
                return;
            }
        }
        panic!("the talk is not over");
    }

    fn events(&self) -> Vec<&Event> {
        self.all.iter().flat_map(|s| &s.events).collect()
    }

    fn read(&self) -> Vec<u64> {
        self.all.iter().flat_map(|s| s.read.clone()).collect()
    }

    fn results(&self) -> Vec<(&str, bool)> {
        let all = self.events().into_iter();
        all.filter_map(|e| match e {
            Event::Result { text, error, .. } => Some((text.as_str(), *error)),
            _ => None,
        })
        .collect()
    }

    fn methods(&self) -> Vec<&str> {
        let all = self.sent.iter();
        all.filter_map(|v| v["method"].as_str()).collect()
    }
}

fn wanted(asks: bool) -> codex::Wanted {
    codex::Wanted {
        prompt: "begin".into(),
        writes: true,
        asks,
        ..codex::Wanted::default()
    }
}

fn with_codex(asks: bool) -> Player {
    Player::new(Talk::codex(wanted(asks)))
}

fn with_claude() -> Player {
    Player::new(Talk::Claude(claude::Talk::new("begin".into())))
}

fn is_command(v: &Value) -> bool {
    v["method"] == "item/completed" && v["params"]["item"]["type"] == "commandExecution"
}

#[test]
fn codex_answers_and_says_what_it_used() {
    let mut p = with_codex(false);
    p.play(include_str!("live/codex-turns.jsonl"), |_| false, "");
    assert_eq!(p.results(), [("the answer", false)]);
    assert_eq!(
        p.methods(),
        ["initialize", "initialized", "thread/start", "turn/start"]
    );
    let start = &p.sent[2]["params"];
    // Never where it works: Codex would write down that the project is trusted.
    assert!(start.get("cwd").is_none(), "{start}");
    assert_eq!(start["approvalPolicy"], "never");
    assert_eq!(start["sandbox"], "workspace-write");
    assert!(p.events().iter().any(|e| matches!(
        e,
        Event::Started {
            session: Some(_),
            ..
        }
    )));
    let used = p.events().into_iter().rev().find_map(|e| match e {
        Event::Usage(t) => Some(t.total()),
        _ => None,
    });
    assert_eq!(used, Some(12));
}

#[test]
fn codex_reads_a_message_in_the_same_turn() {
    let mut p = with_codex(false);
    p.play(
        include_str!("live/codex-steer.jsonl"),
        is_command,
        "STEER to the left",
    );
    assert_eq!(p.results(), [("the answer", false)]);
    let steer = p.sent.last().expect("sent");
    assert_eq!(steer["method"], "turn/steer");
    assert!(steer["params"]["expectedTurnId"].is_string());
}

/// The turn is over before the message comes: another one begins with it.
#[test]
fn codex_gets_a_late_message_in_a_turn_of_its_own() {
    let recorded = include_str!("live/codex-turns.jsonl");
    let mut p = with_codex(false);
    // Just before the end of the first turn.
    p.play_until_over_twice(recorded);
    assert_eq!(
        p.methods(),
        [
            "initialize",
            "initialized",
            "thread/start",
            "turn/start",
            "turn/steer",
            "turn/start"
        ]
    );
    assert_eq!(p.results(), [("the answer", false), ("the answer", false)]);
}

impl Player {
    /// The recording has two turns. The user speaks at the end of the first one,
    /// and Codex answers that there is no turn to steer.
    fn play_until_over_twice(&mut self, recorded: &str) {
        let mut turns = 0;
        for line in recorded.lines() {
            let (from, json) = line.split_at(2);
            let mut v: Value = serde_json::from_str(json).expect("recorded JSON");
            if from == "> " {
                if let (Some(m), Some(id)) = (v["method"].as_str(), v.get("id")) {
                    self.theirs.insert(id.to_string(), m.to_owned());
                }
                continue;
            }
            if v["method"] == "turn/completed" {
                turns += 1;
                if turns == 1 {
                    self.say("too late");
                    let (_, id) = self.ours.pop().expect("a steer");
                    let no = serde_json::json!({ "id": id, "error": { "message": "no active turn to steer" } });
                    // The end of the turn comes first, then the refusal.
                    let step = self.talk.line(&v.to_string());
                    for line in &step.send {
                        self.send(line);
                    }
                    self.all.push(step);
                    let step = self.talk.line(&no.to_string());
                    assert!(step.send.is_empty(), "it is sent once");
                    continue;
                }
            }
            if v.get("method").is_none()
                && let Some(id) = v.get("id")
            {
                let method = self.theirs[&id.to_string()].clone();
                let at = self.ours.iter().position(|(m, _)| *m == method);
                v["id"] = self.ours.remove(at.expect("ours")).1;
            }
            let step = self.talk.line(&v.to_string());
            for line in &step.send {
                self.send(line);
            }
            self.all.push(step);
        }
    }
}

#[test]
fn codex_asks_and_gets_the_users_answer() {
    for (recorded, text, detail) in [
        (
            include_str!("live/codex-asks-accept.jsonl"),
            "/bin/bash -lc 'python3 wait.py 0'",
            "It needs the network.",
        ),
        (include_str!("live/codex-asks-change.jsonl"), "create ", ""),
    ] {
        let mut p = with_codex(true);
        p.play(recorded, |_| false, "");
        assert_eq!(p.sent[2]["params"]["approvalPolicy"], "on-request");
        assert_eq!(p.sent[2]["params"]["approvalsReviewer"], "user");
        let wishes: Vec<_> = p.all.iter().flat_map(|s| &s.wishes).collect();
        assert_eq!(wishes.len(), 1);
        let shown = wishes[0].shown.as_ref().expect("whole");
        assert!(shown.text.starts_with(text), "{}", shown.text);
        assert!(
            shown.more[0].0.contains("outside of"),
            "{:?}",
            shown.more[0]
        );
        assert!(shown.more.iter().any(|(_, t)| t == detail));
        assert!(shown.question(None).is_some());
    }
}

/// Nobody is there to ask: the answer is no, at once.
#[test]
fn codex_is_refused_where_nobody_can_be_asked() {
    let mut p = with_codex(false);
    p.play(include_str!("live/codex-asks-accept.jsonl"), |_| false, "");
    assert!(p.all.iter().all(|s| s.wishes.is_empty()));
    let last = p.sent.last().expect("sent");
    assert_eq!(last["result"]["decision"], "decline");
}

#[test]
fn codex_names_a_plans_limit() {
    let mut p = with_codex(false);
    p.play(include_str!("live/codex-limit.jsonl"), |_| false, "");
    let limit = Event::Problem(Failure::Limit);
    assert!(p.events().contains(&&limit));
    assert!(p.results()[0].0.contains("usage limit") && p.results()[0].1);
}

/// It says that its own model decides: that is no talk for us.
#[test]
fn codex_that_does_not_ask_the_user_is_not_used() {
    let mut t = codex::Talk::new(wanted(true));
    t.begin();
    let step = t.line(r#"{"id":1,"result":{}}"#);
    assert_eq!(step.send.len(), 2);
    let step =
        t.line(r#"{"id":2,"result":{"thread":{"id":"t"},"approvalsReviewer":"auto_review"}}"#);
    assert!(step.cannot.is_some() && step.over && step.send.is_empty());
    // One that does not know the protocol.
    let mut t = codex::Talk::new(wanted(false));
    t.begin();
    let step = t.line(r#"{"id":1,"error":{"code":-32601,"message":"no such method"}}"#);
    assert_eq!(step.cannot.as_deref(), Some("no such method"));
}

/// Who says yes to a file that is deleted must have read that it is.
#[test]
fn what_happens_to_a_file_is_said() {
    let asked = |kind: &str, diff: &str| {
        let mut t = codex::Talk::new(wanted(true));
        t.begin();
        t.line(r#"{"id":1,"result":{}}"#);
        t.line(r#"{"id":2,"result":{"thread":{"id":"t"},"approvalsReviewer":"user"}}"#);
        let kind: Value = serde_json::from_str(kind).expect("JSON");
        let changes = serde_json::json!([{ "path": "/n", "kind": kind, "diff": diff }]);
        let item = serde_json::json!({ "type": "fileChange", "id": "c", "changes": changes });
        let params = serde_json::json!({ "threadId": "t", "item": item });
        let began = serde_json::json!({ "method": "item/started", "params": params });
        t.line(&began.to_string());
        let mut step = t.line(
            r#"{"id":11,"method":"item/fileChange/requestApproval","params":{"itemId":"c"}}"#,
        );
        step.wishes.remove(0).shown.map(|s| s.text)
    };
    let update = r#"{"type":"update","move_path":null}"#;
    for (kind, diff, text) in [
        (r#"{"type":"add"}"#, "one\ntwo", "create /n\n+ one\n+ two"),
        (r#"{"type":"add"}"#, "", "create /n"),
        (r#"{"type":"delete"}"#, "one", "DELETE /n\n- one"),
        (update, "-a\n+b", "change /n\n-a\n+b"),
        (
            r#"{"type":"update","move_path":"/m"}"#,
            "",
            "move /n\nto /m\n",
        ),
        (
            r#"{"type":"update","movePath":"/m"}"#,
            "",
            "move /n\nto /m\n",
        ),
    ] {
        assert_eq!(asked(kind, diff).as_deref(), Some(text), "{kind}");
    }
    for (kind, diff) in [(update, ""), (r#"{"type":"link"}"#, "x"), ("null", "x")] {
        assert_eq!(asked(kind, diff), None, "{kind}");
    }
}

/// What else it can ask for is refused, in a form that it knows.
#[test]
fn codex_gets_no_for_everything_else() {
    let mut t = codex::Talk::new(wanted(true));
    t.begin();
    t.line(r#"{"id":1,"result":{}}"#);
    t.line(r#"{"id":2,"result":{"thread":{"id":"t"},"approvalsReviewer":"user"}}"#);
    let mut ask = |line: &str| t.line(line);
    let no =
        ask(r#"{"id":"e","method":"mcpServer/elicitation/request","params":{"threadId":"t"}}"#);
    assert!(no.send[0].contains(r#""action":"decline""#), "{no:?}");
    let no = ask(r#"{"id":9,"method":"item/permissions/requestApproval","params":{}}"#);
    assert!(no.send[0].contains(r#""error""#) && no.wishes.is_empty());
    // What nobody could read whole is put to nobody.
    for p in [
        r#""kind":"writeStdin","command":"x""#,
        r#""command":"  ""#,
        r#""reason":"trust me""#,
        // As it comes for the network: without the command.
        r#""networkApprovalContext":{"host":"x.example","protocol":"https"}"#,
    ] {
        let step = ask(&format!(
            r#"{{"id":10,"method":"item/commandExecution/requestApproval","params":{{{p}}}}}"#
        ));
        assert_eq!(step.wishes[0].shown, None, "{p}");
    }
    // A whole folder from then on is more than this change.
    ask(
        r#"{"method":"item/started","params":{"threadId":"t","item":{"type":"fileChange","id":"c","changes":[{"path":"/x","kind":{"type":"update"},"diff":"+a"}]}}}"#,
    );
    let one =
        ask(r#"{"id":11,"method":"item/fileChange/requestApproval","params":{"itemId":"c"}}"#);
    assert_eq!(
        one.wishes[0].shown.as_ref().expect("shown").text,
        "change /x\n+a"
    );
    let all = ask(
        r#"{"id":12,"method":"item/fileChange/requestApproval","params":{"itemId":"c","grantRoot":"/"}}"#,
    );
    assert_eq!(all.wishes[0].shown, None);
}

#[test]
fn claude_code_reads_a_message_in_the_same_turn() {
    let is_result = |v: &Value| v["message"]["content"][0]["type"] == "tool_result";
    let mut p = with_claude();
    p.play(
        include_str!("live/claude-steer.jsonl"),
        is_result,
        "STEER to the left",
    );
    assert_eq!(p.read(), [7]);
    assert_eq!(p.results(), [("the answer", false)]);
}

/// It answers first, and reads the message in a turn of its own.
#[test]
fn claude_code_begins_another_turn_for_a_late_message() {
    let mut p = with_claude();
    let ends = |v: &Value| v["type"] == "result";
    p.play(include_str!("live/claude-steer-text.jsonl"), ends, "STEER");
    assert_eq!(p.read(), [7]);
    assert_eq!(
        p.results(),
        [("the slow answer", false), ("the answer", false)]
    );
}

#[test]
fn an_interrupt_ends_the_turn_of_both() {
    let mut p = with_claude();
    for line in p.talk.interrupt() {
        p.send(&line);
    }
    p.play(include_str!("live/claude-interrupt.jsonl"), |_| false, "");
    assert!(p.results()[0].1);

    let recorded = include_str!("live/codex-interrupt.jsonl");
    let mut p = with_codex(false);
    let mut asked = false;
    for line in recorded.lines() {
        let (from, json) = line.split_at(2);
        let mut v: Value = serde_json::from_str(json).expect("JSON");
        if from == "> " {
            if v["method"] == "turn/interrupt" {
                asked = true;
                for line in p.talk.interrupt() {
                    p.send(&line);
                }
            }
            if let (Some(m), Some(id)) = (v["method"].as_str(), v.get("id")) {
                p.theirs.insert(id.to_string(), m.to_owned());
            }
            continue;
        }
        if v.get("method").is_none()
            && let Some(id) = v.get("id")
        {
            let method = p.theirs[&id.to_string()].clone();
            let at = p.ours.iter().position(|(m, _)| *m == method).expect("ours");
            v["id"] = p.ours.remove(at).1;
        }
        let step = p.talk.line(&v.to_string());
        for line in &step.send {
            p.send(line);
        }
        let over = step.over;
        p.all.push(step);
        if over {
            break;
        }
    }
    assert!(asked && p.methods().contains(&"turn/interrupt"));
    assert_eq!(p.results(), [("interrupted", true)]);
}

/// Whole plans. The helper that Claude Code starts for its questions is this test
/// itself, as `termos` is not there: [`plan_ask`].
#[cfg(unix)]
mod plans {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use termos_ai::agent::SecretSlot;
    use termos_core::agents::{Agents, Answer, Kind, State};
    use termos_core::config::Config;
    use termos_core::config::harness::BackendKind;
    use termos_core::paths::Paths;
    use termos_harness::backends::{
        self, ApiContext, Attempt, Outcome, Program, Programs, Progress,
    };
    use termos_harness::line::Line;
    use termos_harness::plan::Plan;
    use termos_harness::runner::{Context, Harness, Phase, RunView, TaskState};

    const T: Duration = Duration::from_secs(60);

    struct Talkers {
        bin: PathBuf,
        version: Mutex<Option<&'static str>>,
    }

    impl Programs for Talkers {
        fn cli(&self, kind: BackendKind, _: Option<&str>) -> Result<Program, String> {
            let (name, version) = match kind {
                BackendKind::Claude => ("claude", "2.1.300"),
                BackendKind::Codex => ("codex", "0.180.0"),
                BackendKind::Api => return Err("not a CLI".into()),
            };
            Ok(Program {
                path: self.bin.join(name),
                version: Some(self.version.lock().expect("lock").unwrap_or(version).into()),
                ..Program::default()
            })
        }
    }

    struct World {
        dir: tempfile::TempDir,
        list: Agents,
        plans: Option<termos_harness::queue::Plans>,
        programs: Arc<Talkers>,
        h: Option<Harness>,
    }

    fn write(file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
        std::fs::write(file, text).expect("write");
    }

    impl World {
        fn new(script: &str) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let bin = dir.path().join("bin");
            std::fs::create_dir_all(dir.path().join("project")).expect("mkdir");
            let talker = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/live/talker.py");
            for name in ["claude", "codex"] {
                // Written by a shell, so that no other test's child holds it open.
                let text = format!(
                    "#!/usr/bin/env python3\n{}",
                    std::fs::read_to_string(&talker).expect("talker")
                );
                write(&bin.join("text"), &text);
                let made = std::process::Command::new("/bin/sh")
                    .args([
                        "-c",
                        "cat \"$1/text\" > \"$1/$2\" && chmod 755 \"$1/$2\"",
                        "sh",
                    ])
                    .arg(&bin)
                    .arg(name)
                    .status();
                assert!(made.expect("sh").success());
            }
            write(&bin.join("script"), script);
            Self {
                programs: Arc::new(Talkers {
                    bin,
                    version: Mutex::new(None),
                }),
                dir,
                list: Agents::default(),
                plans: None,
                h: None,
            }
        }

        fn start(&mut self, backend: &str, config: &str) -> &Harness {
            let at = |n: &str| self.dir.path().join(n);
            let paths = Paths {
                config_dir: at("c"),
                state_dir: at("s"),
                runtime_dir: at("r"),
                data_dir: at("d"),
            };
            let order: Vec<&str> = backend.split(',').collect();
            let config = format!(
                "[harness]\norder = {order:?}\nworktrees = false\nclaude-sandbox = \"off\"\n{config}"
            );
            let config = Config::parse(&config, Path::new("config.toml")).expect("config");
            let ctx = Context {
                api: Some(ApiContext {
                    agents: config.agents.clone(),
                    secrets: Arc::new(SecretSlot::new(
                        termos_core::config::agents::SecretStoreKind::File,
                        at("secrets"),
                    )),
                    helper: Some(helper(self.dir.path())),
                    config_file: None,
                    home: None,
                    record_dir: None,
                    journal: None,
                    paths: paths.clone(),
                }),
                config,
                programs: Arc::clone(&self.programs) as Arc<dyn Programs>,
                state_dir: paths.state_dir,
                data_dir: Some(paths.data_dir),
                sandbox: None,
                list: Some(self.list.clone()),
                plans: self.plans.clone(),
                journal: None,
                project: self.dir.path().join("project"),
            };
            let h = Harness::start(ctx).expect("start");
            let plan: Plan = serde_json::from_value(serde_json::json!({
                "goal": "g", "summary": "s",
                "tasks": [{"id": "t1", "kind": "coding", "title": "Do it", "prompt": "Do it."}],
            }))
            .expect("plan");
            h.load(plan).expect("load");
            h.run();
            self.h.insert(h)
        }

        fn until(&self, what: &str, ok: impl Fn(&RunView) -> bool) -> RunView {
            let h = self.h.as_ref().expect("started");
            let start = Instant::now();
            loop {
                let v = h.view.lock().expect("view").clone();
                if ok(&v) {
                    return v;
                }
                assert!(start.elapsed() < T, "waiting for {what}: {v:#?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn end(&self) -> RunView {
            self.until("the end", |v| matches!(v.phase, Phase::Finished { .. }))
        }

        fn kept(&self, name: &str) -> String {
            std::fs::read_to_string(self.programs.bin.join(name)).unwrap_or_default()
        }

        /// The open question, as the command center shows it.
        fn asked(&self) -> termos_core::agents::Row {
            let start = Instant::now();
            loop {
                let rows = self.list.rows();
                if let Some(r) = rows
                    .iter()
                    .find(|r| r.question.is_some() && matches!(r.kind, Kind::Task { .. }))
                {
                    return r.clone();
                }
                assert!(start.elapsed() < T, "nothing is asked");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// A script that starts this test's `plan_ask`.
    fn helper(dir: &Path) -> PathBuf {
        let at = dir.join("helper");
        let me = std::env::current_exe().expect("me");
        let text = format!(
            "#!/bin/sh\n[ \"$1\" = plan-ask ] || exit 2\nASK_AT=\"$2\" exec '{}' --exact plans::plan_ask --ignored --nocapture --quiet\n",
            me.display()
        );
        write(&dir.join("helper-text"), &text);
        let made = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "cat \"$1/helper-text\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(dir)
            .arg(&at)
            .status();
        assert!(made.expect("sh").success());
        at
    }

    /// Not a test: what `termos plan-ask` does. The test's own lines on standard
    /// output come before and after, so the talk has another way out.
    #[test]
    #[ignore = "started by the others"]
    fn plan_ask() {
        let at = PathBuf::from(std::env::var_os("ASK_AT").expect("an endpoint"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let rt = rt.expect("runtime");
        rt.block_on(async {
            let from = tokio::fs::File::open("/dev/stdin").await.expect("stdin");
            let to = tokio::fs::OpenOptions::new()
                .write(true)
                .open("/dev/stdout")
                .await;
            termos_harness::asks::serve(&at, from, to.expect("stdout"))
                .await
                .expect("served");
        });
        rt.shutdown_background();
        std::process::exit(0);
    }

    fn log(v: &RunView) -> String {
        v.tasks[0]
            .log
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_message_reaches_the_agent_while_it_works() {
        for who in ["claude", "codex"] {
            let mut w = World::new("work 1.5\nsay done\n");
            w.start(who, "");
            w.until("its tool", |v| log(v).contains("sleep"));
            let v = w.until("the talk", |v| v.tasks[0].listens);
            assert!(v.tasks[0].told.is_empty());
            let h = w.h.as_ref().expect("h");
            h.tell("t1", " use tabs\nnot spaces ").expect("told");
            assert!(h.tell("t9", "x").is_err() && h.tell("t1", "  ").is_err());
            let v = w.end();
            assert_eq!(v.tasks[0].state, TaskState::Done, "{who}: {v:#?}");
            let result = v.tasks[0].result.as_deref();
            assert_eq!(result, Some("done / heard use tabs\nnot spaces"), "{who}");
            assert!(v.tasks[0].told[0].read && !v.tasks[0].listens);
            assert!(log(&v).contains("you: use tabs") && log(&v).contains("it has read: use tabs"));
            assert_eq!(v.tasks[0].tokens.total(), 15, "{who}");
            assert!(w.h.as_ref().expect("h").tell("t1", "x").is_err(), "over");
        }
    }

    #[test]
    fn a_question_is_answered_in_the_command_center() {
        for (who, yes) in [
            ("claude", true),
            ("claude", false),
            ("codex", true),
            ("codex", false),
        ] {
            let mut w = World::new("ask make install\nsay done\n");
            w.start(who, "");
            let row = w.asked();
            assert_eq!(row.state, State::Asks);
            let q = row.question.expect("a question");
            assert_eq!((q.text(), q.can_answer()), ("make install", true));
            let about = q
                .more()
                .iter()
                .any(|(l, _)| l.contains("outside of Codex") || l.contains("no sandbox"));
            assert!(about, "{who}: {:?}", q.more());
            let v = w.until("the mark", |v| v.attention().is_some());
            assert_eq!(v.tasks[0].asks.len(), 1);
            let answer = if yes { Answer::Allow } else { Answer::Deny };
            w.list.answer(q.id(), answer).expect("open");
            assert!(w.list.answer(q.id(), Answer::Allow).is_err(), "once");
            let v = w.end();
            let want = format!("done / {}", if yes { "yes" } else { "no" });
            assert_eq!(
                v.tasks[0].result.as_deref(),
                Some(want.as_str()),
                "{who}: {}",
                log(&v)
            );
            assert!(v.tasks[0].asks.is_empty());
            let said = if yes { "you said yes" } else { "you said no" };
            assert!(log(&v).contains(said), "{}", log(&v));
        }
    }

    /// `ask-minutes = 0`, and an old version: as it was before.
    #[test]
    fn where_nobody_is_asked_it_is_refused_at_once() {
        let mut w = World::new("ask make install\nsay done\n");
        w.start("codex", "ask-minutes = 0\n");
        assert_eq!(w.end().tasks[0].result.as_deref(), Some("done / no"));
        let mut w = World::new("");
        *w.programs.version.lock().expect("lock") = Some("0.147.9");
        w.start("codex", "");
        let v = w.end();
        assert!(
            w.kept("codex-args").contains("exec"),
            "{}",
            w.kept("codex-args")
        );
        assert!(log(&v).contains("needs version 0.148.0"), "{}", log(&v));
    }

    /// The first one ends in the middle. The next one is told so, with what the
    /// user said; what the first did not read yet reaches the second.
    #[test]
    fn a_task_that_moves_on_takes_its_story_along() {
        let mut w = World::new("work 1\ndie 0.7\n");
        w.start("claude,codex", "");
        w.until("its tool", |v| log(v).contains("sleep"));
        let h = w.h.as_ref().expect("h");
        h.tell("t1", "use tabs").expect("told");
        let v = w.until("the next one", |v| v.tasks[0].told[0].read);
        assert_eq!(v.tasks[0].tried.len(), 0);
        write(&w.dir.path().join("bin/script"), "say done\n");
        w.h.as_ref()
            .expect("h")
            .tell("t1", "and tests")
            .expect("told");
        let v = w.end();
        assert_eq!(v.tasks[0].backend.as_deref(), Some("codex"), "{}", log(&v));
        assert_eq!(v.tasks[0].tried.len(), 1);
        let got = w.kept("codex-got");
        for part in [
            "Another agent (Claude Code) began",
            "> use tabs",
            "Bash sleep 1",
            "Do it.",
        ] {
            assert!(got.contains(part), "{part}: {got}");
        }
        assert!(
            v.tasks[0].told.iter().all(|t| t.read),
            "{:?}",
            v.tasks[0].told
        );
        let result = v.tasks[0].result.as_deref().unwrap_or_default();
        assert!(result.contains("heard and tests"), "{result}");
    }

    /// One run without a plan, to set its time.
    fn attempt(w: &World, who: &str, line: &Line, timeout: Duration) -> Attempt {
        let all = termos_harness::route::backends(&Config::default());
        let backend = all.into_iter().find(|b| b.name == who).expect("a backend");
        Attempt {
            choice: termos_harness::route::Choice {
                backend,
                model: None,
            },
            prompt: "Do it.".into(),
            writes: false,
            project: w.dir.path().join("project"),
            commands: Vec::new(),
            project_commands: Vec::new(),
            unsandboxed_commands: false,
            claude_sandbox: Default::default(),
            claude_box: Default::default(),
            trusted: false,
            rules: None,
            resume: None,
            timeout,
            line: Some(line.clone()),
            door: None,
            kept: None,
        }
    }

    fn run(w: &World, a: &Attempt, show: impl Fn(Progress) + Send + Sync + 'static) -> Outcome {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let (_stopper, stop) = tokio::sync::watch::channel(false);
        let at = |n: &str| w.dir.path().join(n);
        let api = ApiContext {
            agents: Config::default().agents,
            secrets: Arc::new(SecretSlot::new(
                termos_core::config::agents::SecretStoreKind::File,
                at("secrets"),
            )),
            helper: Some(helper(w.dir.path())),
            config_file: None,
            home: None,
            record_dir: None,
            journal: None,
            paths: Paths {
                config_dir: at("c"),
                state_dir: at("s"),
                runtime_dir: at("r"),
                data_dir: at("d"),
            },
        };
        let run = backends::run(a, w.programs.as_ref(), Some(&api), Arc::new(show), stop);
        rt.expect("runtime").block_on(run)
    }

    /// Half of what the user asked for in a second turn is not "done".
    #[test]
    fn a_second_turn_that_is_cut_off_is_not_done() {
        for who in ["claude", "codex"] {
            let w = World::new("say first\nwork 50\n");
            let line = Line::new(None);
            line.tell("no, do B instead");
            let a = attempt(&w, who, &line, Duration::from_secs(3));
            let out = run(&w, &a, |_| {});
            assert!(w.kept(&format!("{who}-got")).contains("do B instead"));
            assert!(!out.ok, "{who}: {out:?}");
        }
    }

    /// Waiting for the user is not its time.
    #[test]
    fn an_answer_can_take_longer_than_the_task_may() {
        let w = World::new("ask ls\nsay done\n");
        let line = Line::new(Some(T));
        let l = line.clone();
        let mut a = attempt(&w, "codex", &line, Duration::from_secs(2));
        a.writes = true;
        let out = run(&w, &a, move |p| {
            if let Progress::Asks(q) = p {
                let l = l.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    l.reply(q.id(), true);
                });
            }
        });
        assert_eq!((out.ok, out.text.as_str()), (true, "done / yes"));
    }

    /// Its question finds nobody: it goes on, without questions.
    #[test]
    fn one_that_cannot_ask_goes_on_without() {
        let w = World::new("work 0\nno-asker\n");
        let line = Line::new(Some(T));
        let bin = w.programs.bin.clone();
        let a = attempt(&w, "claude", &line, T);
        let out = run(&w, &a, move |p| {
            if let Progress::Note(t) = p
                && t.contains("it cannot ask you")
            {
                write(&bin.join("script"), "say done after all\n");
            }
        });
        let answer = (out.ok, out.text.as_str());
        assert_eq!(answer, (true, "done after all"));
        assert_eq!(out.tokens.total(), 30, "of both runs");
        let args = w.kept("claude-args");
        let first = args.lines().next().expect("args");
        assert!(first.contains("permission-prompt-tool"), "{first}");
        let last = args.lines().last().expect("args");
        assert!(last.contains(r#""--resume", "s-1""#), "{last}");
        assert!(!last.contains("permission-prompt-tool"), "{last}");
        assert!(last.contains("--input-format"), "still a talk: {last}");
        assert!(w.kept("claude-got").contains("Go on with your task"));
    }

    /// A session that is gone is no reason to stop talking.
    #[test]
    fn a_lost_session_of_codex_begins_anew_and_is_talked_with() {
        let w = World::new("say done\n");
        let line = Line::new(None);
        let a = Attempt {
            resume: Some(termos_harness::backends::Resume {
                session: "gone".into(),
                account: None,
                tokens: Default::default(),
                cost: None,
                instead: "All of the task.".into(),
            }),
            ..attempt(&w, "codex", &line, T)
        };
        for _ in 0..2 {
            let out = run(&w, &a, |_| {});
            assert_eq!((out.ok, out.text.as_str()), (true, "done"));
        }
        let args = w.kept("codex-args");
        assert_eq!(args.matches("app-server").count(), 4, "{args}");
        assert!(w.kept("codex-got").contains("All of the task."));
    }

    /// Both say when the limit that they reached resets.
    #[test]
    fn a_limit_names_its_reset() {
        for who in ["claude", "codex"] {
            let w = World::new("limit 3600\n");
            let out = run(&w, &attempt(&w, who, &Line::new(None), T), |_| {});
            assert!(out.limit && !out.ok, "{who}: {out:?}");
            let left = out.resets.expect("a time") - termos_harness::kept::now();
            assert!((3500..=3600).contains(&left), "{who}: {left}");
        }
    }

    /// Asked to end first. One that does not listen is ended all the same.
    #[test]
    fn a_stop_is_asked_for_and_then_made() {
        for who in ["claude", "codex"] {
            let mut w = World::new("work 50\nsay done\n");
            w.start(who, "");
            w.until("its tool", |v| log(v).contains("sleep"));
            let began = Instant::now();
            w.h.as_ref().expect("h").stop(Some("t1"));
            let v = w.end();
            assert_eq!(v.tasks[0].state, TaskState::Stopped);
            assert!(w.kept(&format!("{who}-got")).contains("interrupt"));
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "{:?}",
                began.elapsed()
            );
            // What it used until then counts.
            assert_eq!(v.tasks[0].tokens.total(), 15, "{who}");
        }
        let mut w = World::new("hang\n");
        w.start("claude", "");
        w.until("its tool", |v| log(v).contains("something"));
        w.h.as_ref().expect("h").stop(None);
        assert_eq!(w.end().tasks[0].state, TaskState::Stopped);
    }
}
