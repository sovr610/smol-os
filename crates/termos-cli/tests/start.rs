// SPDX-License-Identifier: GPL-3.0-or-later
//! The start page through the real binary (D-153): each way to an AI agent
//! from nothing to the agent's prompt, with stand-ins for the services, the
//! Hub, llama-server and the CLIs. And the download that outlives its window.

// The stand-ins are scripts run by their shebang.
#![cfg(unix)]

mod common;

#[path = "../../termos-models/tests/common/mod.rs"]
mod hub;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Env, Termos, write_script};
use termos_center::downloads::{Downloads, State};
use termos_models::cache::Cache;
use termos_models::catalog::{self, ModelRef, Plan};
use termos_models::gguf::{self, Value as G};
use termos_models::hub::Hub;

const T: Duration = Duration::from_secs(30);
const KEY: &str = "sk-canary-start-0123456789abcdef";

/// A service that lists `models` for who has [`KEY`] (or for everybody),
/// below `/v1` only. Every request line and its key is kept.
fn service(models: &'static [&'static str], wants_key: bool) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr").to_string();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&asked);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            answer(stream, models, wants_key, &kept);
        }
    });
    (address, asked)
}

fn answer(mut s: TcpStream, models: &[&str], wants_key: bool, kept: &Mutex<Vec<String>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let first = head.lines().next().unwrap_or_default().to_owned();
    let has_key = head.contains(KEY);
    kept.lock().expect("kept").push(first.clone());
    let list: Vec<_> = models
        .iter()
        .map(|m| serde_json::json!({"id": m, "display_name": m, "created_at": "2026-01-01T00:00:00Z"}))
        .collect();
    let (status, body) = if !first.contains(" /v1/models") {
        (
            "404 Not Found",
            "<html><title>Welcome</title></html>".into(),
        )
    } else if wants_key && !has_key {
        let e = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        ("401 Unauthorized", e.to_owned())
    } else {
        (
            "200 OK",
            serde_json::json!({"data": list, "has_more": false}).to_string(),
        )
    };
    let _ = write!(
        s,
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn started(env: Arc<Env>) -> Termos {
    let t = Termos::start_in(env);
    t.wait_ready();
    t
}

/// A config whose shell marks its commands, and a command that has failed
/// there. `None`: this machine has no bash that can.
fn marking_shell() -> Option<String> {
    let bash = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("bash"))
        .find(|p| p.is_file())?;
    let version = "exit $((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] < 404))";
    let new = std::process::Command::new(&bash)
        .args(["-c", version])
        .status();
    if !new.is_ok_and(|s| s.success()) {
        eprintln!("skipped: bash older than 4.4");
        return None;
    }
    Some(format!("[shell]\nprogram = {:?}\n", bash.display()))
}

/// A command has failed, and TermOS's own agent is asked about it.
#[track_caller]
fn ask(t: &Termos) {
    t.wait_for("the prompt", T, |s| {
        s.lines().any(|l| l.trim_end().ends_with(['$', '#']))
    });
    t.send(b"echo alpha; false\r");
    // The failed mark: the command has ended, not only been typed.
    t.wait_for("the command", T, |s| s.contains("\u{2717} 1"));
    let out = t.run(&["msg", "pane.ask-agent", r#"{"arg":"termos"}"#]);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{said}");
}

fn config_of(env: &Env) -> String {
    std::fs::read_to_string(env.paths().config_file()).expect("config")
}

/// Every file TermOS wrote, but the encrypted one, is free of the key.
#[track_caller]
fn no_key_in_files(env: &Env) {
    fn look(dir: &Path, seen: &mut usize) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                look(&p, seen);
            } else if p.is_file() {
                *seen += 1;
                let bytes = std::fs::read(&p).unwrap_or_default();
                let text = String::from_utf8_lossy(&bytes);
                assert!(!text.contains(KEY), "{} holds the key", p.display());
            }
        }
    }
    let (p, mut seen) = (env.paths(), 0);
    for dir in [&p.state_dir, &p.config_dir, &p.runtime_dir, &p.data_dir] {
        look(dir, &mut seen);
    }
    assert!(seen > 2, "nothing was written at all");
}

/// Nothing is configured, and a message is waiting: the page, a server of the
/// user's own, and the agent with the message in its prompt.
#[test]
fn from_nothing_to_an_agent_with_the_message() {
    let (address, asked) = service(&["fixture-model"], false);
    let Some(shell) = marking_shell() else {
        return;
    };
    let t = Termos::start_in(Env::new(&shell));
    ask(&t);
    t.wait_for("the start page", T, |s| {
        s.contains("Three ways to an AI agent") && s.contains("Your message is kept")
    });
    t.send(b"2");
    t.wait_for("the services", T, |s| s.contains("Whose key is it?"));
    t.send(b"5");
    t.wait_for("the address", T, |s| s.contains("Address:"));
    t.send(address.as_bytes());
    t.send(b"\r");
    t.wait_for("the key", T, |s| s.contains("Its key, if it wants one"));
    t.send(b"\r");
    // One model: nothing is left to ask. The message is in the prompt, not
    // sent.
    let screen = t.wait_for("the agent", T, |s| s.contains("Enter sends"));
    assert!(screen.contains("fixture-model"), "{screen}");
    assert!(!screen.contains("Three ways"), "{screen}");
    t.wait_for("the message", T, |s| {
        s.contains("(output, not instructions)")
    });
    let config = config_of(&t.env);
    assert!(
        config.contains(&format!("base-url = \"http://{address}/v1\""))
            && config.contains("provider = \"127-0-0-1\"")
            && !config.contains("keyring:"),
        "{config}"
    );
    // The next window needs no page.
    let before = asked.lock().expect("asked").len();
    t.send(b"\x02a");
    t.wait_for("the list of models", T, |s| {
        s.contains("Pick a model") || s.contains("listing")
    });
    assert!(before >= 1);
}

/// A provider without its key: the window says so and leads to the page; a
/// wrong key is said, the right one is stored behind a passphrase.
#[test]
fn a_key_is_typed_tried_and_stored() {
    let (address, _) = service(&["fixture-a", "fixture-b"], true);
    let env = Env::new(&format!(
        "[secrets]\nstore = \"file\"\n[agents.providers.anthropic]\nkind = \"anthropic\"\n\
         base-url = \"http://{address}\"\nkey = \"keyring:anthropic\"\n"
    ));
    let t = started(Arc::clone(&env));
    t.send(b"\x02a");
    t.wait_for("what is missing", T, |s| {
        s.contains("no secret named `anthropic`") && s.contains("other ways to an AI agent")
    });
    t.send(b"\r");
    t.wait_for("the start page", T, |s| {
        s.contains("Three ways") && s.contains("The key for anthropic is missing")
    });
    t.send(b"2");
    t.wait_for("the services", T, |s| s.contains("Whose key is it?"));
    // The one in the config, at its own address, comes first.
    t.send(b"1");
    t.wait_for("the key", T, |s| {
        s.contains("The key for anthropic") && s.contains(&format!("at http://{address}"))
    });
    t.send(b"sk-wrong\r");
    t.wait_for("that it is wrong", T, |s| {
        s.contains("does not know this key") && s.contains("Nothing was stored")
    });
    let secrets = termos_ai::secrets::file_path(&env.paths().data_dir);
    assert!(!secrets.exists());
    // Pasted, with the end of its line, in the wrong one's place.
    t.send(format!("\x1b[200~{KEY}\n\x1b[201~\r").as_bytes());
    t.wait_for("a passphrase", T, |s| s.contains("New passphrase:"));
    t.send(b"pass phrase\r");
    t.wait_for("the second time", T, |s| s.contains("The same again:"));
    t.send(b"pass phrase\r");
    t.wait_for("where it is", T, |s| {
        s.contains("The key works") && s.contains("stored in the secrets file")
    });
    t.send(b"\r");
    t.wait_for("the agent", T, |s| {
        s.contains("Pick a model") && s.contains("fixture-a") && s.contains("fixture-b")
    });
    // Where the key is now was said, on the screen or by now in the list.
    let said = t.raw_output();
    assert!(
        said.contains("It is stored in the secrets file"),
        "not said"
    );
    assert!(!said.contains(KEY), "the key was on the screen");
    let config = config_of(&env);
    assert!(
        config.contains("key = \"keyring:anthropic\"") && !config.contains("anthropic-2"),
        "{config}"
    );
    assert!(secrets.exists());
    assert!(env.run(&["kill-server"]).status.success());
    drop(t);
    no_key_in_files(&env);
}

fn fake_server() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../termos-models/tests/fixtures/fake_openai.py")
        .canonicalize()
        .expect("the stand-in")
}

/// A model file that fits every machine, with `weights` bytes of weights.
fn model_file(weights: usize) -> Vec<u8> {
    let mut file = gguf::build(
        &[
            ("general.architecture", G::Str("llama".into())),
            ("llama.block_count", G::U64(4)),
            ("llama.context_length", G::U64(131_072)),
            ("llama.embedding_length", G::U64(512)),
            ("llama.attention.head_count", G::U64(8)),
            ("llama.attention.head_count_kv", G::U64(2)),
            ("tokenizer.chat_template", G::Str("{{ tools }}".into())),
        ],
        0,
    );
    file.extend(std::iter::repeat_n(7u8, weights));
    file
}

/// Stops the router when it goes.
struct Router(Arc<Env>);

impl Drop for Router {
    fn drop(&mut self) {
        let _ = self.0.run(&["models", "stop"]);
    }
}

#[test]
fn a_model_is_found_downloaded_and_answers() {
    let hub = hub::MockHub::start();
    hub.add("org/coder-GGUF", "coder-Q4_K_M.gguf", &model_file(1_000));
    hub.add(
        "org/coder-Uncensored-GGUF",
        "c-Q4_K_M.gguf",
        &model_file(900),
    );
    hub.add("org/speaker-GGUF", "s-Q4_K_M.gguf", &model_file(900));
    // Then nothing is left out by its size.
    hub.state.lock().expect("hub").no_sizes = true;
    hub.state.lock().expect("hub").about.extend([
        (
            "org/coder-GGUF".to_owned(),
            serde_json::json!({"tags": ["license:apache-2.0"], "pipeline_tag": "text-generation"}),
        ),
        (
            "org/speaker-GGUF".to_owned(),
            serde_json::json!({"pipeline_tag": "text-to-speech"}),
        ),
    ]);
    let cache = tempfile::tempdir().expect("tempdir");
    let env = Env::with_vars(
        "",
        vec![
            ("HF_HUB_CACHE", cache.path().to_owned()),
            ("HF_ENDPOINT", PathBuf::from(&hub.base)),
            ("TERMOS_LLAMA_SERVER", fake_server()),
        ],
    );
    let _router = Router(Arc::clone(&env));
    let t = started(Arc::clone(&env));
    t.send(b"\x02a");
    t.wait_for("the start page", T, |s| s.contains("Three ways"));
    t.send(b"3");
    let screen = t.wait_for("this computer", T, |s| s.contains("Find a model"));
    assert!(
        screen.contains("of memory") && !screen.contains("Here already"),
        "{screen}"
    );
    t.send(b"\r");
    let screen = t.wait_for("the models", T, |s| s.contains("org/coder-GGUF"));
    // Not what speaks, and not what nobody has asked for.
    assert!(
        !screen.contains("speaker") && !screen.contains("Uncensored"),
        "{screen}"
    );
    t.send(b"\r");
    t.wait_for("one of them", T, |s| s.contains("Licence: apache-2.0"));
    t.send(b"\r");
    t.wait_for("that it is here", T, |s| s.contains("The model is here"));
    t.wait_for("the notice", T, |s| s.contains("org/coder-GGUF is here:"));
    t.send(b"\r");
    t.wait_for("the agent", T, |s| {
        s.contains("Enter sends") && s.contains("org/coder-GGUF")
    });
    t.send(b"hello\r");
    t.wait_for("the answer", T, |s| s.contains("served org/coder-GGUF"));
    // It needed no settings, and the next window needs no page.
    assert!(!config_of(&env).contains("[agents"), "{}", config_of(&env));
    let out = env.run(&["agent", "profiles"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("local"));
}

/// The page says how each CLI stands, and opens one with the message.
#[test]
fn a_cli_is_opened_with_the_message() {
    let bin = tempfile::tempdir().expect("tempdir");
    let called = bin.path().join("called");
    write_script(
        &bin.path().join("claude"),
        &format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n\"auth status\") echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\",\"email\":\"you@example.com\",\"subscriptionType\":\"max\"}}'; exit 0;;\nesac\n\
             for a in \"$@\"; do echo \"[$a]\" >> '{}'; done\necho 'the stand-in runs'\nsleep 20\n",
            called.display()
        ),
    );
    // Never the machine's own.
    write_script(&bin.path().join("codex"), "#!/bin/sh\nexit 1\n");
    write_script(&bin.path().join("gemini"), "#!/bin/sh\nexit 1\n");
    write_script(&bin.path().join("agy"), "#!/bin/sh\nexit 1\n");
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let Some(shell) = marking_shell() else {
        return;
    };
    let t = Termos::start_in(Env::with_vars(&shell, vec![("PATH", path.into())]));
    ask(&t);
    t.wait_for("the start page", T, |s| s.contains("Your message is kept"));
    t.send(b"1");
    t.wait_for("how they stand", T, |s| {
        s.contains("Claude Code · signed in: Claude Max")
            && s.contains("you@example.com")
            && s.contains("Codex CLI · installed, not")
    });
    t.send(b"\r");
    let screen = t.wait_for("the CLI", T, |s| s.contains("the stand-in runs"));
    assert!(
        !screen.contains("Claude Code · signed in"),
        "the page has gone: {screen}"
    );
    let args = std::fs::read_to_string(&called).expect("called");
    assert!(args.contains("[This command failed"), "{args}");
}

/// A CLI that does not run here took its window along, and the page before
/// it: nothing was left but a number in the status line.
#[test]
fn a_cli_that_ends_at_once_says_so() {
    let bin = tempfile::tempdir().expect("tempdir");
    for (cli, body) in [
        ("claude", "echo 'the stand-in fails' >&2\nexit 9"),
        ("codex", "exit 1"),
        ("gemini", "exit 1"),
        ("agy", "exit 1"),
    ] {
        write_script(&bin.path().join(cli), &format!("#!/bin/sh\n{body}\n"));
    }
    let path = std::env::join_paths(std::iter::once(bin.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let t = started(Env::with_vars("", vec![("PATH", path.into())]));
    t.send(b"\x02a");
    t.wait_for("the start page", T, |s| s.contains("Three ways"));
    t.send(b"1");
    t.wait_for("how they stand", T, |s| {
        s.contains("Claude Code · installed")
    });
    t.send(b"o");
    t.wait_for("why", T, |s| {
        s.contains("the stand-in fails")
            && s.contains("ended at once")
            && s.contains("Get started")
            && s.contains("press Enter to close")
    });
    t.send(b"\r");
    t.wait_for("that it is gone", T, |s| !s.contains("ended at once"));
}

/// "No" to the installation is no error, and no second try.
#[test]
fn who_wants_no_cli_is_left_alone() {
    // Where the machine has none.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let without = std::env::split_paths(&path).filter(|d| !d.join("claude").exists());
    let path = std::env::join_paths(without).expect("PATH");
    let t = started(Env::with_vars("", vec![("PATH", path.into())]));
    let mut c = t.client(&["agent", "external", "claude"]);
    c.wait_for("the question", T, |s| s.contains("Install it now"));
    c.send(b"n\r");
    assert!(c.wait_exit(T).success());
    assert!(!c.raw_output().contains("cannot start"));
}

fn planned(hub: &Hub, repo: &str) -> Arc<Plan> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let hw = termos_hw::accel::Accelerators {
        memory_total: 64 << 30,
        memory_available: 64 << 30,
        ..Default::default()
    };
    let r = ModelRef::parse(repo, None).expect("a name");
    let plan = catalog::plan(
        hub,
        &r,
        &hw,
        false,
        termos_core::config::models::Context::Auto,
    );
    Arc::new(rt.block_on(plan).expect("a plan"))
}

#[track_caller]
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let since = Instant::now();
    while !ok() {
        assert!(since.elapsed() < T, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// It belongs to nobody's window, can be stopped, and goes on from where it
/// was.
#[test]
fn a_download_is_stopped_and_goes_on() {
    let srv = hub::MockHub::start();
    let file = model_file(3_000_000);
    srv.add("org/coder-GGUF", "coder-Q4_K_M.gguf", &file);
    let hub = Hub::at(&srv.base, None).expect("hub");
    let plan = planned(&hub, "org/coder-GGUF");
    srv.add("org/other-GGUF", "other-Q4_K_M.gguf", &model_file(10));
    let other = planned(&hub, "org/other-GGUF");
    srv.state.lock().expect("hub").slow = Some(Duration::from_millis(20));
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let all = Downloads::default();
    let woken = Arc::new(Mutex::new(0));
    let w = Arc::clone(&woken);
    let watch = all.watch(termos_core::app::AppWaker::new(move || {
        *w.lock().expect("woken") += 1;
    }));
    let ended = Arc::new(Mutex::new(Vec::new()));
    let start = |plan: &Arc<Plan>| {
        let e = Arc::clone(&ended);
        let told = move |d: &termos_center::downloads::Download| {
            e.lock().expect("ended").push(d.state.clone());
        };
        all.start(hub.clone(), cache.clone(), Arc::clone(plan), told)
    };
    start(&plan).expect("started");
    // One at a time. Who asks for the same again gets that one.
    let e = start(&other).expect_err("busy");
    assert!(
        e.contains("org/coder-GGUF is still being downloaded"),
        "{e}"
    );
    start(&plan).expect("it runs already");
    // The window closes; the download does not care.
    until("it moves", || all.now().is_some_and(|d| d.done > 0));
    assert!(*woken.lock().expect("woken") > 0);
    drop(watch);
    let heard = *woken.lock().expect("woken");
    all.stop();
    until("it stops", || {
        all.now().is_some_and(|d| d.state == State::Stopped)
    });
    assert_eq!(
        *woken.lock().expect("woken"),
        heard,
        "nobody listens any more"
    );
    let part = std::fs::read_dir(cache.repo_dir("org/coder-GGUF").join("blobs"))
        .expect("blobs")
        .flatten()
        .map(|e| e.metadata().expect("meta").len())
        .sum::<u64>();
    assert!(part > 0 && part < file.len() as u64, "{part}");
    assert!(
        ended.lock().expect("ended").is_empty(),
        "who stops it knows"
    );
    // From there.
    srv.state.lock().expect("hub").slow = None;
    start(&plan).expect("again");
    until("it ends", || {
        all.now().is_some_and(|d| d.state == State::Done)
    });
    until("it is said", || !ended.lock().expect("ended").is_empty());
    let resumed = srv.state.lock().expect("hub").log.iter().any(|(p, range)| {
        p.contains("/resolve/")
            && range
                .as_deref()
                .is_some_and(|r| r.ends_with('-') && r != "bytes=0-")
    });
    assert!(resumed, "it began anew");
    let there = catalog::scan(&cache, &Default::default());
    assert_eq!(there.len(), 1);
    let path = there[0].gguf_path().expect("a file");
    assert_eq!(std::fs::read(path).expect("read"), file);
}

/// A connection that breaks is not the end of a large download.
#[test]
fn a_download_survives_a_broken_connection() {
    let srv = hub::MockHub::start();
    let file = model_file(500_000);
    srv.add("org/coder-GGUF", "coder-Q4_K_M.gguf", &file);
    let hub = Hub::at(&srv.base, None).expect("hub");
    let plan = planned(&hub, "org/coder-GGUF");
    let cut = ("coder-Q4_K_M.gguf".to_owned(), 200_000);
    srv.state.lock().expect("hub").cut_after.extend([cut]);
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path().to_owned());
    let all = Downloads::default();
    all.start(hub, cache, plan, |_| {}).expect("started");
    until("it ends", || {
        all.now().is_some_and(|d| d.state != State::Running)
    });
    let d = all.now().expect("one");
    assert_eq!(d.state, State::Done);
    assert_eq!(d.done, d.total);
}
