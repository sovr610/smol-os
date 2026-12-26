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
            kind: ProviderKind::OpenaiCompatible,
            base_url: Some(format!("{}/v1", server.base)),
            key: Some(SecretRef::parse("keyring:lab").expect("ref")),
            max_tokens: None,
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
        matches!(&v.phase, Phase::NeedPassphrase { error: Some(_) })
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
            kind: ProviderKind::OpenaiCompatible,
            base_url: Some(format!("{base}/v1")),
            key: key.map(|k| SecretRef::parse(k).expect("ref")),
            max_tokens: None,
            prices: Default::default(),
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
