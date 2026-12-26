// SPDX-License-Identifier: GPL-3.0-or-later
//! The router end to end: models in a cache, backends started on demand
//! (a stand-in for llama-server, a configured server, candle for an
//! embedding model), the token, the memory budget's evictions, streaming;
//! the context that fits the free memory, starts that fail, and requests
//! that wait for a model.

// The stand-in servers are Python scripts run by their shebang; the
// embedding model needs candle, and the client needs TLS support compiled
// in (D-065).
#![cfg(all(unix, feature = "candle", feature = "tls"))]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use termos_core::config::models::{ByteSize, Context, LlamaBuild, ModelsConfig, ServerConfig};
use termos_hw::accel::Accelerators;
use termos_models::cache::Cache;
use termos_models::gguf::{self, Value as G};
use termos_models::llama::Source;
use termos_models::router::{Options, Patience, Router, serve_tcp};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_openai.py")
}

/// Puts a file into the cache as a pull would.
fn put(cache: &Cache, repo: &str, path: &str, content: &[u8]) {
    let file = cache.snapshot_dir(repo, COMMIT).join(path);
    std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
    std::fs::write(file, content).expect("write");
}

fn tiny_gguf(name: &str) -> Vec<u8> {
    let mut v = gguf::build(
        &[
            ("general.architecture", G::Str("llama".into())),
            ("general.name", G::Str(name.into())),
            ("llama.block_count", G::U64(2)),
            ("llama.context_length", G::U64(512)),
            ("llama.embedding_length", G::U64(64)),
            ("llama.attention.head_count", G::U64(4)),
            ("tokenizer.chat_template", G::Str("{{ messages }}".into())),
        ],
        0,
    );
    // Some "weights", so models have sizes.
    v.extend(std::iter::repeat_n(7u8, 200_000));
    v
}

/// Whether a process with `needle` in its command line runs.
fn running(needle: &str) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "args="])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.contains(needle))
}

async fn list(base: &str, query: &str) -> serde_json::Value {
    termos_models::hub::client()
        .expect("client")
        .get(format!("{base}/v1/models{query}"))
        .bearer_auth("router-token")
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json")
}

async fn post(base: &str, token: &str, path: &str, body: serde_json::Value) -> (u16, String) {
    let r = termos_models::hub::client()
        .expect("client")
        .post(format!("{base}{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("request");
    let status = r.status().as_u16();
    (status, r.text().await.expect("body"))
}

#[tokio::test(flavor = "current_thread")]
async fn models_start_on_demand_and_make_room() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        panic!("these tests need python3 for the stand-in server");
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    put(
        &cache,
        "org/alpha-GGUF",
        "alpha-Q4_K_M.gguf",
        &tiny_gguf("alpha"),
    );
    put(
        &cache,
        "org/beta-GGUF",
        "beta-Q8_0.gguf",
        &tiny_gguf("beta"),
    );
    put(
        &cache,
        "org/beta-GGUF",
        "beta-Q4_0.gguf",
        &tiny_gguf("beta small"),
    );
    termos_models::embed::write_tiny_model(&cache.snapshot_dir("org/tiny-bert", COMMIT))
        .expect("bert");
    put(&cache, "org/sidecar-model", "config.json", b"{}");

    let mut config = ModelsConfig {
        // Room for one llama model at a time (each is estimated at ~270 MiB).
        memory_budget: Some(ByteSize(400 << 20)),
        ..ModelsConfig::default()
    };
    config.servers.insert(
        "fake".into(),
        ServerConfig {
            command: vec![
                "python3".into(),
                fake().display().to_string(),
                "--port".into(),
                "{port}".into(),
                "--api-key".into(),
                "{token}".into(),
                "--alias".into(),
                "{repo}".into(),
            ],
            models: vec!["org/sidecar-model".into()],
            ..ServerConfig::default()
        },
    );
    let router = Arc::new(Router::new(Options {
        cache: cache.clone(),
        config,
        detect: Arc::new(|| Accelerators {
            memory_total: 64 << 30,
            memory_available: 32 << 30,
            ..Accelerators::default()
        }),
        llama: Ok(Source::Path(fake())),
        build: LlamaBuild::Cpu,
        token: "router-token".into(),
        patience: Patience::default(),
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let served = tokio::spawn(serve_tcp(Arc::clone(&router), listener));

    // The token is required.
    let (status, _) = post(
        &base,
        "wrong",
        "/v1/chat/completions",
        serde_json::json!({"model": "x"}),
    )
    .await;
    assert_eq!(status, 401);
    let ids = |list: &serde_json::Value| -> Vec<String> {
        let models = list["data"].as_array().expect("data").iter();
        let mut ids: Vec<String> = models
            .map(|m| m["id"].as_str().expect("id").to_owned())
            .collect();
        ids.sort();
        ids
    };
    // Those that answer a chat; the others when asked for.
    let chats = [
        "org/alpha-GGUF",
        "org/beta-GGUF:q4_0",
        "org/beta-GGUF:q8_0",
        "org/sidecar-model",
    ];
    assert_eq!(ids(&list(&base, "").await), chats);
    let mut all = chats.map(str::to_owned).to_vec();
    all.push("org/tiny-bert".into());
    assert_eq!(ids(&list(&base, "?all=true").await), all);

    // A GGUF model starts its llama-server (the stand-in) and streams.
    let (status, text) = post(&base, "router-token", "/v1/chat/completions", serde_json::json!({
        "model": "org/alpha-GGUF", "stream": true, "messages": [{"role": "user", "content": "hi"}]
    })).await;
    assert_eq!(status, 200, "{text}");
    assert!(text.starts_with("data: "), "{text}");
    assert!(
        text.contains("served org/alpha-GGUF as org/alpha-GGUF"),
        "{text}"
    );
    assert!(
        text.contains("--ctx-size 512 --parallel 1 --cache-ram 1 --ctx-checkpoints 8")
            && text.contains("--n-gpu-layers 0")
            && text.contains("--jinja"),
        "{text}"
    );
    assert!(
        !text.contains("--api-key"),
        "the key stays off the command line: {text}"
    );
    assert_eq!(router.loaded().await, ["org/alpha-GGUF"]);

    // Another one does not fit beside it: the first is stopped.
    let (status, text) = post(
        &base,
        "router-token",
        "/v1/chat/completions",
        serde_json::json!({
            "model": "org/beta-GGUF:q8_0", "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("served org/beta-GGUF:q8_0"), "{text}");
    assert_eq!(router.loaded().await, ["org/beta-GGUF:q8_0"]);
    let alpha = cache
        .snapshot_dir("org/alpha-GGUF", COMMIT)
        .join("alpha-Q4_K_M.gguf");
    assert!(
        !running(&alpha.display().to_string()),
        "the evicted server has exited"
    );

    // The embedding model runs in-process with candle.
    let (status, text) = post(
        &base,
        "router-token",
        "/v1/embeddings",
        serde_json::json!({
            "model": "org/tiny-bert", "input": ["hello world", "local models"]
        }),
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(v["data"].as_array().map(Vec::len), Some(2));
    assert_eq!(v["data"][0]["embedding"].as_array().map(Vec::len), Some(8));
    assert_eq!(v["usage"]["prompt_tokens"], 8);
    let (status, _) = post(
        &base,
        "router-token",
        "/v1/chat/completions",
        serde_json::json!({"model": "org/tiny-bert"}),
    )
    .await;
    assert_eq!(status, 400, "chat with an embedding model");

    // A configured server gets its own token and the repository's name.
    let (status, text) = post(
        &base,
        "router-token",
        "/v1/chat/completions",
        serde_json::json!({
            "model": "org/sidecar-model", "messages": []
        }),
    )
    .await;
    assert_eq!(status, 200, "{text}");
    assert!(
        text.contains("served org/sidecar-model as org/sidecar-model"),
        "{text}"
    );

    let (status, text) = post(
        &base,
        "router-token",
        "/v1/chat/completions",
        serde_json::json!({"model": "org/missing"}),
    )
    .await;
    assert_eq!(status, 404);
    assert!(text.contains("termos model pull org/missing"), "{text}");

    let (status, _) = post(&base, "router-token", "/admin/stop", serde_json::json!({})).await;
    assert_eq!(status, 200);
    served.await.expect("stopped");
    assert!(router.loaded().await.is_empty());
    assert!(
        !running(&dir.path().display().to_string()),
        "every backend has exited"
    );
}

/// A router over a cache of its own, on a machine whose free memory a test
/// can change.
struct Rig {
    dir: tempfile::TempDir,
    cache: Cache,
    router: Arc<Router>,
    base: String,
    /// In MiB, as read before each start.
    free: Arc<AtomicU64>,
}

const GIB: u64 = 1024;

impl Rig {
    async fn new(config: ModelsConfig) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::new(dir.path().to_owned());
        let free = Arc::new(AtomicU64::new(64 * GIB));
        let now = Arc::clone(&free);
        let router = Arc::new(Router::new(Options {
            cache: cache.clone(),
            config,
            detect: Arc::new(move || Accelerators {
                memory_total: 64 << 30,
                memory_available: now.load(Ordering::Relaxed) << 20,
                ..Accelerators::default()
            }),
            llama: Ok(Source::Path(fake())),
            build: LlamaBuild::Cpu,
            token: "router-token".into(),
            patience: Patience {
                first: Duration::from_millis(300),
                every: Duration::from_millis(100),
            },
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(serve_tcp(Arc::clone(&router), listener));
        Self {
            dir,
            cache,
            router,
            base,
            free,
        }
    }

    /// A chat model that keeps 128 KiB for each token (as Llama 3.1 8B does)
    /// and can have 128K of them. `odd`: how its server behaves.
    fn model(&self, name: &str, odd: serde_json::Value) -> String {
        let repo = format!("org/{name}");
        let mut file = gguf::build(
            &[
                ("general.architecture", G::Str("llama".into())),
                ("llama.block_count", G::U64(32)),
                ("llama.context_length", G::U64(131_072)),
                ("llama.embedding_length", G::U64(4096)),
                ("llama.attention.head_count", G::U64(32)),
                ("llama.attention.head_count_kv", G::U64(8)),
                (
                    "tokenizer.chat_template",
                    G::Str("{{ tools }}{{ messages }}".into()),
                ),
            ],
            0,
        );
        file.extend(std::iter::repeat_n(7u8, 1000));
        put(&self.cache, &repo, "m.gguf", &file);
        put(
            &self.cache,
            &repo,
            "m.gguf.fake",
            odd.to_string().as_bytes(),
        );
        repo
    }

    /// The contexts its server was started with, one after the other.
    fn starts(&self, repo: &str) -> Vec<u64> {
        let file = self.cache.snapshot_dir(repo, COMMIT).join("m.gguf.starts");
        let text = std::fs::read_to_string(file).unwrap_or_default();
        text.lines()
            .filter_map(|l| {
                let rest = l.split_once("--ctx-size ")?.1;
                rest.split(' ').next()?.parse().ok()
            })
            .collect()
    }

    async fn chat(&self, repo: &str, stream: bool) -> (u16, String) {
        let body = serde_json::json!({
            "model": repo, "stream": stream, "messages": [{"role": "user", "content": "hi"}]
        });
        post(&self.base, "router-token", "/v1/chat/completions", body).await
    }

    /// What `GET /v1/models` says of a model: its context and the note.
    async fn said(&self, repo: &str) -> (u64, String) {
        let all = list(&self.base, "").await;
        let models = all["data"].as_array().expect("data").iter();
        let m = models
            .filter(|m| m["id"] == repo)
            .collect::<Vec<_>>()
            .pop()
            .unwrap_or_else(|| panic!("{repo} in {all}"));
        (
            m["context_length"]
                .as_u64()
                .unwrap_or_else(|| panic!("a context: {m}")),
            m["termos"]["note"].as_str().unwrap_or_default().to_owned(),
        )
    }

    async fn stop(self) {
        self.router.stop();
        tokio::time::timeout(Duration::from_secs(30), self.router.stop_all())
            .await
            .expect("it stops");
        // One that was killed while it started may take a moment to go.
        let since = Instant::now();
        while running(&self.dir.path().display().to_string()) {
            assert!(
                since.elapsed() < Duration::from_secs(10),
                "every backend has exited"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn error_of(text: &str) -> serde_json::Value {
    let v: serde_json::Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"));
    v["error"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn the_context_fits_the_memory_that_is_free_at_each_start() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let one = rig.model("one", serde_json::json!({}));
    let two = rig.model("two", serde_json::json!({}));
    // Before anything runs: what it would get. No GPU: 32K at most.
    assert_eq!(rig.said(&one).await, (32_768, String::new()));
    assert_eq!(rig.chat(&one, false).await.0, 200);
    assert_eq!(rig.starts(&one), [32_768]);
    // Something else takes the memory, which counts at once.
    rig.free.store(4 * GIB, Ordering::Relaxed);
    assert_eq!(rig.said(&two).await.0, 16_384);
    // 16K are 2 GiB, and enough: the first model stays, though it is idle.
    assert_eq!(rig.chat(&two, false).await.0, 200);
    assert_eq!(rig.starts(&two), [16_384]);
    assert_eq!(rig.said(&two).await, (16_384, String::new()));
    assert_eq!(rig.said(&one).await.0, 32_768, "it has what it has");
    assert_eq!(rig.router.loaded().await, [one.clone(), two]);
    // The next would get 4K: too little for an agent. The idle ones go.
    rig.free.store(GIB, Ordering::Relaxed);
    let three = rig.model("three", serde_json::json!({}));
    let (status, text) = rig.chat(&three, false).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(rig.router.loaded().await, [three.as_str()]);
    let (context, note) = rig.said(&three).await;
    assert_eq!(context, 4_096);
    assert!(note.contains("too short for agent work"), "{note}");
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_start_that_fails_for_memory_is_tried_with_less() {
    let rig = Rig::new(ModelsConfig::default()).await;
    // It gets its memory at 16K.
    let some = rig.model("some", serde_json::json!({"memory": 16_384}));
    let (status, text) = rig.chat(&some, false).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(rig.starts(&some), [32_768, 16_384]);
    let (context, note) = rig.said(&some).await;
    assert_eq!(context, 16_384);
    assert_eq!(note, "32K of context did not fit in memory");
    // At 8K, where the system ends it rather than refusing.
    let less = rig.model("less", serde_json::json!({"killed": 8_192}));
    assert_eq!(rig.chat(&less, false).await.0, 200);
    assert_eq!(rig.starts(&less), [32_768, 16_384, 8_192]);
    let (_, note) = rig.said(&less).await;
    assert!(
        note.starts_with(
            "32K of context did not fit in memory; 8K of context is too short for agent work"
        ),
        "{note}"
    );
    // Never: an error that clients do not try again, with what would fit.
    rig.free.store(5 * GIB, Ordering::Relaxed);
    let none = rig.model("none", serde_json::json!({"memory": 100}));
    let (status, text) = rig.chat(&none, false).await;
    assert_eq!(status, 422, "{text}");
    assert_eq!(rig.starts(&none), [16_384, 8_192]);
    let e = error_of(&text);
    assert_eq!(e["code"], "insufficient_memory");
    let message = e["message"].as_str().expect("message");
    assert!(
        message.contains("5.0 GiB of memory are free")
            && message.contains("a smaller quantization, or a smaller model"),
        "{message}"
    );
    assert_eq!(rig.router.loaded().await.len(), 2);
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_model_larger_than_the_machine_is_not_started() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let m = rig.model("m", serde_json::json!({}));
    // 65 GiB for a machine of 64; a sparse file takes none of the disk.
    let file = rig.cache.snapshot_dir(&m, COMMIT).join("m.gguf");
    let open = std::fs::OpenOptions::new().append(true).open(file);
    open.and_then(|f| f.set_len(65 << 30)).expect("grown");
    let (status, text) = rig.chat(&m, false).await;
    assert_eq!(status, 422, "{text}");
    assert!(
        text.contains("insufficient_memory") && text.contains("would fit"),
        "{text}"
    );
    assert!(rig.starts(&m).is_empty(), "nothing was read");
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_number_of_your_own_is_kept() {
    let rig = Rig::new(ModelsConfig {
        context: Context::Tokens(65_536),
        ..ModelsConfig::default()
    })
    .await;
    let m = rig.model("m", serde_json::json!({"memory": 16_384}));
    assert_eq!(rig.said(&m).await, (65_536, String::new()));
    rig.free.store(5 * GIB, Ordering::Relaxed);
    let (status, text) = rig.chat(&m, false).await;
    assert_eq!(status, 422, "{text}");
    assert_eq!(rig.starts(&m), [65_536], "not quietly with less");
    assert!(
        text.contains("65536 tokens of [models] context")
            && text.contains("Now that would be 16384"),
        "{text}"
    );
    // It was read now that 8 GiB are not there.
    let (_, note) = rig.said(&m).await;
    assert_eq!(note, "64K of context may not fit in memory");
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_start_that_would_fail_again_is_not_tried_again() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let why = "error loading model architecture: unknown model architecture: 'tomorrow'";
    let m = rig.model("m", serde_json::json!({"dies": why}));
    let (status, text) = rig.chat(&m, false).await;
    // A 5xx would be tried again, and load it each time.
    assert_eq!(status, 422, "{text}");
    assert!(text.contains(why), "{text}");
    assert_eq!(rig.starts(&m).len(), 1);
    // A port that was taken meanwhile is another matter.
    let port = rig.model(
        "port",
        serde_json::json!({"dies": "srv start: couldn't bind HTTP server socket"}),
    );
    assert_eq!(rig.chat(&port, false).await.0, 503);
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_stream_is_not_silent_while_its_model_loads_or_reads() {
    let rig = Rig::new(ModelsConfig::default()).await;
    for (name, odd) in [
        ("loads", serde_json::json!({"loads": 1.5})),
        ("reads", serde_json::json!({"reads": 1.5})),
    ] {
        let m = rig.model(name, odd);
        let (status, text) = rig.chat(&m, true).await;
        assert_eq!(status, 200, "{text}");
        let comments = text.matches(": waiting for the model\n\n").count();
        assert!(comments >= 5, "{name}: {text}");
        assert!(text.starts_with(": "), "{text}");
        assert!(text.contains(&format!("served {m}")), "{text}");
        assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    }
    // One that is there answers without them.
    let fast = rig.model("fast", serde_json::json!({}));
    rig.chat(&fast, false).await;
    let (_, text) = rig.chat(&fast, true).await;
    assert!(text.starts_with("data: "), "{text}");
    // Without a stream nothing can be said in between.
    let whole = rig.model("whole", serde_json::json!({"loads": 1.0}));
    let (status, text) = rig.chat(&whole, false).await;
    assert_eq!(status, 200);
    assert!(text.starts_with('{'), "{text}");
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn what_goes_wrong_after_a_comment_is_an_event() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let event = |text: &str| -> serde_json::Value {
        let (_, data) = text
            .split_once("data: ")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(
            data.ends_with("\n\n") && data.trim_end().lines().count() == 1,
            "{text}"
        );
        error_of(data)
    };
    // The prompt is too long, which llama-server says once it has loaded.
    let long = rig.model("long", serde_json::json!({"loads": 1.0, "limit": 10}));
    let (status, text) = rig.chat(&long, true).await;
    assert_eq!(status, 200);
    let e = event(&text);
    assert_eq!(e["type"], "exceed_context_size_error");
    assert_eq!(e["n_ctx"], 32_768, "{e}");
    assert!(e["n_prompt_tokens"].as_u64() > Some(10), "{e}");
    // Now that it is there, the same with its own status.
    let (status, text) = rig.chat(&long, true).await;
    assert_eq!(status, 400);
    assert_eq!(error_of(&text)["type"], "exceed_context_size_error");
    // It never starts: three tries take longer than the first silence.
    let none = rig.model("none", serde_json::json!({"memory": 100}));
    let (status, text) = rig.chat(&none, true).await;
    let e = if status == 200 {
        event(&text)
    } else {
        error_of(&text)
    };
    assert_eq!(e["code"], "insufficient_memory", "{text}");
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn loading_outlives_the_request_that_began_it() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let m = rig.model("slow", serde_json::json!({"loads": 1.5}));
    let client = termos_models::hub::client().expect("client");
    for stream in [false, true] {
        // It gives up while the model loads.
        let gone = client
            .post(format!("{}/v1/chat/completions", rig.base))
            .bearer_auth("router-token")
            .json(&serde_json::json!({"model": m, "stream": stream, "messages": []}))
            .timeout(Duration::from_millis(500))
            .send()
            .await;
        if let Ok(r) = gone {
            assert!(r.bytes().await.is_err(), "it gave up");
        }
        assert!(rig.router.loaded().await.is_empty());
    }
    let loading = list(&rig.base, "").await;
    assert_eq!(loading["data"][0]["termos"]["loading"], true, "{loading}");
    // Nobody asks any more, and it is there all the same.
    let since = Instant::now();
    while rig.router.loaded().await.is_empty() {
        assert!(
            since.elapsed() < Duration::from_secs(20),
            "it is not loaded"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(rig.chat(&m, false).await.0, 200);
    assert_eq!(rig.starts(&m).len(), 1, "started once for all three");
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_router_that_stops_ends_what_it_loads() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let m = rig.model("slow", serde_json::json!({"loads": 600}));
    let _ = tokio::time::timeout(Duration::from_secs(1), rig.chat(&m, false)).await;
    assert_eq!(rig.starts(&m).len(), 1);
    let since = Instant::now();
    rig.stop().await;
    assert!(since.elapsed() < Duration::from_secs(10));
}

#[tokio::test(flavor = "current_thread")]
async fn only_what_can_answer_is_listed() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let m = rig.model("good", serde_json::json!({}));
    let of = |arch: &str| gguf::build(&[("general.architecture", G::Str(arch.into()))], 0);
    put(&rig.cache, "org/projector", "p.gguf", &of("clip"));
    put(&rig.cache, "org/embed", "e.gguf", &of("nomic-bert"));
    put(&rig.cache, "org/cut", "c-00001-of-00002.gguf", &of("llama"));
    let ids = |v: &serde_json::Value| -> Vec<String> {
        let models = v["data"].as_array().expect("data").iter();
        models
            .map(|m| m["id"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    assert_eq!(ids(&list(&rig.base, "").await), ["org/good"]);
    let all = list(&rig.base, "?all=true").await;
    assert_eq!(
        ids(&all),
        ["org/cut", "org/embed", "org/good", "org/projector"]
    );
    // The part that is missing is said, and how to get it.
    let (status, text) = rig.chat("org/cut", false).await;
    assert_eq!(status, 404);
    assert!(
        text.contains("not complete")
            && text.contains("`termos model pull org/cut:c-00001-of-00002.gguf`"),
        "{text}"
    );
    // Counting a prompt's tokens is passed on.
    let (status, text) = post(
        &rig.base,
        "router-token",
        "/v1/chat/completions/input_tokens",
        serde_json::json!({"model": m, "messages": []}),
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert!(
        v["input_tokens"].as_u64() > Some(0) && v["of"] == "org/good",
        "{v}"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_model_with_too_little_starts_again_when_there_is_more() {
    let rig = Rig::new(ModelsConfig::default()).await;
    rig.free.store(2 * GIB, Ordering::Relaxed);
    let m = rig.model("m", serde_json::json!({}));
    assert_eq!(rig.chat(&m, false).await.0, 200);
    rig.free.store(256, Ordering::Relaxed);
    let (context, note) = rig.said(&m).await;
    assert_eq!(context, 8_192);
    assert!(
        note.contains("too short for agent work") && note.contains("Close something"),
        "{note}"
    );
    // Somebody did. It is said before the next request, and true for it.
    rig.free.store(64 * GIB, Ordering::Relaxed);
    assert_eq!(rig.said(&m).await, (32_768, String::new()));
    assert_eq!(rig.chat(&m, false).await.0, 200);
    assert_eq!(rig.starts(&m), [8_192, 32_768]);
    assert_eq!(rig.chat(&m, false).await.0, 200);
    assert_eq!(rig.starts(&m).len(), 2, "enough is enough");
    // One that did not get its memory when there seemed to be some would only
    // fail again, until there is more.
    rig.free.store(32 * GIB, Ordering::Relaxed);
    let less = rig.model("less", serde_json::json!({"memory": 8_192}));
    assert_eq!(rig.chat(&less, false).await.0, 200);
    // It has 1 GiB of it now.
    rig.free.store(31 * GIB, Ordering::Relaxed);
    assert_eq!(rig.chat(&less, false).await.0, 200);
    assert_eq!(rig.starts(&less), [32_768, 16_384, 8_192]);
    assert_eq!(rig.said(&less).await.0, 8_192);
    rig.free.store(48 * GIB, Ordering::Relaxed);
    assert_eq!(rig.chat(&less, false).await.0, 200);
    assert_eq!(rig.starts(&less).len(), 6);
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn what_an_idle_model_takes_is_promised_to_the_next() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let one = rig.model("one", serde_json::json!({}));
    let two = rig.model("two", serde_json::json!({}));
    assert_eq!(rig.chat(&one, false).await.0, 200);
    // Too little for agent work beside the first, which makes way.
    rig.free.store(2 * GIB, Ordering::Relaxed);
    assert_eq!(rig.said(&two).await, (32_768, String::new()));
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn why_a_context_is_short_is_said() {
    let said = async |context, own: Option<u64>, template: &str| {
        let rig = Rig::new(ModelsConfig {
            context,
            ..ModelsConfig::default()
        })
        .await;
        let mut keys = vec![
            ("general.architecture", G::Str("llama".into())),
            ("llama.block_count", G::U64(2)),
            ("llama.embedding_length", G::U64(64)),
            ("llama.attention.head_count", G::U64(4)),
            ("tokenizer.chat_template", G::Str(template.into())),
        ];
        keys.extend(own.map(|n| ("llama.context_length", G::U64(n))));
        put(&rig.cache, "org/m", "m.gguf", &gguf::build(&keys, 0));
        let said = rig.said("org/m").await;
        rig.stop().await;
        said
    };
    let tools = "{% if tools %}";
    // More memory would not help a model that was made for 4K.
    let (context, note) = said(Context::Auto, Some(4_096), tools).await;
    assert_eq!(context, 4_096);
    assert!(note.contains("all this model can"), "{note}");
    assert!(
        !note.contains("memory") && note.contains("take another"),
        "{note}"
    );
    // The user's own number.
    let (_, note) = said(Context::Tokens(8_192), Some(131_072), tools).await;
    assert!(
        note.contains("your number") && note.contains("termos models stop"),
        "{note}"
    );
    // Enough context, but nothing to work with.
    let (context, note) = said(Context::Auto, Some(131_072), "{{ messages }}").await;
    assert_eq!(context, 32_768);
    assert!(note.starts_with("it was not made to use tools"), "{note}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_model_that_answers_is_not_stopped_for_another() {
    let rig = Rig::new(ModelsConfig {
        // Room for one of them.
        memory_budget: Some(ByteSize(6 << 30)),
        ..ModelsConfig::default()
    })
    .await;
    let one = rig.model("one", serde_json::json!({"reads": 1.5}));
    let two = rig.model("two", serde_json::json!({"reads": 0.5}));
    assert_eq!(rig.chat(&one, false).await.0, 200);
    let later = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let asked = Instant::now();
        let answer = rig.chat(&two, true).await;
        (answer, asked.elapsed())
    };
    let (first, (second, waited)) = tokio::join!(rig.chat(&one, false), later);
    assert_eq!(first.0, 200, "{}", first.1);
    assert_eq!(second.0, 200, "{}", second.1);
    assert!(
        second.1.contains("served org/two") && second.1.contains(": waiting"),
        "{}",
        second.1
    );
    assert!(waited > Duration::from_millis(1000), "{waited:?}");
    assert_eq!((rig.starts(&one).len(), rig.starts(&two).len()), (1, 1));
    assert_eq!(rig.router.loaded().await, [two]);
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_server_that_ended_is_started_again() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let m = rig.model("m", serde_json::json!({"crashes": true}));
    // The one who asked is told, with what may be tried again.
    assert_eq!(rig.chat(&m, false).await.0, 502);
    let since = Instant::now();
    while list(&rig.base, "").await["data"][0]["termos"]["loaded"] != false {
        assert!(since.elapsed() < Duration::from_secs(10), "it is listed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, text) = rig.chat(&m, false).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(rig.starts(&m).len(), 2);
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_server_that_says_nothing_does_not_block_the_others() {
    let mut config = ModelsConfig::default();
    config.servers.insert(
        "mute".into(),
        ServerConfig {
            command: vec![
                "python3".into(),
                fake().display().to_string(),
                "--port".into(),
                "{port}".into(),
                "--mute".into(),
            ],
            models: vec!["org/mute".into()],
            start_timeout: Some(1),
            ..ServerConfig::default()
        },
    );
    let rig = Rig::new(config).await;
    put(&rig.cache, "org/mute", "config.json", b"{}");
    let m = rig.model("m", serde_json::json!({}));
    let since = Instant::now();
    let ((status, text), (other, _)) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(rig.chat("org/mute", false), rig.chat(&m, false))
    })
    .await
    .expect("it gives up");
    assert_eq!(status, 422, "{text}");
    assert!(text.contains("did not start within 1s"), "{text}");
    assert_eq!(other, 200);
    assert!(since.elapsed() < Duration::from_secs(10));
    rig.stop().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn weights_of_a_model_on_the_cpu_are_not_free() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let one = rig.model("one", serde_json::json!({"maps": 300}));
    let two = rig.model("two", serde_json::json!({}));
    assert_eq!(rig.chat(&one, false).await.0, 200);
    // 16K need 3133 MiB. Linux would say that there are 3300, but 300 of them
    // are the first model's weights: that one has to go for it.
    rig.free.store(3_300, Ordering::Relaxed);
    assert_eq!(rig.chat(&two, false).await.0, 200);
    assert_eq!(rig.router.loaded().await, [two]);
    rig.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_model_that_was_removed_is_stopped() {
    let rig = Rig::new(ModelsConfig::default()).await;
    let m = rig.model("m", serde_json::json!({}));
    let other = rig.model("other", serde_json::json!({}));
    for id in [&m, &other] {
        assert_eq!(rig.chat(id, false).await.0, 200);
    }
    let file = rig.cache.snapshot_dir(&m, COMMIT).join("m.gguf");
    assert!(running(&file.display().to_string()));
    rig.cache.remove(&m).expect("removed");
    // Its memory, and its file on the disk, are free at the next question.
    let all = list(&rig.base, "").await;
    assert_eq!(all["data"].as_array().map(Vec::len), Some(1), "{all}");
    assert_eq!(rig.router.loaded().await, [other]);
    assert!(!running(&file.display().to_string()));
    rig.stop().await;
}
