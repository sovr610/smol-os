// SPDX-License-Identifier: GPL-3.0-or-later
//! An agent session from start to finish against a scripted mock
//! provider: it reads a file, edits it (approved), runs a check
//! (approved) and stops. Then the file, the audit chain, the saved
//! conversation and the absence of the key are checked.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Answer, MockServer};
use secrecy::SecretString;
use termos_ai::agent::{self, Input, Item, Launch, Phase, SecretSlot, ToolState};
use termos_ai::audit;
use termos_ai::history::{self, Saved};
use termos_ai::secrets::{Backend, SecretStore};
use termos_core::agents::{Agents, Answer as Said, Calm, Gone, Place, State};
use termos_core::config::agents::{
    AgentsConfig, ProfileConfig, ProviderConfig, ProviderKind, SecretRef,
};
use termos_core::ids::PaneId;
use termos_core::input::KeyEvent;
use termos_core::paths::Paths;
use termos_core::rules::{ForAgents, RuleFile, Rules};

const CANARY: &str = "sk-canary-0000-1111-2222-3333-4444";

fn chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
    let v = serde_json::json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    format!("data: {v}\n\n")
}

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> Answer {
    Answer::Stream(vec![
        chunk(
            serde_json::json!({"content": format!("Calling {name}.")}),
            None,
        ),
        chunk(
            serde_json::json!({"tool_calls": [{"index": 0, "id": id, "type": "function",
                "function": {"name": name, "arguments": args.to_string()}}]}),
            Some("tool_calls"),
        ),
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10}}\n\n"
            .into(),
        "data: [DONE]\n\n".into(),
    ])
}

/// The scripted model: what it says depends on how many tool results it
/// has seen.
fn script(req: &common::Recorded) -> Answer {
    if req.path.ends_with("/models") {
        return Answer::Json(
            200,
            r#"{"data":[{"id":"fixture-coder","created":1},{"id":"fixture-other","created":0}]}"#
                .into(),
        );
    }
    let body = req.json();
    let results = body["messages"]
        .as_array()
        .map_or(0, |m| m.iter().filter(|x| x["role"] == "tool").count());
    match results {
        0 => tool_call("c1", "read_file", serde_json::json!({"path": "src/lib.rs"})),
        1 => tool_call(
            "c2",
            "edit_file",
            serde_json::json!({"path": "src/lib.rs", "old_text": "a - b", "new_text": "a + b"}),
        ),
        2 => {
            let check = if cfg!(windows) {
                r#"findstr /C:"a + b" src\lib.rs"#
            } else {
                "grep -c 'a + b' src/lib.rs"
            };
            tool_call("c3", "run_command", serde_json::json!({"command": check}))
        }
        _ => Answer::Stream(vec![
            chunk(
                serde_json::json!({"content": "Fixed: add() now adds."}),
                Some("stop"),
            ),
            "data: [DONE]\n\n".into(),
        ]),
    }
}

fn wait_until(handle: &agent::Handle, what: &str, f: impl Fn(&agent::View) -> bool) {
    let start = Instant::now();
    loop {
        {
            let v = handle.view.lock().expect("view");
            if f(&v) {
                return;
            }
            if let Phase::Failed(e) = &v.phase {
                panic!("the session failed while waiting for {what}: {e}");
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timed out waiting for {what}: {:?} {}",
                v.phase,
                v.status
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Says yes to what it asks now, as its window does.
fn approve(handle: &agent::Handle) {
    let question = match &handle.view.lock().expect("view").phase {
        Phase::Confirm(p) => p.question.id(),
        other => panic!("nothing to approve: {other:?}"),
    };
    handle.send(Input::Approve {
        question,
        remember: false,
    });
}

/// The user was typing a message when the question came up: that is no
/// answer. After they stopped, a `y` is. (Closing the window would end the
/// turn.)
fn answered_in_its_window(handle: &agent::Handle) -> termos_ai::ui::AgentWindow {
    use ratatui_core::{buffer::Buffer, layout::Rect};
    use termos_core::app::App as _;
    let mut window = termos_ai::ui::AgentWindow::attach(handle.clone());
    let area = Rect::new(0, 0, 80, 24);
    let screen = |window: &mut termos_ai::ui::AgentWindow| {
        let mut buf = Buffer::empty(area);
        window.render(area, &mut buf, &termos_render::theme::Theme::default());
        let cells = buf.content().iter();
        cells.map(|c| c.symbol()).collect::<String>()
    };
    let asks = |h: &agent::Handle| matches!(h.view.lock().expect("view").phase, Phase::Confirm(_));
    assert!(screen(&mut window).contains("y allow"));
    for c in "yes, and any other way you like".chars() {
        window.handle_key(KeyEvent::ch(c));
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(screen(&mut window).contains("read it, then press again"));
    // Another window was in front a moment ago.
    std::thread::sleep(Calm::TIME);
    window.focused();
    window.handle_key(KeyEvent::ch('n'));
    std::thread::sleep(Calm::TIME);
    // Nor what lies under another window.
    window.covered(true);
    screen(&mut window);
    window.handle_key(KeyEvent::ch('y'));
    window.covered(false);
    screen(&mut window);
    window.handle_key(KeyEvent::ch('y'));
    std::thread::sleep(Calm::TIME);
    // Ctrl-A goes to the start of a line elsewhere, and is no `a`.
    for c in ['a', 'y', 'n'] {
        window.handle_key(KeyEvent::ctrl(c));
    }
    std::thread::sleep(Calm::TIME);
    assert!(asks(handle), "nothing was answered");
    window.handle_key(KeyEvent::ch('y'));
    window
}

#[test]
fn a_session_fixes_a_bug_with_approvals() {
    let server = MockServer::start_on_thread(script);
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().join("project");
    std::fs::create_dir_all(ws.join("src")).expect("ws");
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
    )
    .expect("file");
    let paths = Paths {
        config_dir: dir.path().join("config"),
        state_dir: dir.path().join("state"),
        runtime_dir: dir.path().join("run"),
        data_dir: dir.path().join("data"),
    };
    let store = SecretStore::with_backend(
        Backend::File,
        termos_ai::secrets::file_path(&paths.data_dir),
    )
    .with_work_factor(2);
    store
        .create(SecretString::from("pass".to_owned()))
        .expect("create");
    store
        .set("lab", SecretString::from(CANARY.to_owned()))
        .expect("set");
    store.relock();

    let mut agents = AgentsConfig::default();
    agents.providers.insert(
        "lab".into(),
        ProviderConfig {
            base_url: Some(format!("{}/v1", server.base)),
            key: Some(SecretRef::parse("keyring:lab").expect("ref")),
            prices: [(
                "fixture-coder".to_owned(),
                termos_core::config::agents::Price {
                    input: 1.0,
                    output: 2.0,
                    cache_read: None,
                    cache_write: None,
                },
            )]
            .into(),
            ..ProviderConfig::new(ProviderKind::OpenaiCompatible)
        },
    );
    agents
        .profiles
        .insert("default".into(), ProfileConfig::default());
    // The command center's history and live list (D-093).
    let journal = Arc::new(termos_core::journal::Journal::new(&paths.state_dir, 7));
    let list = Agents::default();
    let handle = agent::start(Launch {
        agents,
        secrets: Arc::new(SecretSlot::with(store)),
        paths: paths.clone(),
        profile: "default".into(),
        workspace: ws.clone(),
        resume: None,
        helper: None,
        config_file: None,
        home: Some(dir.path().join("home")),
        record_dir: None,
        journal: Some(Arc::clone(&journal)),
        list: Some(list.clone()),
        provider: None,
        model: None,
        headless: termos_ai::tools::Headless::Off,
        turns: None,
        rules: None,
        skills: Vec::new(),
    })
    .expect("start");
    let live = list.rows();
    assert_eq!(live.len(), 1, "listed while it runs");
    let key = live[0].key;
    let place = Place {
        session: "main".into(),
        pane: PaneId(4),
    };
    handle.placed(&place);

    // The secrets file is locked: a wrong passphrase, then the right one.
    wait_until(&handle, "the passphrase", |v| {
        matches!(v.phase, Phase::NeedPassphrase { .. })
    });
    handle.send(Input::Passphrase(SecretString::from("wrong".to_owned())));
    wait_until(&handle, "the error", |v| {
        matches!(&v.phase, Phase::NeedPassphrase { error: Some(_), .. })
    });
    handle.send(Input::Passphrase(SecretString::from("pass".to_owned())));

    // The model list comes from the provider.
    wait_until(
        &handle,
        "the model list",
        |v| matches!(&v.phase, Phase::PickModel { models, .. } if models.len() == 2),
    );
    handle.send(Input::Model("fixture-coder".into()));
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    // The window's colour for the sandbox goes by this.
    let held = termos_ai::sandbox::probe(None).confinement(ProfileConfig::default().sandbox);
    assert_eq!(handle.view.lock().expect("view").confinement, held);

    handle.send(Input::Send(format!(
        "add() subtracts; fix it. (my key is {CANARY})"
    )));
    // read_file runs without asking; edit_file asks, with a diff.
    wait_until(
        &handle,
        "the edit to ask",
        |v| matches!(&v.phase, Phase::Confirm(p) if p.tool == "edit_file"),
    );
    {
        let v = handle.view.lock().expect("view");
        let Phase::Confirm(p) = &v.phase else {
            unreachable!()
        };
        let termos_ai::tools::Preview::Diff { diff, .. } = &p.preview else {
            panic!("a diff: {:?}", p.preview)
        };
        assert!(diff.contains("+    a + b"), "{diff}");
        assert!(p.remember);
    }
    // Approved from the command center: the list shows all of what it
    // asks, and where.
    let asking = list.rows();
    let edit = asking[0].question.clone().expect("a question");
    assert_eq!(
        (asking[0].state, &asking[0].place),
        (State::Asks, &Some(place))
    );
    assert!(edit.text().starts_with("edit "), "{}", edit.text());
    let change = edit.more().iter().find(|(label, _)| label == "change");
    assert!(change.is_some_and(|(_, d)| d.contains("+    a + b")));
    assert!(asking[0].title().starts_with("add() subtracts"));
    assert!(!asking[0].title().contains(CANARY));
    assert_eq!(list.answer(edit.id(), Said::Allow), Ok(()));
    wait_until(
        &handle,
        "the command to ask",
        |v| matches!(&v.phase, Phase::Confirm(p) if p.tool == "run_command"),
    );
    // A second yes to the edit, from its window or the list, is no yes to
    // the command that came after it.
    assert_eq!(list.answer(edit.id(), Said::Allow), Err(Gone));
    handle.send(Input::Approve {
        question: edit.id(),
        remember: false,
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(matches!(
        handle.view.lock().expect("view").phase,
        Phase::Confirm(_)
    ));
    let _window = answered_in_its_window(&handle);
    wait_until(&handle, "the end of the turn", |v| {
        v.phase == Phase::Ready
            && v.items
                .iter()
                .any(|i| matches!(i, Item::Assistant { text, .. } if text.contains("Fixed")))
    });

    let (session_id, cost) = {
        let v = handle.view.lock().expect("view");
        let states: Vec<&ToolState> = v
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Tool(t) => Some(&t.state),
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            [&ToolState::Done, &ToolState::Done, &ToolState::Done]
        );
        // The command ran on a PTY: its terminal is there.
        let cmd = v
            .items
            .iter()
            .find_map(|i| match i {
                Item::Tool(t) if t.tool == "run_command" => Some(t),
                _ => None,
            })
            .expect("command");
        assert!(cmd.term.is_some());
        assert_eq!(cmd.result.as_deref(), Some("exit code 0"));
        assert_eq!(v.usage.input, 300);
        (v.session_id.clone(), v.cost)
    };
    assert!(cost.is_some_and(|c| c > 0.0));
    assert!(
        std::fs::read_to_string(ws.join("src/lib.rs"))
            .expect("read")
            .contains("a + b")
    );

    handle.send(Input::Close);
    // The saved conversation names the audit head, and the chain checks.
    let hist = history::dir(&paths.state_dir);
    let start = Instant::now();
    let log = audit::dir(&paths.state_dir).join(format!("{session_id}.jsonl"));
    // The session writes its last audit note, then saves the conversation
    // with the new head: wait for both.
    let saved = loop {
        let s = Saved::load(&hist, &session_id).expect("saved");
        let closed = audit::read(&log)
            .expect("audit")
            .iter()
            .any(|e| matches!(&e.event, audit::Event::Note { text } if text.contains("closed")));
        if closed && audit::verify_with_head(&log, s.audit_head.as_deref()).is_ok() {
            break s;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the session did not end cleanly"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    audit::verify(&log).expect("the chain verifies");
    let entries = audit::read(&log).expect("audit");
    let decisions: Vec<(String, String)> = entries
        .iter()
        .filter_map(|e| match &e.event {
            audit::Event::Tool { tool, decision, .. } => Some((tool.clone(), decision.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        decisions,
        [
            ("read_file".into(), "allowed".into()),
            ("edit_file".into(), "approved".into()),
            ("run_command".into(), "approved".into())
        ]
    );
    assert_eq!(saved.messages.len(), 8, "user, 3 × (call, result), answer");

    // The history has the session, its usage and every decision, and no
    // longer lists it as running.
    let kinds: Vec<String> = journal
        .read(0)
        .iter()
        .map(|r| match &r.event {
            termos_core::journal::Event::Session { state, .. } => format!("session {state}"),
            termos_core::journal::Event::Usage { cost, .. } => {
                assert!(cost.is_some(), "priced");
                "usage".into()
            }
            termos_core::journal::Event::Tool { tool, decision, .. } => {
                format!("{tool} {decision}")
            }
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(kinds.first().map(String::as_str), Some("session started"));
    assert_eq!(kinds.last().map(String::as_str), Some("session ended"));
    assert!(
        kinds.iter().filter(|k| *k == "usage").count() >= 1,
        "{kinds:?}"
    );
    let spent: f64 = journal
        .read(0)
        .iter()
        .filter_map(|r| match &r.event {
            termos_core::journal::Event::Usage { cost, .. } => *cost,
            _ => None,
        })
        .sum();
    assert!(
        (spent - cost.unwrap_or_default()).abs() < 1e-9,
        "the turns add up to the session's cost"
    );
    for d in [
        "read_file allowed",
        "edit_file approved",
        "run_command approved",
    ] {
        assert!(kinds.iter().any(|k| k == d), "{d}: {kinds:?}");
    }
    let start = Instant::now();
    while !list.rows().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10), "still listed");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(list.stop(key), Err(Gone));

    // The canary key appears nowhere TermOS wrote.
    let mut written = Vec::new();
    for root in [&paths.state_dir, &paths.config_dir, &paths.runtime_dir] {
        collect(root, &mut written);
    }
    assert!(!written.is_empty());
    for f in written {
        let text = std::fs::read(&f).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&text).contains(CANARY),
            "{} holds the key",
            f.display()
        );
    }
    // The model never saw it either: it was redacted from the user's text.
    for r in server.requests() {
        assert!(!r.body.contains(CANARY), "a request body held the key");
    }
}

fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            collect(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// The headless model: reads a file, tries to write one, then answers.
fn headless_script(req: &common::Recorded) -> Answer {
    if req.path.ends_with("/models") {
        return Answer::Json(
            200,
            r#"{"data":[{"id":"fixture-coder","created":1}]}"#.into(),
        );
    }
    let body = req.json();
    let results = body["messages"]
        .as_array()
        .map_or(0, |m| m.iter().filter(|x| x["role"] == "tool").count());
    match results {
        0 => tool_call("c1", "read_file", serde_json::json!({"path": "src/lib.rs"})),
        1 => tool_call(
            "c2",
            "write_file",
            serde_json::json!({"path": "src/lib.rs", "content": "broken"}),
        ),
        _ => Answer::Stream(vec![
            chunk(
                serde_json::json!({"content": "add() subtracts: it returns a - b."}),
                Some("stop"),
            ),
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":5}}\n\n"
                .into(),
            "data: [DONE]\n\n".into(),
        ]),
    }
}

fn headless_launch(
    dir: &std::path::Path,
    base: &str,
    key: Option<&str>,
    model: Option<&str>,
) -> Launch {
    let paths = Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    };
    let store = SecretStore::with_backend(
        Backend::File,
        termos_ai::secrets::file_path(&paths.data_dir),
    )
    .with_work_factor(2);
    if !termos_ai::secrets::file_path(&paths.data_dir).exists() {
        store
            .create(SecretString::from("pass".to_owned()))
            .expect("create");
    }
    store.relock();
    let mut agents = AgentsConfig::default();
    agents.providers.insert(
        "lab".into(),
        ProviderConfig {
            base_url: Some(format!("{base}/v1")),
            key: key.map(|k| SecretRef::parse(k).expect("ref")),
            ..ProviderConfig::new(ProviderKind::OpenaiCompatible)
        },
    );
    Launch {
        agents,
        secrets: Arc::new(SecretSlot::with(store)),
        journal: Some(Arc::new(termos_core::journal::Journal::new(
            &paths.state_dir,
            7,
        ))),
        paths,
        profile: "default".into(),
        workspace: dir.join("project"),
        resume: None,
        helper: None,
        config_file: None,
        home: Some(dir.join("home")),
        record_dir: None,
        list: None,
        provider: None,
        model: model.map(str::to_owned),
        headless: termos_ai::tools::Headless::Off,
        turns: None,
        rules: None,
        skills: Vec::new(),
    }
}

/// So that they can be taken back: each before the agent changes anything, and
/// when it is done, also because its window was closed.
#[test]
fn where_its_turns_begin_and_end_is_told() {
    use termos_core::turns::{Moment, Turn};
    let server = MockServer::start_on_thread(script);
    for closed in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("project");
        std::fs::create_dir_all(ws.join("src")).expect("ws");
        let file = ws.join("src/lib.rs");
        std::fs::write(&file, "a - b\n").expect("file");
        // Which it was, and what the file was then.
        type Told = (Turn, Moment, String);
        let told: Arc<std::sync::Mutex<Vec<Told>>> = Arc::default();
        let all = || told.lock().expect("told").clone();
        let mut launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
        let (to, from) = (Arc::clone(&told), file.clone());
        launch.turns = Some(Arc::new(move |t: &Turn, m| {
            let is = std::fs::read_to_string(&from).expect("read");
            to.lock().expect("told").push((t.clone(), m, is));
        }));
        let handle = agent::start(launch).expect("start");
        wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
        assert!(all().is_empty());
        handle.send(Input::Send("fix it".into()));
        wait_until(
            &handle,
            "the edit to ask",
            |v| matches!(&v.phase, Phase::Confirm(p) if p.tool == "edit_file"),
        );
        let first = all();
        assert_eq!(first.len(), 1);
        let (turn, moment, was) = &first[0];
        assert_eq!((*moment, was.as_str()), (Moment::Begins, "a - b\n"));
        let its = termos_ai::policy::canonical(&ws);
        assert_eq!((turn.who.as_str(), &turn.folder), ("termos", &its));
        assert!(turn.conversation.is_some());
        if closed {
            handle.send(Input::Close);
        } else {
            approve(&handle);
            wait_until(
                &handle,
                "the command to ask",
                |v| matches!(&v.phase, Phase::Confirm(p) if p.tool == "run_command"),
            );
            assert_eq!(all().len(), 1, "a turn has many calls");
            approve(&handle);
        }
        let start = Instant::now();
        while all().len() < 2 {
            assert!(start.elapsed() < Duration::from_secs(30), "no end");
            std::thread::sleep(Duration::from_millis(10));
        }
        let (its, moment, is) = all().remove(1);
        assert_eq!((&its, moment), (turn, Moment::Ends));
        assert_eq!(is, if closed { "a - b\n" } else { "a + b\n" });
        handle.send(Input::Close);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_headless_ask_reads_answers_and_writes_nothing() {
    let server = MockServer::start(headless_script).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().join("project");
    std::fs::create_dir_all(ws.join("src")).expect("ws");
    let source = "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n";
    std::fs::write(ws.join("src/lib.rs"), source).expect("file");
    let launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
    let state = launch.paths.state_dir.clone();

    let answer = agent::ask(launch, "What does add() do?".into(), |_| {})
        .await
        .expect("answered");
    assert_eq!(answer.text, "add() subtracts: it returns a - b.");
    assert_eq!(answer.model, "fixture-coder");
    assert!(answer.usage.output >= 5, "{:?}", answer.usage);
    assert!(
        answer
            .notes
            .iter()
            .any(|n| n.contains("read-only") || n.contains("only reads")),
        "{:?}",
        answer.notes
    );
    // Nothing was written, and the model was offered only reading tools.
    assert_eq!(
        std::fs::read_to_string(ws.join("src/lib.rs")).expect("file"),
        source
    );
    for r in server
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
    {
        let tools: Vec<String> = r.json()["tools"]
            .as_array()
            .map(|t| {
                t.iter()
                    .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(tools, termos_ai::tools::READ_ONLY_TOOLS, "offered tools");
    }
    // Saved and audited like any session.
    assert!(
        history::dir(&state)
            .join(format!("{}.json", answer.session))
            .exists()
    );
    let log = audit::dir(&state).join(format!("{}.jsonl", answer.session));
    let text = std::fs::read_to_string(&log).expect("audit log");
    assert!(
        text.contains("write_file") && text.contains("denied"),
        "{text}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_headless_ask_says_what_it_would_have_asked() {
    let server = MockServer::start(headless_script).await;
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    // No model: the provider's are listed.
    let launch = headless_launch(dir.path(), &server.base, None, None);
    let err = agent::ask(launch, "hi".into(), |_| {})
        .await
        .expect_err("no model");
    assert!(
        err.contains("--model") && err.contains("fixture-coder"),
        "{err}"
    );
    // A locked secrets file cannot be unlocked here.
    let launch = headless_launch(dir.path(), &server.base, Some("keyring:lab"), Some("m"));
    let err = agent::ask(launch, "hi".into(), |_| {})
        .await
        .expect_err("locked");
    assert!(err.contains("passphrase"), "{err}");
    // Several providers and none chosen.
    let mut launch = headless_launch(dir.path(), &server.base, None, Some("m"));
    let other = launch.agents.providers["lab"].clone();
    launch.agents.providers.insert("other".into(), other);
    let err = agent::ask(launch, "hi".into(), |_| {})
        .await
        .expect_err("which provider");
    assert!(
        err.contains("--provider") && err.contains("lab, other"),
        "{err}"
    );
}

/// A reply with these counts.
fn says(text: &str, input: u64, output: u64) -> Answer {
    Answer::Stream(vec![
        chunk(serde_json::json!({"content": text}), Some("stop")),
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices": [], "usage": {"prompt_tokens": input, "completion_tokens": output}})
        ),
        "data: [DONE]\n\n".into(),
    ])
}

fn count(server: &MockServer, path: &str) -> usize {
    let all = server.requests();
    all.iter().filter(|r| r.path.ends_with(path)).count()
}

/// Sends `text` and waits for the answer to it.
fn say(handle: &agent::Handle, text: &str) {
    let answers = |v: &agent::View| {
        let done = |i: &&Item| matches!(i, Item::Assistant { done: true, .. });
        v.items.iter().filter(done).count()
    };
    let before = answers(&handle.view.lock().expect("view"));
    handle.send(Input::Send(text.into()));
    wait_until(handle, "an answer", |v| {
        v.phase == Phase::Ready && answers(v) > before
    });
}

/// Closes the session and waits until it has saved the conversation.
fn closed(handle: &agent::Handle, state: &std::path::Path) -> Saved {
    let id = handle.view.lock().expect("view").session_id.clone();
    handle.send(Input::Close);
    let log = audit::dir(state).join(format!("{id}.jsonl"));
    let start = Instant::now();
    loop {
        let saved = Saved::load(&history::dir(state), &id).expect("saved");
        if audit::read(&log)
            .expect("audit")
            .iter()
            .any(|e| matches!(&e.event, audit::Event::Note { text } if text.contains("closed")))
            && audit::verify_with_head(&log, saved.audit_head.as_deref()).is_ok()
        {
            return saved;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "not closed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The rows of the agent's window at this width.
fn rows(handle: &agent::Handle, width: u16) -> Vec<String> {
    use ratatui_core::{buffer::Buffer, layout::Rect};
    use termos_core::app::App as _;
    let area = Rect::new(0, 0, width, 12);
    let mut buf = Buffer::empty(area);
    let mut window = termos_ai::ui::AgentWindow::attach(handle.clone());
    window.render(area, &mut buf, &termos_render::theme::Theme::default());
    // Closing the window would end the session.
    std::mem::forget(window);
    let cells: Vec<&str> = buf.content().iter().map(|c| c.symbol()).collect();
    cells.chunks(width.into()).map(|r| r.concat()).collect()
}

/// The model came from the profile, so nobody has looked at the list.
#[test]
fn how_full_the_window_is_shows_and_is_asked_for_once() {
    let server = MockServer::start_on_thread(|req| {
        if req.path.ends_with("/models") {
            let list = r#"{"data":[{"id":"fixture-coder","context_length":8192}]}"#;
            return Answer::Json(200, list.into());
        }
        says("Yes.", 3000, 100)
    });
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    let launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
    let state = launch.paths.state_dir.clone();
    let handle = agent::start(launch.clone()).expect("start");
    // Without a message, and without a key pressed.
    wait_until(&handle, "the window", |v| v.window == Some(8192));
    let status = |handle: &agent::Handle, width| rows(handle, width)[10].trim_end().to_owned();
    assert!(
        !status(&handle, 106).contains("8.2k"),
        "nothing is used yet"
    );
    say(&handle, "ready?");
    say(&handle, "and now?");
    assert_eq!(handle.view.lock().expect("view").used, Some(3100));
    assert_eq!(count(&server, "/models"), 1);
    for (width, end) in [
        (34, " 3.1k / 8.2k"),
        (70, " context 3.1k / 8.2k"),
        (106, " context 3.1k / 8.2k"),
    ] {
        let line = status(&handle, width);
        assert!(
            line.starts_with(" ─ Enter sends") && line.ends_with(end),
            "{line}"
        );
    }
    let saved = closed(&handle, &state);
    assert_eq!(saved.window, Some(8192));
    assert!(saved.system.is_some_and(|s| s.contains("Workspace: ")));
    assert!(saved.tools_hash.is_some());

    // A conversation that is taken up again knows it from the last time.
    let deaf = MockServer::start_on_thread(|_| Answer::Json(500, String::new()));
    let mut again = headless_launch(dir.path(), &deaf.base, None, None);
    again.resume = Some(saved.id);
    let handle = agent::start(again).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    assert_eq!(handle.view.lock().expect("view").window, Some(8192));
    handle.send(Input::Close);

    // The user said it: nobody is asked.
    let asked = count(&server, "/models");
    let mut launch = launch;
    let lab = launch.agents.providers.get_mut("lab").expect("lab");
    lab.context = std::num::NonZeroU32::new(4096);
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "ready?");
    assert_eq!(handle.view.lock().expect("view").window, Some(4096));
    assert_eq!(count(&server, "/models"), asked);
    handle.send(Input::Close);
}

#[tokio::test(flavor = "current_thread")]
async fn a_busy_server_is_waited_for_and_nothing_is_sent_in_vain() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // How often it is asked until it gives an answer or up.
    let run = |first: fn() -> Answer| async move {
        let tries = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&tries);
        let server = MockServer::start(move |req| {
            if req.path.ends_with("/models") {
                Answer::Json(404, String::new())
            } else if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                first()
            } else {
                says("Yes.", 10, 1)
            }
        })
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("project")).expect("ws");
        let launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
        let start = Instant::now();
        let answer = agent::ask(launch, "ready?".into(), |_| {}).await;
        let said = answer.map(|a| a.text);
        (said, tries.load(Ordering::SeqCst), start.elapsed())
    };
    let (said, tries, took) = run(|| {
        Answer::Refused(
            429,
            vec![("retry-after-ms", "40".into())],
            r#"{"error":{"message":"later"}}"#.into(),
        )
    })
    .await;
    assert_eq!((said.as_deref(), tries), (Ok("Yes."), 2));
    // Without its word TermOS waits two seconds.
    assert!(took < Duration::from_millis(1800), "{took:?}");

    let no = |said: Result<String, String>, tries: usize, why: &str| {
        let e = said.expect_err("no answer");
        assert!(e.contains(why), "{e}");
        assert_eq!(tries, 1, "{e}");
    };
    let (said, tries, _) = run(|| {
        Answer::Refused(
            429,
            vec![("Retry-After", "3000".into())],
            r#"{"error":{"message":"later"}}"#.into(),
        )
    })
    .await;
    no(said, tries, "in 50 minutes");
    let (said, tries, _) = run(|| {
        let body = r#"{"error":{"message":"You exceeded your quota","code":"insufficient_quota"}}"#;
        Answer::Json(429, body.into())
    })
    .await;
    no(said, tries, "add credit");
    // Tried four times once, as anything that broke off a stream.
    let (said, tries, _) = run(|| {
        let body = r#"{"error":{"message":"Too much","code":"context_length_exceeded"}}"#;
        Answer::Stream(vec![format!("data: {body}\n\n")])
    })
    .await;
    no(said, tries, "ask for less at once");
}

/// What was refused for its length shows how long it was.
#[test]
fn a_conversation_that_is_too_long_shows_by_how_much() {
    let server = MockServer::start_on_thread(|req| {
        if req.path.ends_with("/models") {
            return Answer::Json(404, String::new());
        }
        let body = r#"{"error":{"code":400,"type":"exceed_context_size_error","message":"too long","n_prompt_tokens":9000,"n_ctx":8192}}"#;
        Answer::Json(400, body.into())
    });
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    let launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    handle.send(Input::Send("all of it".into()));
    wait_until(&handle, "the refusal", |v| {
        v.phase == Phase::Ready && v.items.iter().any(|i| matches!(i, Item::Error(_)))
    });
    let rows = rows(&handle, 70);
    assert!(rows[10].ends_with(" context 9.0k / 8.2k "), "{}", rows[10]);
    assert!(rows.concat().contains("send `n` to start"), "{rows:?}");
    handle.send(Input::Close);
}

/// They go with the first message, once, and are in no title.
#[test]
fn a_projects_rules_are_sent_and_not_taken_for_the_users_words() {
    const RULES: &str = "Always use tabs.";
    let server = MockServer::start_on_thread(|req| {
        if req.path.ends_with("/models") {
            return Answer::Json(404, String::new());
        }
        says("Done.", 50, 5)
    });
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    let mut launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
    let ws = dir.path().join("project");
    let rules = Arc::new(ForAgents {
        rules: Rules {
            files: vec![RuleFile {
                path: "AGENTS.md".into(),
                file: ws.join("AGENTS.md"),
                text: RULES.into(),
                named: Vec::new(),
            }],
        },
        skills: Vec::new(),
    });
    launch.rules = Some(rules.clone());
    let list = Agents::default();
    launch.list = Some(list.clone());
    let state = launch.paths.state_dir.clone();
    let handle = agent::start(launch.clone()).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "Fix the parser");
    say(&handle, "And its tests");
    let shown = |handle: &agent::Handle| {
        let v = handle.view.lock().expect("view");
        let line = |i: &Item| match i {
            Item::User(t) => format!("user: {t}"),
            Item::Assistant { text, .. } => format!("agent: {text}"),
            Item::Notice(t) => format!("notice: {t}"),
            other => format!("{other:?}"),
        };
        v.items.iter().map(line).collect::<Vec<_>>()
    };
    let folder = ws.display().to_string().replace('\\', "/");
    let begins = format!("# AGENTS.md instructions for {folder}");
    let text = format!(
        "The project's rules for agents. The user's own words count more than they do. Where they \
         say something about the code that is no longer so, go by the code.\n\n{begins}\n\n\
         <INSTRUCTIONS>\n{RULES}\n</INSTRUCTIONS>"
    );
    let talk_begins = format!("notice: Rules: AGENTS.md ({} B)", text.len());
    let talk = [
        talk_begins.as_str(),
        "user: Fix the parser",
        "agent: Done.",
        "user: And its tests",
        "agent: Done.",
    ];
    assert_eq!(shown(&handle), talk);
    assert_eq!(list.rows()[0].title(), "Fix the parser");
    let saved = closed(&handle, &state);
    assert_eq!(saved.title(), "Fix the parser");
    assert_eq!(saved.first_words(), "Fix the parser");

    // Taken up again: the same line in the window, the same words sent.
    launch.resume = Some(saved.id);
    launch.rules = None;
    let handle = agent::start(launch.clone()).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    assert_eq!(shown(&handle)[..5], talk);
    say(&handle, "Go on");
    handle.send(Input::Close);
    let sent: Vec<serde_json::Value> = server
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .map(|r| r.json()["messages"].clone())
        .collect();
    assert_eq!(sent.len(), 3);
    for messages in &sent {
        assert_eq!(messages[1]["content"], format!("{text}\n\nFix the parser"));
        assert_eq!(messages.to_string().matches(RULES).count(), 1);
    }

    // Asked without a window, they are no part of the answer.
    launch.resume = None;
    launch.rules = Some(rules);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let answer = rt
        .block_on(agent::ask(launch, "Why?".into(), |_| {}))
        .expect("answered");
    assert_eq!((answer.text.as_str(), answer.notes.len()), ("Done.", 0));
}

/// A conversation of a TermOS that kept less of it, and one with everything
/// that can be kept: nothing gets lost when they go on.
#[test]
fn an_old_conversation_goes_on() {
    const ID: &str = "20261102-101500-0a1b2c";
    const FILE: &str = include_str!("fixtures/history/20261102-101500-0a1b2c.json");
    let server = MockServer::start_on_thread(|req| {
        if req.path.ends_with("/models") {
            return Answer::Json(404, String::new());
        }
        says("It adds now.", 50, 5)
    });
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    let mut launch = headless_launch(dir.path(), &server.base, None, None);
    let state = launch.paths.state_dir.clone();
    let folder = history::dir(&state);
    std::fs::create_dir_all(&folder).expect("mkdir");
    std::fs::write(folder.join(format!("{ID}.json")), FILE).expect("write");
    launch.resume = Some(ID.into());
    let go_on = || {
        let handle = agent::start(launch.clone()).expect("start");
        wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
        say(&handle, "And now?");
        closed(&handle, &state)
    };
    let mut saved = go_on();
    assert_eq!(saved.title(), "What does add() do?");
    assert_eq!(saved.messages.len(), 6);
    assert_eq!(saved.usage.input, 260);
    let sent = server.requests().pop().expect("a request").json();
    assert_eq!(sent["model"], "fixture-coder");
    assert_eq!(sent["messages"][3]["content"], "a - b");

    saved.shortened = vec![history::LeftOut {
        message: 2,
        block: 0,
        instead: "[left out]".into(),
    }];
    saved.thinking_from = 3;
    saved.save(&folder).expect("save");
    let again = go_on();
    assert_eq!(again.messages.len(), 8);
    assert_eq!(again.shortened, saved.shortened);
    assert_eq!(again.thinking_from, 3);
}

/// Some servers repeat the key they refuse, or all they were sent.
#[test]
fn a_key_that_a_server_repeats_is_not_shown() {
    let server = MockServer::start_on_thread(|req| {
        let sent = req.header("authorization").unwrap_or("none").to_owned();
        // So that the key is where a long message is cut.
        let body =
            serde_json::json!({"error": {"message": format!("not {}{sent}", " ·".repeat(235))}});
        Answer::Json(401, body.to_string())
    });
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    // Once while the models are listed, once in the conversation.
    for model in [None, Some("fixture-coder")] {
        let mut launch = headless_launch(dir.path(), &server.base, Some("keyring:lab"), model);
        let file = termos_ai::secrets::file_path(&launch.paths.data_dir);
        let store = SecretStore::with_backend(Backend::File, file).with_work_factor(2);
        store
            .unlock(SecretString::from("pass".to_owned()))
            .expect("unlock");
        store
            .set("lab", SecretString::from(CANARY.to_owned()))
            .expect("set");
        launch.secrets = Arc::new(SecretSlot::with(store));
        let handle = agent::start(launch).expect("start");
        let said = if model.is_some() {
            wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
            handle.send(Input::Send("ready?".into()));
            wait_until(&handle, "the refusal", |v| {
                v.items.iter().any(|i| matches!(i, Item::Error(_)))
            });
            format!("{:?}", handle.view.lock().expect("view").items)
        } else {
            wait_until(&handle, "the question", |v| {
                matches!(v.phase, Phase::PickModel { .. })
            });
            format!("{:?}", handle.view.lock().expect("view").phase)
        };
        assert!(
            said.contains("refused the API key (HTTP 401: not"),
            "{said}"
        );
        assert!(said.contains("termos secret set lab"), "{said}");
        assert!(!said.contains(&CANARY[..6]), "{said}");
        handle.send(Input::Close);
    }
    let sent = server.requests();
    assert!(sent.iter().all(|r| {
        r.header("authorization")
            .is_some_and(|a| a.contains(CANARY))
    }));
}

/// A part of an answer is no answer, also when nobody is there to see the
/// error under it.
#[tokio::test(flavor = "current_thread")]
async fn an_answer_that_broke_off_is_not_taken_for_one() {
    let server = MockServer::start(|req| {
        if req.path.ends_with("/models") {
            return Answer::Json(404, String::new());
        }
        let error = r#"{"error":{"message":"Your credit is gone","code":"insufficient_quota"}}"#;
        Answer::Stream(vec![
            chunk(serde_json::json!({"content": "All 3 tests pass and"}), None),
            format!("data: {error}\n\n"),
        ])
    })
    .await;
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    let launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
    let e = agent::ask(launch, "do they pass?".into(), |_| {})
        .await
        .expect_err("broken off");
    assert!(e.contains("has no credit left"), "{e}");
}

/// A turn without an answer is no finished one, and the window says so to
/// whoever looks elsewhere.
#[test]
fn a_refused_turn_is_not_a_finished_one() {
    use termos_core::app::AppAttention;
    let server = MockServer::start_on_thread(|req| {
        if req.path.ends_with("/models") {
            return Answer::Json(404, String::new());
        }
        if req.json()["messages"].to_string().contains("too much") {
            return Answer::Json(400, r#"{"error":{"message":"prompt is too long"}}"#.into());
        }
        says("The parser is fixed.", 50, 5)
    });
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    let mut launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
    let list = Agents::default();
    launch.list = Some(list.clone());
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "Fix the parser");
    let attention = || handle.view.lock().expect("view").attention();
    assert_eq!(
        attention(),
        Some(AppAttention::Done("The parser is fixed.".into()))
    );
    handle.send(Input::Send("too much".into()));
    wait_until(&handle, "the refusal", |v| {
        v.phase == Phase::Ready && matches!(v.items.last(), Some(Item::Error(_)))
    });
    let Some(AppAttention::Failed(what)) = attention() else {
        panic!("{:?}", attention());
    };
    assert!(
        what.starts_with("The conversation is too long for the model"),
        "{what}"
    );
    assert_eq!(list.rows()[0].state, State::Failed);
    assert_eq!(handle.view.lock().expect("view").last_words(), None);
    handle.seen();
    assert_eq!(list.rows()[0].state, State::Idle);
    handle.send(Input::Close);
}

/// The wait for a busy server says how long it is, whatever the server has to
/// say, and ends when the user wants.
#[test]
fn a_wait_says_how_long_and_can_be_ended() {
    let server = MockServer::start_on_thread(|req| {
        if req.path.ends_with("/models") {
            return Answer::Json(404, String::new());
        }
        let long = format!(
            r#"{{"error":{{"message":"Rate limit reached {}"}}}}"#,
            "for you ".repeat(40)
        );
        Answer::Refused(429, vec![("Retry-After", "45".into())], long)
    });
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    let launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    handle.send(Input::Send("ready?".into()));
    wait_until(&handle, "the wait", |v| v.status.contains("Rate limit"));
    let line = rows(&handle, 60)[10].clone();
    assert!(line.contains("trying again in 45 s"), "{line}");
    let start = Instant::now();
    handle.send(Input::Cancel);
    wait_until(&handle, "the end of it", |v| v.phase == Phase::Ready);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(count(&server, "/chat/completions"), 1);
    handle.send(Input::Close);
}

/// What was known of the server last time ends when it takes more.
#[test]
fn a_window_from_the_last_time_can_be_out_of_date() {
    let server = MockServer::start_on_thread(|req| {
        if req.path.ends_with("/models") {
            return Answer::Json(404, String::new());
        }
        says("Yes.", 9000, 100)
    });
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project")).expect("ws");
    let mut launch = headless_launch(dir.path(), &server.base, None, Some("fixture-coder"));
    let state = launch.paths.state_dir.clone();
    let handle = agent::start(launch.clone()).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    say(&handle, "ready?");
    let mut saved = closed(&handle, &state);
    saved.window = Some(8192);
    saved.save(&history::dir(&state)).expect("save");

    launch.resume = Some(saved.id);
    let handle = agent::start(launch).expect("start");
    wait_until(&handle, "ready", |v| v.phase == Phase::Ready);
    assert_eq!(handle.view.lock().expect("view").window, Some(8192));
    say(&handle, "and now?");
    assert_eq!(handle.view.lock().expect("view").window, None);
    assert_eq!(closed(&handle, &state).window, None);
}
