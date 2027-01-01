// SPDX-License-Identifier: GPL-3.0-or-later
//! Provider contract tests: the real HTTP clients against a mock server
//! answering with recorded-format fixtures (no live keys, ever).

mod common;

use common::{Answer, MockServer, behind_a_proxy};
use secrecy::SecretString;
use termos_ai::provider::{
    self, Block, ChatRequest, Delta, ErrorKind, Message, StopReason, ToolSpec,
};
use termos_core::config::agents::{ProviderConfig, ProviderKind, SecretRef};

const KEY: &str = "sk-fixture-canary-0123456789";

fn config(kind: ProviderKind, base: &str) -> ProviderConfig {
    ProviderConfig {
        base_url: Some(base.to_owned()),
        key: Some(SecretRef::parse("keyring:test").expect("ref")),
        ..ProviderConfig::new(kind)
    }
}

fn key() -> Option<SecretString> {
    Some(SecretString::from(KEY.to_owned()))
}

fn request(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        system: "You are a test.".into(),
        messages: std::sync::Arc::new(vec![Message::user_text("run the tests")]),
        tools: std::sync::Arc::new(vec![ToolSpec {
            name: "run_command".into(),
            description: "Run a command".into(),
            schema: serde_json::json!({"type": "object", "properties": {"command": {"type": "string"}}}),
        }]),
        ..ChatRequest::default()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn anthropic_lists_every_page_and_streams_a_tool_turn() {
    let server = MockServer::start(|req| {
        if req.path.starts_with("/v1/models") && !req.path.contains("after_id") {
            Answer::Json(200, r#"{"data":[{"id":"fixture-b","display_name":"Fixture B","max_input_tokens":200000,"max_tokens":64000,"type":"model"}],"has_more":true,"first_id":"fixture-b","last_id":"fixture-b"}"#.into())
        } else if req.path.starts_with("/v1/models") {
            Answer::Json(200, r#"{"data":[{"id":"fixture-a","display_name":"Fixture A","max_input_tokens":200000,"max_tokens":8000,"type":"model"}],"has_more":false,"first_id":"fixture-a","last_id":"fixture-a"}"#.into())
        } else {
            Answer::stream_in_pieces(include_str!("fixtures/anthropic/tool_turn.sse"), 37)
        }
    })
    .await;
    let p = provider::build(
        "anthropic",
        &config(ProviderKind::Anthropic, &server.base),
        key(),
    )
    .expect("provider");
    let models = p.list_models().await.expect("models");
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["fixture-b", "fixture-a"]);

    let mut deltas = Vec::new();
    let mut on = |d: Delta| deltas.push(d);
    let reply = p.chat(&request("fixture-a"), &mut on).await.expect("reply");
    assert_eq!(reply.stop, StopReason::ToolUse);
    assert!(
        matches!(&reply.message.content[2], Block::ToolUse { name, .. } if name == "run_command")
    );

    let reqs = server.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[1].path, "/v1/models?limit=1000&after_id=fixture-b");
    for r in &reqs {
        assert_eq!(r.header("x-api-key"), Some(KEY));
        assert_eq!(r.header("anthropic-version"), Some("2026-10-21"));
    }
    let body = reqs[2].json();
    assert_eq!(reqs[2].method, "POST");
    assert_eq!(reqs[2].path, "/v1/messages");
    assert_eq!(body["model"], "fixture-a");
    assert_eq!(body["stream"], true);
    // The listed output limit is used when nothing else says.
    assert_eq!(body["max_tokens"], 8000);
    assert_eq!(body["tools"][0]["eager_input_streaming"], true);
    assert!(body.get("temperature").is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn errors_carry_the_api_message_and_never_the_key() {
    let server = MockServer::start(|req| {
        if req.path.starts_with("/v1/models") {
            Answer::Json(401, r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#.into())
        } else {
            Answer::Json(529, r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into())
        }
    })
    .await;
    let p = provider::build(
        "anthropic",
        &config(ProviderKind::Anthropic, &server.base),
        key(),
    )
    .expect("provider");
    let err = p.list_models().await.expect_err("401");
    assert_eq!(err.kind, ErrorKind::Auth);
    assert_eq!(err.message, "HTTP 401: invalid x-api-key");
    let mut on = |_d: Delta| {};
    let err = p
        .chat(&request("fixture-a"), &mut on)
        .await
        .expect_err("529");
    assert!(err.retryable());
    for shown in [err.to_string(), format!("{err:?}"), format!("{p:?}")] {
        assert!(!shown.contains(KEY), "{shown}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn openai_compatible_lists_and_streams_with_a_bearer_key() {
    let server = MockServer::start(|req| {
        if req.path == "/v1/models" {
            Answer::Json(
                200,
                include_str!("fixtures/openai/models_openrouter.json").into(),
            )
        } else {
            Answer::stream_in_pieces(include_str!("fixtures/openai/tool_turn.sse"), 23)
        }
    })
    .await;
    let base = format!("{}/v1", server.base);
    let p = provider::build(
        "router",
        &config(ProviderKind::OpenaiCompatible, &base),
        key(),
    )
    .expect("provider");
    let models = p.list_models().await.expect("models");
    assert_eq!(models.len(), 3);
    let mut text = String::new();
    let mut on = |d: Delta| {
        if let Delta::Text(t) = d {
            text.push_str(&t);
        }
    };
    let reply = p
        .chat(&request("fixture/priced"), &mut on)
        .await
        .expect("reply");
    assert_eq!(text, "Checking both.");
    assert_eq!(reply.message.content.len(), 3);
    let reqs = server.requests();
    assert_eq!(reqs[1].path, "/v1/chat/completions");
    assert_eq!(
        reqs[1].header("authorization"),
        Some(format!("Bearer {KEY}").as_str())
    );
    let body = reqs[1].json();
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert!(body.get("max_tokens").is_none() && body.get("max_completion_tokens").is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn a_local_server_needs_no_key() {
    let server = MockServer::start(|_| {
        Answer::Stream(vec![
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n".into(),
            "data: [DONE]\n\n".into(),
        ])
    })
    .await;
    let mut cfg = config(ProviderKind::Local, &server.base);
    cfg.key = None;
    let p = provider::build("local", &cfg, None).expect("provider");
    let mut on = |_d: Delta| {};
    let reply = p
        .chat(&request("fixture-local"), &mut on)
        .await
        .expect("reply");
    assert_eq!(reply.message.text(), "hi");
    assert_eq!(reply.stop, StopReason::EndTurn);
    assert!(server.requests()[0].header("authorization").is_none());
}

#[test]
fn configuration_problems_say_what_to_do() {
    let mut cfg = config(ProviderKind::OpenaiCompatible, "x");
    cfg.base_url = None;
    let err = provider::build("lab", &cfg, None).expect_err("no url");
    assert!(err.message.contains("base-url"), "{}", err.message);
    let cfg = config(ProviderKind::Anthropic, "http://127.0.0.1:9");
    let err = provider::build("anthropic", &cfg, None).expect_err("no key");
    assert!(
        err.message.contains("termos secret set anthropic"),
        "{}",
        err.message
    );
}

async fn fails(p: &dyn provider::Provider) -> provider::ProviderError {
    let mut on = |_d: Delta| {};
    p.chat(&request("fixture-a"), &mut on)
        .await
        .expect_err("a refusal")
}

/// A server tells what it takes when it refuses. The list is never asked for.
#[tokio::test(flavor = "current_thread")]
async fn a_refusal_for_length_tells_the_window() {
    const LONG: &str = r#"{"error":{"code":400,"type":"exceed_context_size_error","message":"request (9000 tokens) exceeds the available context size (8192 tokens), try increasing it","n_prompt_tokens":9000,"n_ctx":8192}}"#;
    let anthropic = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 9000 tokens > 8192 maximum"}}"#;
    let as_event = |body: &str| Answer::Stream(vec![format!("data: {body}\n\n")]);
    type Say = Box<dyn Fn() -> Answer + Send + Sync>;
    let cases: Vec<(ProviderKind, Say)> = vec![
        (
            ProviderKind::OpenaiCompatible,
            Box::new(|| Answer::Json(400, LONG.into())),
        ),
        // Accepted first, and then not: as an event, as LM Studio marks one,
        // and as plain JSON.
        (
            ProviderKind::OpenaiCompatible,
            Box::new(move || as_event(LONG)),
        ),
        (
            ProviderKind::Openai,
            Box::new(|| {
                Answer::Stream(vec![
                    ": waiting\n\n".into(),
                    format!("event: error\ndata: {}\n\n", &LONG[9..LONG.len() - 1]),
                ])
            }),
        ),
        (
            ProviderKind::OpenaiCompatible,
            Box::new(|| Answer::Json(200, LONG.into())),
        ),
        (
            ProviderKind::Anthropic,
            Box::new(move || Answer::Json(400, anthropic.into())),
        ),
        (
            ProviderKind::Anthropic,
            Box::new(move || Answer::Stream(vec![format!("event: error\ndata: {anthropic}\n\n")])),
        ),
    ];
    for (n, (kind, say)) in cases.into_iter().enumerate() {
        let server = MockServer::start(move |_| say()).await;
        let p = provider::build("lab", &config(kind, &server.base), key()).expect("provider");
        assert_eq!(p.window("fixture-a"), None);
        let e = fails(&*p).await;
        assert_eq!(e.kind, ErrorKind::TooLong, "case {n}: {e}");
        assert!(!e.retryable());
        assert_eq!(e.too_long.and_then(|t| t.sent), Some(9000), "case {n}");
        assert_eq!(p.window("fixture-a"), Some(8192), "case {n}");
        assert_eq!(p.window("fixture-b"), None);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_list_tells_the_windows_and_the_config_goes_first() {
    let server = MockServer::start(|_| {
        Answer::Json(
            200,
            // As vLLM, llama.cpp, others and a server that does not say.
            r#"{"data":[
                {"id":"vllm","max_model_len":40960},
                {"id":"llama","context_length":262144,"meta":{"n_ctx":16384,"n_ctx_train":262144}},
                {"id":"trained","meta":{"n_ctx_train":262144}},
                {"id":"other","context_window":200000},
                {"id":"silent"}
            ]}"#
            .into(),
        )
    })
    .await;
    let mut cfg = config(ProviderKind::OpenaiCompatible, &server.base);
    let p = provider::build("lab", &cfg, key()).expect("provider");
    assert_eq!(p.window("vllm"), None);
    p.list_models().await.expect("models");
    let all: Vec<Option<u32>> = ["vllm", "llama", "trained", "other", "silent"]
        .iter()
        .map(|m| p.window(m))
        .collect();
    assert_eq!(all, [Some(40_960), Some(16_384), None, Some(200_000), None]);
    // Told, not asked for.
    assert_eq!(server.requests().len(), 1);

    cfg.context = std::num::NonZeroU32::new(32_768);
    let p = provider::build("lab", &cfg, key()).expect("provider");
    p.list_models().await.expect("models");
    assert_eq!(p.window("vllm"), Some(32_768));
    assert_eq!(p.window("silent"), Some(32_768));
}

#[tokio::test(flavor = "current_thread")]
async fn how_long_a_server_wants_us_to_wait_is_read() {
    for kind in [ProviderKind::Anthropic, ProviderKind::Openai] {
        let server = MockServer::start(|_| {
            Answer::Refused(
                429,
                vec![("Retry-After", "9".into())],
                r#"{"error":{"type":"rate_limit_error","message":"later"}}"#.into(),
            )
        })
        .await;
        let p = provider::build("lab", &config(kind, &server.base), key()).expect("provider");
        let e = fails(&*p).await;
        assert_eq!(e.kind, ErrorKind::RateLimited);
        assert_eq!(e.retry_after, Some(std::time::Duration::from_secs(9)));
        assert_eq!(e.code.as_deref(), Some("rate_limit_error"));
        assert_eq!(e.status, Some(429));
    }
}

/// Every error of a provider goes through here to a window, a terminal or a
/// log: the key is taken out where it is known.
#[tokio::test(flavor = "current_thread")]
async fn a_key_that_a_server_repeats_is_in_no_error() {
    for kind in [
        ProviderKind::Anthropic,
        ProviderKind::Openai,
        ProviderKind::Kimi,
        ProviderKind::OpenaiCompatible,
    ] {
        for in_a_stream in [false, true] {
            let server = MockServer::start(move |req| {
                let sent = req.header("authorization").or(req.header("x-api-key"));
                let body = serde_json::json!({
                    "error": {"message": format!("not {}", sent.unwrap_or_default())}
                });
                if in_a_stream {
                    Answer::Stream(vec![format!("event: error\ndata: {body}\n\n")])
                } else {
                    Answer::Json(401, body.to_string())
                }
            })
            .await;
            let p = provider::build("lab", &config(kind, &server.base), key()).expect("provider");
            let mut errors = vec![fails(&*p).await];
            if !in_a_stream {
                errors.push(p.list_models().await.expect_err("refused"));
            }
            for e in errors {
                assert!(e.message.contains("not "), "{e:?}");
                assert!(!format!("{e:?} {e}").contains(&KEY[..12]), "{e:?}");
            }
        }
    }
}

/// A network that wants a sign-in, or an address without the API: it answers,
/// but not as an API, and asking again changes nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_web_page_in_place_of_an_answer_is_said() {
    const PAGE: &str =
        "<!DOCTYPE html><html><head><title>Sign in to the network</title></head></html>";
    for kind in [ProviderKind::Anthropic, ProviderKind::OpenaiCompatible] {
        let server = MockServer::start(|_| Answer::Json(200, PAGE.into())).await;
        let p = provider::build("lab", &config(kind, &server.base), key()).expect("provider");
        let chat = fails(&*p).await;
        let list = p.list_models().await.expect_err("no list");
        for e in [chat, list] {
            assert_eq!(
                (e.kind, e.to_string().as_str()),
                (
                    ErrorKind::Protocol,
                    "a web page, \"Sign in to the network\""
                )
            );
        }
        // The whole answer at once, which costs as much each time.
        let whole = r#"{"choices":[{"message":{"content":"Yes."}}]}"#;
        let server = MockServer::start(move |_| Answer::Json(200, whole.into())).await;
        let p = provider::build("lab", &config(kind, &server.base), key()).expect("provider");
        assert_eq!(fails(&*p).await.kind, ErrorKind::Protocol);
    }
}

/// A list of all there is, and one that has no end.
#[tokio::test(flavor = "current_thread")]
async fn a_long_list_is_read_and_an_endless_one_is_not() {
    let model = |n: usize| serde_json::json!({"id": format!("m{n:05}"), "context_length": 1000 + n, "description": "x".repeat(200)});
    let long = serde_json::json!({"data": (0..5000).map(model).collect::<Vec<_>>()}).to_string();
    let server = MockServer::start(move |_| Answer::Json(200, long.clone())).await;
    let cfg = config(ProviderKind::OpenaiCompatible, &server.base);
    let p = provider::build("lab", &cfg, key()).expect("provider");
    assert_eq!(p.list_models().await.expect("models").len(), 5000);
    assert_eq!(p.window("m04999"), Some(5999));

    for kind in [ProviderKind::OpenaiCompatible, ProviderKind::Anthropic] {
        let server = MockServer::start(|_| {
            let mut body = " ".repeat(40 << 20);
            body.push_str(r#"{"data":[]}"#);
            Answer::Json(200, body)
        })
        .await;
        let p = provider::build("lab", &config(kind, &server.base), key()).expect("provider");
        let e = p.list_models().await.expect_err("too long");
        assert_eq!(e.kind, ErrorKind::Protocol, "{e}");
        assert!(e.message.contains("longer than"), "{e}");
    }
    // Nor is a refusal without an end kept.
    let server = MockServer::start(|_| Answer::Json(400, "x".repeat(8 << 20))).await;
    let cfg = config(ProviderKind::OpenaiCompatible, &server.base);
    let p = provider::build("lab", &cfg, key()).expect("provider");
    assert!(fails(&*p).await.message.len() < (1 << 20) + 100);
}

/// Somebody waits for the list.
#[tokio::test(flavor = "current_thread")]
async fn a_server_that_says_nothing_is_not_waited_for_long() {
    let deaf = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", deaf.local_addr().expect("addr"));
    let _held = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((sock, _)) = deaf.accept().await {
            // From here on nobody has to wait for the time to pass. Not
            // before: the connection is a real one, and takes real time.
            if open.is_empty() {
                tokio::time::pause();
            }
            open.push(sock);
        }
    });
    let cfg = config(ProviderKind::OpenaiCompatible, &base);
    let p = provider::build("lab", &cfg, key()).expect("provider");
    let start = tokio::time::Instant::now();
    let e = p.list_models().await.expect_err("no answer");
    assert_eq!(e.kind, ErrorKind::Network);
    assert!(e.message.contains("timed out"), "{e}");
    assert!(start.elapsed().as_secs() <= 60, "{:?}", start.elapsed());
}

/// What the user writes to a model on this computer, and the key for it, would
/// else be read on the way: a proxy that the environment names is another
/// machine as a rule, and looks for the model on its own.
#[test]
fn a_model_on_this_computer_is_not_asked_through_a_proxy() {
    let asked = behind_a_proxy(
        "a_model_on_this_computer_is_not_asked_through_a_proxy",
        || {
            let server = MockServer::start_on_thread(|req| {
                if req.path.ends_with("/models") || req.path.contains("/models?") {
                    let page = r#"{"data":[{"id":"fixture-a"}],"has_more":false}"#;
                    Answer::Json(200, page.into())
                } else {
                    Answer::Json(400, r#"{"error":{"message":"reached"}}"#.into())
                }
            });
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let by_name = server.base.replace("127.0.0.1", "localhost");
            for base in [&server.base, &by_name] {
                for kind in [
                    ProviderKind::Local,
                    ProviderKind::OpenaiCompatible,
                    ProviderKind::Anthropic,
                ] {
                    let p = provider::build("x", &config(kind, base), key()).expect("a provider");
                    let models = rt.block_on(p.list_models()).expect("models");
                    assert_eq!(models[0].id, "fixture-a", "{kind:?}");
                    let e = rt.block_on(p.chat(&request("fixture-a"), &mut |_| {}));
                    let e = e.expect_err("a refusal");
                    assert!(e.message.contains("reached"), "{kind:?}: {e}");
                }
            }
            // One that is elsewhere is still asked through it.
            let there = config(ProviderKind::OpenaiCompatible, "http://models.example/v1");
            let p = provider::build("x", &there, key()).expect("a provider");
            rt.block_on(p.list_models()).expect_err("the proxy's 502");
        },
    );
    let Some(asked) = asked else { return };
    // Perhaps more than once, and nothing else.
    let there = "http://models.example/v1/models";
    assert!(!asked.is_empty(), "nothing goes through the proxy");
    assert!(asked.iter().all(|a| a.starts_with(there)), "{asked:?}");
}
