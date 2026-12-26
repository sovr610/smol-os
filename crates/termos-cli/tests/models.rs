// SPDX-License-Identifier: GPL-3.0-or-later
//! Local models through the real binary: a downloaded model that needs no
//! settings, what `model info` says of the context, and a router that
//! listens before anything is fetched. llama-server, mise and the Hub are
//! stand-ins; no model is downloaded.

// The stand-ins are scripts run by their shebang.
#![cfg(unix)]

mod common;

#[path = "../../termos-models/tests/common/mod.rs"]
mod hub;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Env, Termos, write_script};
use termos_models::cache::Cache;
use termos_models::gguf::{self, Value as G};

const T: Duration = Duration::from_secs(30);

fn fake_server() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../termos-models/tests/fixtures/fake_openai.py")
        .canonicalize()
        .expect("the stand-in")
}

/// A chat model's file: Llama 3.1 8B's shape and a few bytes of weights. Its
/// chat template has no tools.
fn chat_file() -> Vec<u8> {
    let mut file = gguf::build(
        &[
            ("general.architecture", G::Str("llama".into())),
            ("llama.block_count", G::U64(32)),
            ("llama.context_length", G::U64(131_072)),
            ("llama.embedding_length", G::U64(4096)),
            ("llama.attention.head_count", G::U64(32)),
            ("llama.attention.head_count_kv", G::U64(8)),
            ("tokenizer.chat_template", G::Str("{{ messages }}".into())),
        ],
        0,
    );
    file.extend(std::iter::repeat_n(7u8, 1000));
    file
}

/// An environment with a cache of downloaded models and a stand-in for
/// llama-server. Dropping it stops the router.
struct Local {
    env: Arc<Env>,
    _cache: tempfile::TempDir,
}

impl Local {
    fn new(config: &str, models: &[&str], more: Vec<(&'static str, PathBuf)>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::new(dir.path().to_owned());
        for repo in models {
            let snapshot = cache.snapshot_dir(repo, hub::COMMIT);
            std::fs::create_dir_all(&snapshot).expect("mkdir");
            std::fs::write(snapshot.join("m.gguf"), chat_file()).expect("write");
        }
        let mut vars = vec![("HF_HUB_CACHE", dir.path().to_owned())];
        if !more.iter().any(|(k, _)| *k == "TERMOS_MISE") {
            vars.push(("TERMOS_LLAMA_SERVER", fake_server()));
        }
        vars.extend(more);
        Self {
            env: Env::with_vars(config, vars),
            _cache: dir,
        }
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let out = self.env.run(args);
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        text(&out.stdout)
    }

    #[track_caller]
    fn fails(&self, args: &[&str]) -> String {
        let out = self.env.run(args);
        assert!(!out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        let _ = self.env.run(&["models", "stop"]);
    }
}

#[test]
fn a_downloaded_model_answers_without_settings() {
    let l = Local::new("", &["org/m"], Vec::new());
    // It is found, started and asked: nothing was written anywhere.
    let answer = l.ok(&["agent", "ask", "hello"]);
    assert!(answer.contains("served org/m as org/m"), "{answer}");
    let listed = l.ok(&["agent", "models", "local"]);
    assert!(
        listed.contains("org/m") && listed.contains("tokens of context"),
        "{listed}"
    );
    assert!(l.ok(&["agent", "profiles"]).contains("local"));
    let status = l.ok(&["models", "status"]);
    assert!(
        status.contains("loaded") && status.contains("K of context"),
        "{status}"
    );
    // The harness goes where it is configured to, and nowhere else.
    let harness = l.ok(&["harness", "status"]);
    assert!(!harness.contains("local"), "{harness}");
    assert!(!harness.contains("org/m"), "{harness}");
}

#[test]
fn no_model_or_more_than_one_is_said() {
    let none = Local::new("", &[], Vec::new());
    let e = none.fails(&["agent", "ask", "hello"]);
    assert!(e.contains("no providers are configured"), "{e}");
    // A model for embeddings is none that answers.
    let two = Local::new("", &["org/a", "org/b"], Vec::new());
    let e = two.fails(&["agent", "ask", "hello"]);
    assert!(
        e.contains("--model") && e.contains("org/a") && e.contains("org/b"),
        "{e}"
    );
    let answer = two.ok(&["agent", "ask", "--model", "org/b", "hello"]);
    assert!(answer.contains("served org/b"), "{answer}");
}

#[test]
fn a_window_opens_on_a_downloaded_model_and_says_when_it_is_too_short() {
    let l = Local::new("[models]\ncontext = 8192", &["org/m"], Vec::new());
    let t = Termos::start_in(Arc::clone(&l.env));
    t.wait_ready();
    t.send(b"\x02a");
    t.wait_for("the agent, without a question", T, |s| {
        s.contains("Enter sends")
    });
    t.wait_for("what is too short", T, |s| {
        s.contains("8K of context is too short")
            && s.contains("termos models stop")
            && s.contains("work with files")
    });
    t.send(b"hello\r");
    t.wait_for("the answer", T, |s| s.contains("served org/m"));
}

#[test]
fn the_router_listens_before_anything_is_fetched() {
    // A mise that takes its time, as a download does, and says when it was
    // called. What it installs is the stand-in.
    let dir = tempfile::tempdir().expect("tempdir");
    let called = dir.path().join("called");
    let mise = dir.path().join("mise");
    write_script(
        &mise,
        &format!(
            "#!/bin/sh\necho \"$1\" >> '{called}'\ncase \"$1\" in\n--version) sleep 2; echo 2026.10.14 ;;\n\
             install-into) mkdir -p \"$3\"; cp '{server}' \"$3/llama-server\"; echo \"$2\" >> '{called}' ;;\n\
             *) exit 1 ;;\nesac\n",
            called = called.display(),
            server = fake_server().display(),
        ),
    );
    let hub = hub::MockHub::start();
    hub.add("org/n-GGUF", "n-Q4_K_M.gguf", &chat_file());
    let l = Local::new(
        "[models]\nllama-cpp = \"cpu\"",
        &["org/m"],
        vec![
            ("TERMOS_MISE", mise),
            ("HF_ENDPOINT", PathBuf::from(&hub.base)),
        ],
    );
    let pull = ["model", "pull", "org/n-GGUF", "-y"];
    let later = "its first question installs llama.cpp";
    assert!(l.ok(&pull).contains(later), "it is said before");
    let mut router = l
        .env
        .command_in(l.env.path(), &["models", "serve"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    let file = termos_core::models_endpoint::path(&l.env.paths());
    let since = Instant::now();
    while !file.exists() {
        assert!(since.elapsed() < T, "the router does not listen");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!called.exists(), "nobody needs mise yet");
    let answer = l.ok(&["agent", "ask", "--model", "org/m", "hello"]);
    assert!(answer.contains("served org/m"), "{answer}");
    let calls = std::fs::read_to_string(&called).expect("mise was called");
    assert!(
        calls.contains("install-into\ngithub:ggml-org/llama.cpp[asset_pattern="),
        "{calls}"
    );
    // Installed: the next router does not need mise at all.
    l.ok(&["models", "stop"]);
    router.wait().expect("it ended");
    std::fs::remove_file(&called).expect("remove");
    assert!(l.ok(&["models", "setup"]).contains("llama-server"));
    assert!(!l.ok(&pull).contains(later));
    assert!(!called.exists(), "it is there already");
}

#[test]
fn model_info_says_how_long_a_conversation_can_be() {
    let hub = hub::MockHub::start();
    hub.add("org/m-GGUF", "m-Q4_K_M.gguf", &chat_file());
    let info = |config: &str| {
        let l = Local::new(config, &[], vec![("HF_ENDPOINT", PathBuf::from(&hub.base))]);
        l.ok(&["model", "info", "org/m-GGUF"])
    };
    let auto = info("");
    assert!(auto.contains("K of context"), "{auto}");
    assert!(!auto.contains("too short"), "{auto}");
    assert!(auto.contains("not made to use tools"), "{auto}");
    // A number too small for agents, and what would be taken instead.
    let small = info("[models]\ncontext = 4096");
    assert!(
        small.contains("4K of context: too short for agent work"),
        "{small}"
    );
    assert!(small.contains("\"auto\" would take"), "{small}");
    // One that does not fit (128 KiB a token: 16 GiB of cache for 128K).
    let l = Local::new(
        "[models]\ncontext = 131072\nmemory-budget = \"1G\"",
        &[],
        vec![("HF_ENDPOINT", PathBuf::from(&hub.base))],
    );
    let pulled = l.ok(&["model", "pull", "org/m-GGUF:q4_k_m", "-y"]);
    assert!(pulled.contains("131072 tokens of context"), "{pulled}");
}

/// With another provider in the config, prefix `a` does not lead to the model.
#[test]
fn a_pull_says_where_the_agent_finds_the_model() {
    let hub = hub::MockHub::start();
    hub.add("org/m-GGUF", "m-Q4_K_M.gguf", &chat_file());
    let pulled = |config: &str| {
        let l = Local::new(config, &[], vec![("HF_ENDPOINT", PathBuf::from(&hub.base))]);
        l.ok(&["model", "pull", "org/m-GGUF", "-y"])
    };
    let alone = pulled("");
    assert!(alone.contains("can use it now: prefix a"), "{alone}");
    let other =
        "[agents.providers.box]\nkind = \"openai-compatible\"\nbase-url = \"http://box/v1\"";
    let beside = pulled(other);
    assert!(
        beside.contains("can use it now: “Get started”") && !beside.contains("prefix a"),
        "{beside}"
    );
}
