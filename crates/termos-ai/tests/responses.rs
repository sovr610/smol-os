// SPDX-License-Identifier: GPL-3.0-or-later
//! OpenAI's Responses API (D-151): the client and whole conversations against
//! a mock server that refuses what the real one does (`common/responses.rs`).

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::responses::{call, events, message, outputs, reasoning, refusal, reply, stream};
use common::{Answer, MockServer, Recorded};
use secrecy::SecretString;
use serde_json::{Value, json};
use termos_ai::agent::{self, Handle, Input, Item, Launch, Phase, SecretSlot, View};
use termos_ai::audit;
use termos_ai::history::{self, Saved};
use termos_ai::provider::{
    self, Block, ChatRequest, Delta, ErrorKind, Message, Provider, ProviderError, Reply, Role,
    StopReason, ToolSpec, Usage,
};
use termos_ai::secrets::{Backend, SecretStore};
use termos_ai::tools::Headless;
use termos_core::config::agents::{
    AgentsConfig, OpenaiApi, Price, ProviderConfig, ProviderKind, SecretRef,
};
use termos_core::paths::Paths;

const KEY: &str = "sk-fixture-canary-0123456789";
const T: Duration = Duration::from_secs(30);

fn config(kind: ProviderKind, base: &str) -> ProviderConfig {
    ProviderConfig {
        base_url: Some(format!("{base}/v1")),
        api: Some(OpenaiApi::Responses),
        ..ProviderConfig::new(kind)
    }
}

fn client(server: &MockServer) -> Arc<dyn Provider> {
    let mut cfg = config(ProviderKind::Openai, &server.base);
    cfg.key = SecretRef::parse("keyring:test").ok();
    let key = SecretString::from(KEY.to_owned());
    provider::build("lab", &cfg, Some(key)).expect("provider")
}

fn request(messages: Vec<Message>) -> ChatRequest {
    ChatRequest {
        model: "fixture-model".into(),
        system: "You are a test.".into(),
        messages: Arc::new(messages),
        tools: Arc::new(vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }]),
        ..ChatRequest::default()
    }
}

async fn chat(p: &dyn Provider, req: &ChatRequest) -> Result<Reply, ProviderError> {
    let mut on = |_: Delta| {};
    p.chat(req, &mut on).await
}

fn refused(message: &str, code: Value) -> Answer {
    let error = json!({"message": message, "type": "invalid_request_error", "code": code});
    Answer::Json(400, json!({"error": error}).to_string())
}

#[tokio::test(flavor = "current_thread")]
async fn a_turn_is_asked_for_and_read_in_pieces() {
    const TURN: &str = include_str!("fixtures/responses/tool_turn.sse");
    let server = MockServer::start(|req| {
        if req.method == "GET" {
            return Answer::Json(
                200,
                r#"{"data":[{"id":"fixture-model","created":1}]}"#.into(),
            );
        }
        refusal(&req.json()).unwrap_or_else(|| Answer::stream_in_pieces(TURN, 37))
    })
    .await;
    let p = client(&server);
    // The list is the one of Chat Completions. It does not say the window.
    assert_eq!(
        p.list_models().await.expect("models")[0].id,
        "fixture-model"
    );
    assert_eq!(p.window("fixture-model"), None);
    let turn = chat(&*p, &request(vec![Message::user_text("look")])).await;
    let turn = turn.expect("reply");
    assert_eq!(turn.stop, StopReason::ToolUse);
    assert_eq!(turn.usage.cache_read, 1200);

    let sent = server.requests();
    assert_eq!(
        (sent[0].path.as_str(), sent[1].path.as_str()),
        ("/v1/models", "/v1/responses")
    );
    let bearer = format!("Bearer {KEY}");
    assert_eq!(sent[1].header("authorization"), Some(bearer.as_str()));
    let body = sent[1].json();
    // Not OpenAI's own address, where the role is `developer`.
    assert_eq!(
        body["input"][0],
        json!({"role": "system", "content": "You are a test."})
    );
    for not_said in [
        "include",
        "instructions",
        "temperature",
        "top_p",
        "truncation",
    ] {
        assert!(body.get(not_said).is_none(), "{not_said}");
    }
}

/// OpenAI gives it to organizations it knows, and some models have none.
#[tokio::test(flavor = "current_thread")]
async fn a_summary_that_is_refused_is_asked_for_once() {
    for (message, code) in [
        (
            "Your organization must be verified to generate reasoning summaries.",
            "unsupported_value",
        ),
        (
            "Unsupported parameter: 'reasoning.summary' is not supported with this model.",
            "unsupported_parameter",
        ),
    ] {
        let server = MockServer::start(move |req| {
            let body = req.json();
            if body["reasoning"].is_object() && body["model"] == "fixture-model" {
                return refused(message, json!(code));
            }
            reply(&[self::message("m", "Yes.")])
        })
        .await;
        let p = client(&server);
        let mut req = request(vec![Message::user_text("hi")]);
        for _ in 0..2 {
            assert_eq!(chat(&*p, &req).await.expect("reply").message.text(), "Yes.");
        }
        req.model = "another-model".into();
        chat(&*p, &req).await.expect("reply");
        let asked: Vec<bool> = (server.requests().iter())
            .map(|r| r.json()["reasoning"] == json!({"summary": "auto"}))
            .collect();
        assert_eq!(asked, [true, false, false, true], "{code}");
    }
}

/// A turn of the model, as this API gave it.
fn earlier() -> Message {
    let all = events(
        &[
            reasoning("old", "Hm."),
            message("m1", "First a."),
            call("fc_thought_1", "c1", "read_file", &json!({"path": "a"})),
        ],
        40,
        8,
    );
    let all: String = all.iter().map(|e| format!("data: {e}\n\n")).collect();
    let reply = provider::responses::read(all.as_bytes(), &mut |_| {});
    reply.expect("reply").message
}

/// Of another account, model or server: the conversation goes on without it.
#[tokio::test(flavor = "current_thread")]
async fn reasoning_that_the_server_cannot_read_is_left_out() {
    let openai = "The encrypted content for item rs_old could not be verified.";
    let some_models = "Encrypted content is not supported with this model.";
    let new_field = "Unknown parameter: 'input[2].since_when'.";
    let llama = "item['content'] is not an array";
    for (message, code, in_the_stream) in [
        (openai, Some("invalid_encrypted_content"), false),
        (openai, Some("invalid_encrypted_content"), true),
        (some_models, Some("unsupported_value"), false),
        (new_field, Some("unknown_parameter"), false),
        (llama, None, false),
    ] {
        let server = MockServer::start(move |req| {
            let body = req.json();
            if let Some(no) = refusal(&body) {
                return no;
            }
            if body.to_string().contains("sealed-old") {
                if in_the_stream {
                    let error = json!({"code": code, "message": message});
                    return stream(&[
                        json!({"type": "response.failed", "response": {"status": "failed", "error": error}}),
                    ]);
                }
                return refused(message, json!(code));
            }
            reply(&[
                reasoning("new", ""),
                call("fc_thought_2", "c2", "read_file", &json!({"path": "b"})),
            ])
        })
        .await;
        let p = client(&server);
        let old = earlier();
        let result = |id: &str| Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: id.into(),
                content: "x".into(),
                is_error: false,
            }],
        };
        let mut talk = vec![Message::user_text("hi"), old, result("c1")];
        let second = chat(&*p, &request(talk.clone())).await.expect("reply");
        talk.extend([second.message, result("c2")]);
        chat(&*p, &request(talk)).await.expect("reply");
        // Refused once, and never sent again. What came since is there.
        let sent = server.requests();
        assert_eq!(sent.len(), 3, "{message}");
        assert!(sent.iter().all(|r| r.json()["reasoning"].is_object()));
        assert!(sent[0].body.contains("sealed-old") && sent[0].body.contains("fc_thought_1"));
        for later in &sent[1..] {
            for gone in ["sealed-old", "fc_thought_1", "\"m1\""] {
                assert!(!later.body.contains(gone), "{gone} in {}", later.body);
            }
            assert!(later.body.contains("First a."));
        }
        assert!(sent[2].body.contains("sealed-new") && sent[2].body.contains("fc_thought_2"));
    }
}

/// What is refused for another reason is not sent once more, nor anything
/// after a part of the answer was shown.
#[tokio::test(flavor = "current_thread")]
async fn other_errors_are_not_answered_with_a_second_request() {
    let policy = || {
        refused(
            "Invalid prompt: your prompt was flagged. https://platform.openai.com/docs/guides/reasoning#advice",
            json!("invalid_prompt"),
        )
    };
    let shown = || {
        let mut all = events(&[message("m", "Well, no")], 1, 1);
        all.pop();
        let error = json!({"code": "unsupported_value", "message": "reasoning summaries"});
        all.push(json!({"type": "response.failed", "response": {"error": error}}));
        stream(&all)
    };
    let long = || {
        let error = json!({"code": "context_length_exceeded",
            "message": "This model's maximum context length is 8192 tokens. However, your messages resulted in 9000 tokens."});
        stream(&[json!({"type": "response.failed", "response": {"error": error}})])
    };
    type Say = fn() -> Answer;
    let cases: [(Say, ErrorKind); 3] = [
        (policy, ErrorKind::Request),
        (shown, ErrorKind::Request),
        (long, ErrorKind::TooLong),
    ];
    for (say, kind) in cases {
        let server = MockServer::start(move |_| say()).await;
        let p = client(&server);
        let e = chat(&*p, &request(vec![Message::user_text("hi"), earlier()])).await;
        let e = e.expect_err("an error");
        assert_eq!(e.kind, kind, "{e}");
        assert_eq!(server.requests().len(), 1, "{e}");
        let learned = (kind == ErrorKind::TooLong).then_some(8192);
        assert_eq!(p.window("fixture-model"), learned);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_key_is_in_no_error() {
    for in_the_stream in [false, true] {
        let server = MockServer::start(move |req| {
            let sent = req.header("authorization").unwrap_or_default();
            let error = json!({"code": "server_error", "message": format!("not {sent}")});
            if in_the_stream {
                stream(&[json!({"type": "response.failed", "response": {"error": error}})])
            } else {
                Answer::Json(401, json!({"error": error}).to_string())
            }
        })
        .await;
        let e = chat(&*client(&server), &request(Vec::new())).await;
        let e = e.expect_err("an error");
        assert!(e.message.contains("not "), "{e:?}");
        assert!(!format!("{e:?} {e}").contains(&KEY[..12]), "{e:?}");
    }
}

// ---------------------------------------------------------- conversations

fn launch(dir: &Path, provider: ProviderConfig) -> Launch {
    let paths = Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    };
    let secrets = termos_ai::secrets::file_path(&paths.data_dir);
    let store = SecretStore::with_backend(Backend::File, secrets).with_work_factor(2);
    let secret = |s: &str| SecretString::from(s.to_owned());
    store.create(secret("pass")).expect("create");
    store.set("lab", secret(KEY)).expect("set");
    let mut agents = AgentsConfig::default();
    agents.providers.insert("lab".into(), provider);
    let workspace = dir.join("project");
    std::fs::create_dir_all(&workspace).expect("project");
    std::fs::write(workspace.join("notes.txt"), "the build needs zig\n").expect("notes");
    Launch {
        agents,
        secrets: Arc::new(SecretSlot::with(store)),
        journal: None,
        paths,
        profile: "default".into(),
        workspace,
        resume: None,
        helper: None,
        config_file: None,
        home: Some(dir.join("home")),
        record_dir: None,
        list: None,
        provider: None,
        model: Some("fixture-model".into()),
        headless: Headless::Off,
        turns: None,
        rules: None,
        skills: Vec::new(),
    }
}

fn with_key(cfg: ProviderConfig) -> ProviderConfig {
    ProviderConfig {
        key: SecretRef::parse("keyring:lab").ok(),
        ..cfg
    }
}

fn wait_until(h: &Handle, what: &str, ok: impl Fn(&View) -> bool) {
    let start = Instant::now();
    while !ok(&h.view.lock().expect("view")) {
        assert!(start.elapsed() < T, "no {what}: {:?}", h.view);
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Talk {
    saved: Saved,
    /// What stands in the window.
    lines: Vec<String>,
    cost: Option<f64>,
}

/// Opens a window, says `words`, allows whatever is asked, and closes it.
fn talk(launch: &Launch, words: &str) -> Talk {
    let handle = agent::start(launch.clone()).expect("start");
    wait_until(&handle, "window", |v| v.phase == Phase::Ready);
    let before = handle.view.lock().expect("view").items.len();
    handle.send(Input::Send(words.to_owned()));
    loop {
        let ended = |v: &View| v.phase == Phase::Ready && v.items.len() > before + 1;
        wait_until(&handle, "end of the turn", |v| {
            ended(v) || matches!(v.phase, Phase::Confirm(_))
        });
        let asked = match &handle.view.lock().expect("view").phase {
            Phase::Confirm(p) => p.question.id(),
            _ => break,
        };
        handle.send(Input::Approve {
            question: asked,
            remember: false,
        });
        wait_until(
            &handle,
            "answer to the yes",
            |v| !matches!(&v.phase, Phase::Confirm(p) if p.question.id() == asked),
        );
    }
    let (id, lines, cost) = {
        let v = handle.view.lock().expect("view");
        let line = |i: &Item| match i {
            Item::User(t) => format!("user: {t}"),
            Item::Assistant { text, .. } => format!("agent: {text}"),
            Item::Thinking { text, .. } => format!("thinks: {text}"),
            Item::Tool(t) => format!("tool: {} {:?}", t.tool, t.state),
            Item::Notice(t) => format!("notice: {t}"),
            Item::Summary(t) => format!("summary: {t}"),
            Item::Error(t) => format!("error: {t}"),
        };
        let lines = v.items.iter().map(line).collect();
        (v.session_id.clone(), lines, v.cost)
    };
    handle.send(Input::Close);
    let log = audit::dir(&launch.paths.state_dir).join(format!("{id}.jsonl"));
    let closed = |e: &audit::Entry| matches!(&e.event, audit::Event::Note { text } if text.contains("closed"));
    let start = Instant::now();
    loop {
        let saved = Saved::load(&history::dir(&launch.paths.state_dir), &id).expect("saved");
        // Closed again and again, the log has a note for each time.
        let head = audit::verify_with_head(&log, saved.audit_head.as_deref()).is_ok();
        if head && audit::read(&log).expect("audit").last().is_some_and(closed) {
            return Talk { saved, lines, cost };
        }
        assert!(start.elapsed() < T, "not closed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Reads the notes when the user has said something, then says what they say.
/// Each API in its own words, and the Responses API as strict as it is.
fn reader(req: &Recorded) -> Answer {
    if req.method == "GET" {
        return Answer::Json(404, "{}".into());
    }
    let body = req.json();
    let path = json!({"path": "notes.txt"});
    let sse = |all: &[Value]| {
        let one = |v: &Value| {
            format!(
                "event: {}\ndata: {v}\n\n",
                v["type"].as_str().unwrap_or("message")
            )
        };
        Answer::Stream(
            all.iter()
                .map(one)
                .chain(["data: [DONE]\n\n".into()])
                .collect(),
        )
    };
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let last = messages.last().cloned().unwrap_or_default();
    match req.path.as_str() {
        "/v1/responses" => {
            if let Some(no) = refusal(&body) {
                return no;
            }
            let items = body["input"].as_array().expect("items");
            let n = outputs(&body).len();
            if items.last().is_some_and(|i| i["role"] == "user") {
                return reply(&[
                    reasoning(&format!("rs_{n}"), "Read them first."),
                    message(&format!("msg_{n}"), "I'll read them."),
                    call(
                        &format!("fc_thought_{n}"),
                        &format!("call_{n}"),
                        "read_file",
                        &path,
                    ),
                ]);
            }
            let read = outputs(&body).last().is_some_and(|o| o.contains("zig"));
            reply(&[message(
                &format!("end_{n}"),
                if read { "It needs zig." } else { "Nothing." },
            )])
        }
        "/v1/chat/completions" => {
            let delta = if last["role"] == "tool" {
                json!({"content": "Still zig."})
            } else {
                json!({"tool_calls": [{"index": 0, "id": "call_0", "function": {"name": "read_file", "arguments": path.to_string()}}]})
            };
            sse(&[json!({"choices": [{"index": 0, "delta": delta, "finish_reason": "stop"}]})])
        }
        "/v1/messages" => {
            let (block, delta) = if last["content"][0]["type"] == "tool_result" {
                (
                    json!({"type": "text", "text": ""}),
                    json!({"type": "text_delta", "text": "Zig, again."}),
                )
            } else {
                (
                    json!({"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}),
                    json!({"type": "input_json_delta", "partial_json": path.to_string()}),
                )
            };
            sse(&[
                json!({"type": "message_start", "message": {}}),
                json!({"type": "content_block_start", "index": 0, "content_block": block}),
                json!({"type": "content_block_delta", "index": 0, "delta": delta}),
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
                json!({"type": "message_stop"}),
            ])
        }
        other => panic!("{other}"),
    }
}

/// Whole conversations in an agent window, with a tool in each turn: begun on
/// Responses, on with others, and back; and begun elsewhere.
#[test]
fn a_conversation_goes_on_with_any_api() {
    let responses = |base: &str| with_key(config(ProviderKind::Openai, base));
    let chat = |base: &str| ProviderConfig {
        api: None,
        ..with_key(config(ProviderKind::Openai, base))
    };
    let claude = |base: &str| ProviderConfig {
        base_url: Some(base.to_owned()),
        ..with_key(ProviderConfig::new(ProviderKind::Anthropic))
    };
    type With<'a> = &'a dyn Fn(&str) -> ProviderConfig;
    let orders: [&[(With<'_>, &str)]; 2] = [
        &[
            (&responses, "It needs zig."),
            (&responses, "It needs zig."),
            (&chat, "Still zig."),
            (&claude, "Zig, again."),
            (&chat, "Still zig."),
            (&responses, "It needs zig."),
        ],
        &[
            (&chat, "Still zig."),
            (&responses, "It needs zig."),
            (&claude, "Zig, again."),
        ],
    ];
    for order in orders {
        let server = MockServer::start_on_thread(reader);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut launch = launch(dir.path(), responses(&server.base));
        let mut said: Vec<Message> = Vec::new();
        for (n, (with, answer)) in order.iter().enumerate() {
            let cfg = with(&server.base);
            launch.agents.providers.insert("lab".into(), cfg);
            let t = talk(&launch, "What do the notes say?");
            let last = t.lines.last().expect("a line");
            assert_eq!(last, &format!("agent: {answer}"), "{n}: {:?}", t.lines);
            assert!(
                !t.lines.iter().any(|l| l.starts_with("error")),
                "{:?}",
                t.lines
            );
            // What was there stays as it was.
            assert_eq!(t.saved.messages[..said.len()], said, "{n}");
            assert_eq!(t.saved.messages.len(), said.len() + 4);
            said = t.saved.messages;
            launch.resume = Some(t.saved.id);
        }
        // Every request to it has all that it gave before, as it was.
        let asked: Vec<Value> = (server.requests().iter())
            .filter(|r| r.path == "/v1/responses")
            .map(Recorded::json)
            .collect();
        let last = asked.last().expect("a request")["input"].clone();
        let last = last.as_array().expect("items");
        let given: Vec<&Value> = said
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                Block::Opaque { provider, raw, .. } if provider == "openai-responses" => Some(raw),
                _ => None,
            })
            .collect();
        assert!(given.len() >= 4);
        let whole = |i: &&Value| i["id"].is_string();
        // All but the answer to that request.
        assert_eq!(
            last.iter().filter(whole).collect::<Vec<_>>(),
            given[..given.len() - 1]
        );
        assert!(asked.iter().all(|a| a["input"][0]["role"] == "system"));
    }
}

/// What the window shows of a turn, and what it costs.
#[test]
fn a_turn_in_a_window() {
    let server = MockServer::start_on_thread(reader);
    let dir = tempfile::tempdir().expect("tempdir");
    let price = Price {
        input: 1000.0,
        output: 10_000.0,
        cache_read: Some(100.0),
        cache_write: Some(2000.0),
    };
    let cfg = ProviderConfig {
        prices: [("fixture-model".to_owned(), price)].into(),
        ..with_key(config(ProviderKind::Openai, &server.base))
    };
    let t = talk(&launch(dir.path(), cfg), "What do the notes say?");
    assert_eq!(
        t.lines,
        [
            "user: What do the notes say?",
            "thinks: Read them first.",
            "agent: I'll read them.",
            "tool: read_file Done",
            "agent: It needs zig.",
        ]
    );
    // Twice 40 tokens in, 10 of them from the cache and 10 into it, and 8 out.
    let usage = Usage {
        input: 40,
        output: 16,
        cache_read: 20,
        cache_write: 20,
    };
    assert_eq!(t.saved.usage, usage);
    let cost = t.cost.expect("a cost");
    assert!((cost - (0.04 + 0.16 + 0.002 + 0.04)).abs() < 1e-9, "{cost}");
    assert!(!serde_json::to_string(&t.saved).expect("json").contains(KEY));
}

/// A server whose first reply is `first`, whole or not, and then an answer.
fn first(first: impl Fn() -> Answer + Send + Sync + 'static) -> MockServer {
    let n = Mutex::new(0);
    MockServer::start_on_thread(move |req| {
        if req.method == "GET" {
            return Answer::Json(404, "{}".into());
        }
        if let Some(no) = refusal(&req.json()) {
            return no;
        }
        let mut n = n.lock().expect("lock");
        *n += 1;
        if *n == 1 {
            first()
        } else {
            reply(&[message("m", "Then not.")])
        }
    })
}

/// Its file would be there: whatever is asked is allowed.
#[test]
fn a_call_is_only_run_when_the_reply_is_complete() {
    let write = || {
        let input = json!({"path": "new.txt", "content": "x"});
        events(&[call("fc", "c1", "write_file", &input)], 40, 8)
    };
    let run = |server: &MockServer| {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = with_key(config(ProviderKind::Openai, &server.base));
        let t = talk(&launch(dir.path(), cfg), "Write it");
        (t.lines, dir.path().join("project/new.txt").exists())
    };
    let whole = first(move || stream(&write()));
    let (lines, written) = run(&whole);
    assert!(written, "{lines:?}");

    // The connection is gone after the call: an error, and not tried again.
    let broken = first(move || {
        let mut all = write();
        all.pop();
        stream(&all)
    });
    let (lines, written) = run(&broken);
    assert!(!written, "{lines:?}");
    assert!(
        lines[1].starts_with("error: The connection to lab failed"),
        "{lines:?}"
    );
    assert_eq!(
        broken
            .requests()
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        1
    );

    // Out of tokens after the call: the model is told, and goes on.
    let cut = first(move || {
        let mut all = write();
        let last = all.last_mut().expect("the last event");
        last["type"] = json!("response.incomplete");
        last["response"]["incomplete_details"] = json!({"reason": "max_output_tokens"});
        stream(&all)
    });
    let (lines, written) = run(&cut);
    assert!(!written, "{lines:?}");
    assert_eq!(lines.last().map(String::as_str), Some("agent: Then not."));
    let sent = cut.requests();
    let told = outputs(&sent.last().expect("a request").json());
    assert!(told[0].contains("cut off by its token limit"), "{told:?}");
}

/// Nobody saw anything of it, so it is asked for again.
#[test]
fn a_reply_that_breaks_off_before_anything_was_shown_is_asked_for_again() {
    let server = first(|| stream(&events(&[], 40, 8)[..1]));
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = with_key(config(ProviderKind::Openai, &server.base));
    let t = talk(&launch(dir.path(), cfg), "Hello");
    assert_eq!(t.lines, ["user: Hello", "agent: Then not."]);
}

/// For `termos agent ask` and the harness, whose answer it would else be.
#[tokio::test(flavor = "current_thread")]
async fn a_refusal_is_no_answer_for_a_program() {
    for (said, why) in [
        (
            include_str!("fixtures/responses/refusal.sse"),
            "the model declined (I can't help with that.)",
        ),
        // In the middle of an answer.
        (
            include_str!("fixtures/responses/filtered.sse"),
            "the model declined (content filter)",
        ),
    ] {
        let server = MockServer::start(move |_| Answer::stream_in_pieces(said, 64)).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = with_key(config(ProviderKind::Openai, &server.base));
        let e = agent::ask(launch(dir.path(), cfg), "Do it".into(), |_| {})
            .await
            .expect_err("declined");
        assert_eq!(e, why);
    }
}
