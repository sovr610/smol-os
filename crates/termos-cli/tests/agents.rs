// SPDX-License-Identifier: GPL-3.0-or-later
//! Agents through the real binary: the sandbox's confinement, audit
//! verification, and a whole agent session on the desktop that must leave
//! its key nowhere (D-017's canary test).

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Env, Termos};
use secrecy::SecretString;
use termos_ai::secrets::{Backend, SecretStore};

const T: Duration = Duration::from_secs(30);

/// A scripted OpenAI-compatible provider: `answer` gets each request's
/// JSON body and returns the event-stream pieces to send. Every body is
/// kept.
fn mock_provider(
    answer: fn(&serde_json::Value) -> Vec<String>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&bodies);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || serve(stream, answer, &kept));
        }
    });
    (base, bodies)
}

fn serve(
    mut s: TcpStream,
    answer: fn(&serde_json::Value) -> Vec<String>,
    kept: &Mutex<Vec<String>>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        let Ok(n) = s.read(&mut chunk) else { return };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let Ok(n) = s.read(&mut chunk) else { return };
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&body).into_owned();
    if head.starts_with("get") {
        let json = r#"{"data":[{"id":"fixture-model","created":1}]}"#;
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json}",
            json.len()
        );
        return;
    }
    kept.lock().expect("lock").push(body.clone());
    let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let _ = write!(
        s,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
    );
    for piece in answer(&req) {
        let _ = s.write_all(piece.as_bytes());
        let _ = s.flush();
    }
}

fn chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
    let v = serde_json::json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    format!("data: {v}\n\n")
}

/// The model asks for the environment, then says it is done.
fn env_then_done(req: &serde_json::Value) -> Vec<String> {
    let results = req["messages"]
        .as_array()
        .map_or(0, |m| m.iter().filter(|x| x["role"] == "tool").count());
    if results == 0 {
        let command = if cfg!(windows) { "set" } else { "env" };
        vec![
            chunk(
                serde_json::json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                    "function": {"name": "run_command", "arguments": serde_json::json!({"command": command}).to_string()}}]}),
                Some("tool_calls"),
            ),
            "data: [DONE]\n\n".into(),
        ]
    } else {
        vec![
            chunk(
                serde_json::json!({"content": "All done here."}),
                Some("stop"),
            ),
            "data: [DONE]\n\n".into(),
        ]
    }
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            files_under(&p, out);
        } else {
            out.push(p);
        }
    }
}

#[test]
fn an_agent_session_leaves_no_key_behind() {
    const CANARY: &str = "sk-canary-e2e-0123456789abcdef";
    let (base, bodies) = mock_provider(env_then_done);
    let config = format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\nkey = \"keyring:lab\"\n\
         [agents.profiles.default]\nmodel = \"fixture-model\"\n[secrets]\nstore = \"file\"\n"
    );
    // The key is in the secrets file, and also in the environment the
    // server starts with, where a command could print it.
    let env = Env::with_vars(&config, vec![("LAB_API_KEY", PathBuf::from(CANARY))]);
    let paths = env.paths();
    let store = SecretStore::with_backend(
        Backend::File,
        termos_ai::secrets::file_path(&paths.data_dir),
    )
    .with_work_factor(4);
    store
        .create(SecretString::from("pass phrase".to_owned()))
        .expect("create");
    store
        .set("lab", SecretString::from(CANARY.to_owned()))
        .expect("set");

    let t = Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    t.send(b"\x02a");
    t.wait_for("the passphrase prompt", T, |s| s.contains("passphrase ›"));
    t.send(b"pass phrase\r");
    t.wait_for("the agent", T, |s| s.contains("Enter sends"));
    t.send(b"show me the environment\r");
    t.wait_for("the command to ask", T, |s| s.contains("Allow?"));
    // From another workspace, prefix `j` finds it (D-132).
    t.send(b"\x02c");
    t.wait_for("another workspace", T, |s| !s.contains("Allow?"));
    t.send(b"\x02j");
    t.wait_for("the agent that waits", T, |s| s.contains("Allow?"));
    // A key right after it came forward could be meant for something else.
    std::thread::sleep(termos_core::agents::Calm::TIME);
    t.send(b"y");
    // On Windows the first command opens the toolchains on PATH to the
    // sandbox, file by file: about a minute for Rust's on a slow computer.
    let first = if cfg!(windows) { 6 * T } else { T };
    t.wait_for("the answer", first, |s| s.contains("All done here."));

    // The audit log verifies, through the CLI.
    let out = env.run(&["audit", "verify"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("ok (2 entries)"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    // Stop the server so it writes its snapshots and closes its logs.
    let out = env.run(&["kill-server"]);
    assert!(out.status.success());
    drop(t);

    // The model never saw the key: the command's environment had none.
    let sent = bodies.lock().expect("lock").clone();
    assert_eq!(sent.len(), 2, "two turns");
    assert!(
        sent[1].to_uppercase().contains("PATH="),
        "the environment was listed: {}",
        sent[1]
    );
    for b in &sent {
        assert!(!b.contains(CANARY), "a request carried the key");
    }
    // Nothing TermOS wrote holds it: logs, audit, conversations,
    // snapshots, config, runtime files.
    let mut files = Vec::new();
    for dir in [
        &paths.state_dir,
        &paths.config_dir,
        &paths.runtime_dir,
        &paths.data_dir,
    ] {
        files_under(dir, &mut files);
    }
    let secrets = termos_ai::secrets::file_path(&paths.data_dir);
    for want in ["log", "audit", "agents", "sessions"] {
        assert!(
            files
                .iter()
                .any(|f| f.components().any(|c| c.as_os_str() == want)),
            "no {want} files were written: {files:?}"
        );
    }
    for f in files.iter().filter(|f| **f != secrets) {
        let bytes = std::fs::read(f).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(CANARY),
            "{} holds the key",
            f.display()
        );
    }
}

/// The server has the secrets file open when another process stores a key: the
/// next window has it, and what the server knew does not go over it.
#[test]
fn a_key_stored_while_the_server_runs_is_there() {
    let (base, bodies) = mock_provider(|_| {
        vec![
            chunk(serde_json::json!({"content": "Ready."}), Some("stop")),
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":34}}\n\n"
                .into(),
            "data: [DONE]\n\n".into(),
        ]
    });
    let provider = |name: &str| {
        format!(
            "[agents.providers.{name}]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\n\
             key = \"keyring:{name}\"\ncontext = 8192\n\
             [agents.profiles.{name}]\nprovider = \"{name}\"\nmodel = \"fixture-model\"\n"
        )
    };
    let env = Env::new(&format!(
        "[secrets]\nstore = \"file\"\n{}{}",
        provider("early"),
        provider("late")
    ));
    let file = termos_ai::secrets::file_path(&env.paths().data_dir);
    let here = SecretStore::with_backend(Backend::File, file).with_work_factor(4);
    let secret = |s: &str| SecretString::from(s.to_owned());
    here.create(secret("pass phrase")).expect("create");
    here.set("early", secret("sk-fixture-early")).expect("set");

    let t = Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    let open = |profile: &str| {
        let arg = serde_json::json!({"arg": profile}).to_string();
        let out = env.run(&["msg", "agent.open", &arg]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    open("early");
    t.wait_for("the passphrase prompt", T, |s| s.contains("passphrase ›"));
    t.send(b"pass phrase\r");
    t.wait_for("the agent", T, |s| s.contains("early fixture-model"));

    here.set("late", secret("sk-fixture-late")).expect("set");
    open("late");
    t.wait_for("the other agent", T, |s| s.contains("late fixture-model"));
    t.send(b"ready?\r");
    // And how full its model is.
    t.wait_for("the answer", T, |s| {
        s.contains("Ready.") && s.contains("1.2k / 8.2k")
    });
    assert_eq!(bodies.lock().expect("lock").len(), 1);
}

/// The model reads the question's file, then answers with what it read.
fn read_then_answer(req: &serde_json::Value) -> Vec<String> {
    let results: Vec<String> = req["messages"]
        .as_array()
        .map(|m| {
            m.iter()
                .filter(|x| x["role"] == "tool")
                .filter_map(|x| x["content"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if results.is_empty() {
        vec![
            chunk(
                serde_json::json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                    "function": {"name": "read_file", "arguments": "{\"path\":\"notes.txt\"}"}}]}),
                Some("tool_calls"),
            ),
            "data: [DONE]\n\n".into(),
        ]
    } else {
        let said = if results[0].contains("the build needs zig") {
            "It says the build needs zig."
        } else {
            "I could not read it."
        };
        vec![
            chunk(serde_json::json!({"content": said}), Some("stop")),
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":40,\"completion_tokens\":7}}\n\n"
                .into(),
            "data: [DONE]\n\n".into(),
        ]
    }
}

/// The same by OpenAI's Responses API.
fn read_then_answer_by_responses(req: &serde_json::Value) -> Vec<String> {
    use serde_json::json;
    let items = req["input"].as_array().cloned().unwrap_or_default();
    let read = items.iter().find(|i| i["type"] == "function_call_output");
    let thought =
        json!({"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "sealed"});
    let output = match read {
        None => vec![
            thought,
            json!({"type": "function_call", "id": "fc", "call_id": "c1", "name": "read_file",
                "arguments": "{\"path\":\"notes.txt\"}", "status": "completed"}),
        ],
        // Its own items, unchanged, before the result.
        Some(o) if items.contains(&thought) && o.to_string().contains("needs zig") => {
            let text = json!({"type": "output_text", "text": "It says the build needs zig.", "annotations": []});
            vec![
                json!({"type": "message", "id": "m", "role": "assistant", "status": "completed", "content": [text]}),
            ]
        }
        Some(_) => Vec::new(),
    };
    let event = |v: serde_json::Value| format!("data: {v}\n\n");
    let done = |(at, item)| {
        event(json!({"type": "response.output_item.done", "output_index": at, "item": item}))
    };
    let mut all: Vec<String> = output.iter().enumerate().map(done).collect();
    let usage = json!({"input_tokens": 40, "output_tokens": 7});
    all.push(event(
        json!({"type": "response.completed", "response": {"output": output, "usage": usage}}),
    ));
    all
}

#[test]
fn an_openai_provider_can_use_the_responses_api() {
    let (base, bodies) = mock_provider(read_then_answer_by_responses);
    let config = |api: &str| {
        format!(
            "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\n\
             api = \"{api}\"\n"
        )
    };
    let env = Env::new(&config("responses"));
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("notes.txt"), "the build needs zig\n").expect("notes");

    let out = env.run(&["agent", "models", "lab"]);
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(listed.contains("fixture-model"), "{listed}");
    let ask = [
        "agent",
        "ask",
        "--model",
        "fixture-model",
        "--json",
        "What do the notes say?",
    ];
    let out = env.run_in(&project, &ask);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(v["answer"], "It says the build needs zig.");
    assert_eq!(v["tokens"]["output"], 14);
    assert_eq!(bodies.lock().expect("lock").len(), 2);

    // A name that is none of the two says which there are.
    let env = Env::new(&config("completions"));
    let out = env.run(&["config", "check"]);
    let said = [out.stdout, out.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("`chat`") && said.contains("`responses`"),
        "{said}"
    );
}

#[test]
fn agent_ask_answers_on_stdout() {
    let (base, bodies) = mock_provider(read_then_answer);
    let config = format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\n\
         [agents.profiles.quick]\nmodel = \"fixture-model\"\n"
    );
    let env = Env::new(&config);
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("notes.txt"), "the build needs zig\n").expect("notes");

    let out = env.run_in(
        &project,
        &[
            "agent",
            "ask",
            "--profile",
            "quick",
            "What",
            "do",
            "the",
            "notes",
            "say?",
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout.trim(), "It says the build needs zig.");
    let sent = bodies.lock().expect("lock").clone();
    assert!(sent[0].contains("What do the notes say?"), "{}", sent[0]);

    // The question from standard input, and JSON out.
    let mut cmd = env.command_in(
        &project,
        &[
            "agent",
            "ask",
            "--profile",
            "quick",
            "--json",
            "Notes:",
            "-",
        ],
    );
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"what do they say?")
        .expect("write");
    let out = child.wait_with_output().expect("wait");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(v["answer"], "It says the build needs zig.");
    assert_eq!(v["model"], "fixture-model");
    assert_eq!(v["tokens"]["output"], 7);
    assert!(v["cut_off"].is_null());
    let session = v["session"].as_str().expect("session").to_owned();
    let sent = bodies.lock().expect("lock").clone();
    assert!(
        sent.iter().any(|b| b.contains("Notes: what do they say?")),
        "{sent:?}"
    );

    // Saved, so `agent history` lists it; and the profiles.
    let out = env.run(&["agent", "history"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains(&session));
    let out = env.run(&["agent", "profiles"]);
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(
        listed.contains("quick") && listed.contains("fixture-model"),
        "{listed}"
    );

    // A profile with no model says what to pass.
    let out = env.run_in(&project, &["agent", "ask", "hello"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("--model") && err.contains("fixture-model"),
        "{err}"
    );
}

/// A part of an answer is printed, and is no success.
#[test]
fn agent_ask_says_that_an_answer_is_cut_off() {
    let (base, _) = mock_provider(|_| {
        vec![
            chunk(
                serde_json::json!({"content": "The build needs"}),
                Some("length"),
            ),
            "data: [DONE]\n\n".into(),
        ]
    });
    let env = Env::new(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\n\
         [agents.profiles.default]\nmodel = \"fixture-model\"\n"
    ));
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let out = env.run_in(&project, &["agent", "ask", "What does it need?"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "The build needs"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("termos: The answer is cut off: "), "{err}");

    let out = env.run_in(&project, &["agent", "ask", "--json", "What does it need?"]);
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(v["answer"], "The build needs");
    assert!(v["cut_off"].as_str().is_some_and(|w| w.contains("cut off")));
}

#[test]
fn audit_verify_finds_tampering() {
    let env = Env::new("");
    let dir = termos_ai::audit::dir(&env.paths().state_dir);
    let mut log = termos_ai::audit::AuditLog::open(&dir, "20261102-000000-abcdef").expect("open");
    for n in 0..3 {
        log.append(termos_ai::audit::Event::Note {
            text: format!("note {n}"),
        })
        .expect("append");
    }
    let path = log.path().to_owned();
    drop(log);
    let out = env.run(&["audit", "verify", "20261102-000000-abcdef"]);
    assert!(out.status.success());
    let text = std::fs::read_to_string(&path)
        .expect("read")
        .replacen("note 1", "note X", 1);
    std::fs::write(&path, text).expect("write");
    let out = env.run(&["audit", "verify"]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("TAMPERED: line 3: the chain is broken"),
        "{stdout}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_sandbox_confines_writes_and_the_network() {
    let env = Env::new("");
    let status = env.run(&["sandbox", "status"]);
    let line = String::from_utf8_lossy(&status.stdout).trim().to_owned();
    if line.starts_with("no sandbox") {
        // CI sets this where bubblewrap is installed, so a broken sandbox
        // cannot pass as an absent one.
        assert!(
            std::env::var("TERMOS_REQUIRE_SANDBOX").is_err(),
            "the sandbox is required here but: {line}"
        );
        eprintln!("SKIPPED: {line}");
        return;
    }
    let ws = env.path().join("ws");
    std::fs::create_dir_all(&ws).expect("ws");
    let sh = |script: &str| env.run_in(&ws, &["sandbox", "run", "--", "sh", "-c", script]);

    let out = sh("echo hi > inside.txt");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("inside.txt")).expect("inside"),
        "hi\n"
    );

    for outside in [
        env.path().join("outside.txt"),
        env.path().join("data").join("outside.txt"),
    ] {
        let _ = sh(&format!(
            "mkdir -p {0} 2>/dev/null; echo x > {1}",
            outside.parent().expect("dir").display(),
            outside.display()
        ));
        assert!(
            !outside.exists(),
            "{} was written from the sandbox ({line})",
            outside.display()
        );
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let termos = env!("CARGO_BIN_EXE_termos");
    let out = env.run_in(
        &ws,
        &["sandbox", "run", "--", termos, "debug", "connect", &addr],
    );
    assert!(
        !out.status.success(),
        "reached the network without --net: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let out = env.run_in(
        &ws,
        &[
            "sandbox", "run", "--net", "--", termos, "debug", "connect", &addr,
        ],
    );
    assert!(
        out.status.success(),
        "--net did not open the network: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A command in the sandbox cannot make the repository run programs for
/// the git that TermOS and the user run outside it (D-131).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_sandbox_keeps_the_repository_read_only() {
    let env = Env::new("");
    let status = env.run(&["sandbox", "status"]);
    let line = String::from_utf8_lossy(&status.stdout).trim().to_owned();
    let whole = ["sandbox: bubblewrap", "sandbox: Seatbelt"];
    if !whole.iter().any(|s| line.starts_with(s)) {
        assert!(
            std::env::var("TERMOS_REQUIRE_SANDBOX").is_err(),
            "the sandbox is required here but: {line}"
        );
        eprintln!("SKIPPED: {line}");
        return;
    }
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Fixture", "-c", "user.email=f@example.com"])
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
    };
    let main = env.path().join("main");
    std::fs::create_dir_all(&main).expect("mkdir");
    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let wt = env.path().join("wt");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "x",
            wt.to_str().expect("utf-8"),
        ],
    );
    for (ws, attacks) in [
        (
            &main,
            [
                "git config core.fsmonitor ./evil",
                "echo x > .git/hooks/post-commit",
                "mv .git old",
                "rm -rf .git",
            ],
        ),
        (
            &wt,
            [
                "echo 'gitdir: /tmp/evil' > .git",
                "rm -f .git",
                "mv .git old",
                "git config core.fsmonitor ./evil",
            ],
        ),
    ] {
        for a in attacks {
            let out = env.run_in(ws, &["sandbox", "run", "--", "sh", "-c", a]);
            assert!(!out.status.success(), "{a} worked in {}", ws.display());
        }
        // Reading works, and so does everything else in the folder.
        let out = env.run_in(
            ws,
            &[
                "sandbox",
                "run",
                "--",
                "sh",
                "-c",
                "echo hi > f && git status --porcelain",
            ],
        );
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("?? f"),
            "{out:?}"
        );
        // With `--git`, the command may commit, from a worktree too.
        let out = env.run_in(
            ws,
            &[
                "sandbox",
                "run",
                "--git",
                "--",
                "sh",
                "-c",
                "git add f && git -c user.name=F -c user.email=f@example.com commit -qm f",
            ],
        );
        assert!(out.status.success(), "{out:?}");
    }
    let config = std::fs::read_to_string(main.join(".git/config")).expect("config");
    assert!(!config.contains("fsmonitor"), "{config}");
}

/// Windows: the AppContainer (D-108). Writes reach the workspace only,
/// the rest of the user's files cannot be read, the network is closed
/// without `--net`, and `termos sandbox reset` takes the grants back.
#[cfg(windows)]
#[test]
fn the_appcontainer_confines_writes_reads_and_the_network() {
    let env = Env::new("");
    let status = env.run(&["sandbox", "status"]);
    let line = String::from_utf8_lossy(&status.stdout).trim().to_owned();
    if line != "sandbox: AppContainer" {
        // CI sets this, so a broken sandbox cannot pass as an absent one.
        assert!(
            std::env::var("TERMOS_REQUIRE_SANDBOX").is_err(),
            "the sandbox is required here but: {line}"
        );
        eprintln!("SKIPPED: {line}");
        return;
    }
    let ws = env.path().join("ws");
    std::fs::create_dir_all(&ws).expect("ws");
    // By its long name: `cmd` cannot look up `RUNNER~1` in the container,
    // and `del` and `ren` would fail whatever they may do.
    let long = ws.canonicalize().expect("canonical");
    let ws = std::path::PathBuf::from(
        long.to_string_lossy()
            .strip_prefix(r"\\?\")
            .expect("a drive")
            .to_owned(),
    );
    // Only the system on PATH: no toolchain folders to grant.
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let path = format!(r"{root}\System32;{root}");
    let run = |args: &[&str]| {
        let mut all = vec!["sandbox", "run"];
        all.extend_from_slice(args);
        env.command_in(&ws, &all)
            .env("PATH", &path)
            .output()
            .expect("run termos")
    };

    let out = run(&["--", "cmd", "/c", "echo hi> inside.txt"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("inside.txt"))
            .expect("inside")
            .trim(),
        "hi"
    );

    let outside = env.path().join("outside.txt");
    let _ = run(&["--", "cmd", "/c", &format!("echo x> {}", outside.display())]);
    assert!(!outside.exists(), "written from the sandbox");

    // The repository's settings stay as they are (D-131); `--git` lets one
    // command change them, and the next cannot.
    let git = ws.join(".git");
    std::fs::create_dir_all(git.join("hooks")).expect("mkdir");
    std::fs::write(git.join("config"), "[core]\r\n").expect("write");
    let powershell = format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe");
    let attack = |flags: &[&str], line: &str| {
        let mut all = flags.to_vec();
        // `@` is the workspace.
        let line = &line.replace('@', &ws.display().to_string());
        match line.strip_prefix("ps ") {
            Some(script) => {
                all.extend_from_slice(&["--", &powershell, "-NoProfile", "-Command", script]);
            }
            None => all.extend_from_slice(&["--", "cmd", "/c", line]),
        }
        run(&all)
    };
    // .NET deletes and moves with nothing looked up before.
    for line in [
        "echo x>> .git\\config",
        "echo x> .git\\hooks\\post-commit",
        "del .git\\config",
        "ren .git old",
        "move .git old",
        "ps [IO.File]::Delete('@\\.git\\config')",
        "ps [IO.Directory]::Move('@\\.git', '@\\old')",
    ] {
        let out = attack(&[], line);
        assert_eq!(
            std::fs::read_to_string(git.join("config")).expect("config"),
            "[core]\r\n",
            "{line}: {out:?}"
        );
        assert!(!git.join("hooks").join("post-commit").exists(), "{line}");
    }
    let out = attack(&[], "type .git\\config");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("[core]"),
        "{out:?}"
    );
    let out = attack(&["--git"], "echo ok> .git\\once");
    assert!(out.status.success() && git.join("once").exists(), "{out:?}");
    let out = attack(&[], "echo x> .git\\twice");
    assert!(!git.join("twice").exists(), "protected again: {out:?}");
    // It still runs, and may delete everything else. (Not with `cmd`'s
    // `del`, which looks at the folders above first: refused whatever the
    // rights on the file and its folder.)
    let mut left = Vec::new();
    for (file, line) in [
        (
            "one.txt",
            "ps [IO.File]::WriteAllText('@\\one.txt', 'x'); [IO.File]::Delete('@\\one.txt')",
        ),
        ("sub", "mkdir sub && rmdir sub"),
        ("inside.txt", "ps [IO.File]::Delete('@\\inside.txt')"),
    ] {
        let out = attack(&[], line);
        if ws.join(file).exists() || !out.status.success() {
            left.push(format!("{file}: {out:?}"));
        }
    }
    let acl = |p: &std::path::Path| {
        let out = std::process::Command::new("icacls").arg(p).output();
        out.map_or_else(
            |e| e.to_string(),
            |o| String::from_utf8_lossy(&o.stdout).into_owned(),
        )
    };
    assert!(
        left.is_empty(),
        "left: {left:#?}\n{}{}{}",
        acl(&ws),
        acl(&ws.join("inside.txt")),
        acl(&git)
    );

    let secret = env.path().join("secret.txt");
    std::fs::write(&secret, "s3cret").expect("write");
    let out = run(&["--", "cmd", "/c", &format!("type {}", secret.display())]);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("s3cret"),
        "read from the sandbox"
    );

    // No network without --net (AppContainers never reach a server outside on
    // loopback, so a public address tells).
    let termos = env!("CARGO_BIN_EXE_termos");
    let out = run(&["--", termos, "debug", "connect", "1.1.1.1:443"]);
    assert!(
        !out.status.success(),
        "reached the network without --net: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let out = run(&["--net", "--", termos, "debug", "connect", "1.1.1.1:443"]);
    assert!(
        out.status.success(),
        "--net did not open the network: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let out = env.run(&["sandbox", "reset"]);
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("took back"), "{said}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn plugins_run_in_the_sandbox() {
    let env = Env::new("[plugins]\nenabled = [\"hello\", \"probe\"]\n");
    let status = env.run(&["sandbox", "status"]);
    let line = String::from_utf8_lossy(&status.stdout).trim().to_owned();
    if line.starts_with("no sandbox") {
        assert!(
            std::env::var("TERMOS_REQUIRE_SANDBOX").is_err(),
            "the sandbox is required here but: {line}"
        );
        eprintln!("SKIPPED: {line}");
        return;
    }
    let plugins = env.paths().plugins_dir();
    let write = |name: &str, exec: &[&str], permissions: &str| {
        let d = plugins.join(name);
        std::fs::create_dir_all(&d).expect("mkdir");
        let exec: Vec<String> = exec.iter().map(|a| format!("{a:?}")).collect();
        std::fs::write(
            d.join("plugin.toml"),
            format!(
                "name = \"{name}\"\nexec = [{}]\n[permissions]\n{permissions}\n",
                exec.join(", ")
            ),
        )
        .expect("manifest");
    };
    // A real plugin: it must still reach the session socket.
    let hello = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../termos-shell/tests/fixtures/hello_plugin.py");
    write(
        "hello",
        &["python3", &hello.display().to_string()],
        "windows = true\nstatus = true\ncommands = true\nnotify = true",
    );
    // A probe: what can it write?
    let escaped = env.path().join("escaped.txt");
    let script = format!(
        "echo mine > \"$TERMOS_PLUGIN_DATA/result\"; echo x > {}; echo y > ./escaped.txt; echo done >> \"$TERMOS_PLUGIN_DATA/result\"; exec sleep 600",
        escaped.display()
    );
    write("probe", &["/bin/sh", "-c", &script], "");

    assert!(env.run(&["new", "-d"]).status.success());
    let result = env.paths().state_dir.join("plugins/probe/result");
    let deadline = std::time::Instant::now() + T;
    while !std::fs::read_to_string(&result).is_ok_and(|r| r.contains("done")) {
        assert!(
            std::time::Instant::now() < deadline,
            "the probe plugin never wrote its result"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!escaped.exists(), "a plugin wrote outside its folder");
    assert!(
        !plugins.join("probe/escaped.txt").exists(),
        "a plugin wrote into its own (read-only) directory"
    );
    let deadline = std::time::Instant::now() + T;
    loop {
        let out = env.run(&["msg", "plugin.list"]);
        let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        let connected = list
            .as_array()
            .and_then(|l| l.iter().find(|p| p["name"] == "hello"))
            .is_some_and(|p| p["connected"] == true);
        if connected {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the sandboxed plugin never connected: {list}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(env.run(&["kill-server"]).status.success());
}

/// `termos agent ask` cannot ask: it says what it leaves out, until the user
/// has answered `termos trust`.
#[test]
fn a_projects_rules_are_used_after_a_yes() {
    let (base, bodies) = mock_provider(|_| {
        vec![
            chunk(serde_json::json!({"content": "Done."}), Some("stop")),
            "data: [DONE]\n\n".into(),
        ]
    });
    let env = Env::new(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\n\
         [agents.profiles.default]\nmodel = \"fixture-model\"\n"
    ));
    let project = env.path().join("project");
    std::fs::create_dir_all(project.join("web")).expect("project");
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&project)
        .status();
    assert!(git.is_ok_and(|s| s.success()));
    let write = |name: &str, text: &str| {
        let file = env.path().join(name);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write");
    };
    write("project/AGENTS.md", "Use tabs.");
    write(
        ".agents/skills/ship/SKILL.md",
        "---\nname: ship\ndescription: Ships it.\n---\n",
    );
    // From a folder in it. What it said on stderr, and what it sent.
    let ask = || {
        let out = env
            .command_in(&project.join("web"), &["agent", "ask", "Why?"])
            // The home folder on Windows.
            .env("USERPROFILE", env.path())
            .output()
            .expect("spawn termos");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Done.");
        let sent = bodies.lock().expect("lock").pop().expect("a request");
        // The user's own skills need no answer.
        assert!(sent.contains("- ship: Ships it."), "{sent}");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (said, sent.contains("Use tabs."))
    };
    const NOT: &str = "termos: without the project's rules for agents: AGENTS.md (9 B): you ";
    let not = |why: &str| (format!("{NOT}{why}\n"), false);
    assert_eq!(ask(), not("have not been asked (`termos trust` asks)"));

    let p = project.display().to_string();
    let answer = |key: &str| {
        // Wide enough for the project's path and what is said of it.
        let mut t = Termos::spawn_sized(Arc::clone(&env), &["trust", &p], (200, 24));
        let shown = t.wait_output(T, "Use them? [y/N]");
        assert!(shown.contains("brings no commands of its own"), "{shown}");
        assert!(
            shown.contains("rules for agents: AGENTS.md (9 B)."),
            "{shown}"
        );
        t.send(key.as_bytes());
        assert!(t.wait_exit(T).success());
    };
    answer("y\r");
    assert_eq!(ask(), (String::new(), true));
    let run = |args: &[&str]| {
        let out = env.run(args);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(run(&["trust", &p]).contains("TermOS's agent works by them"));
    assert!(run(&["trust", "--list"]).contains("(rules for agents: yes)"));
    run(&["trust", "--no", &p]);
    let said_no = not("said no (`termos trust --forget` makes TermOS ask again)");
    assert_eq!(ask(), said_no);
    run(&["trust", "--forget", &p]);
    answer("n\r");
    assert_eq!(ask(), said_no);
    run(&["trust", "--yes", &p]);
    assert_eq!(ask(), (String::new(), true));
}

/// The harness asks after its first question, when some agent there is told of
/// them.
#[test]
fn the_harness_settles_a_projects_rules() {
    let env = Env::new("[harness]\ntask-minutes = 1\n");
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&project)
        .status();
    assert!(git.is_ok_and(|s| s.success()));
    std::fs::write(project.join("AGENTS.md"), "Use tabs.").expect("write");
    let plan = env.path().join("plan.json");
    std::fs::write(&plan, "{").expect("write");
    let (p, plan) = (project.display().to_string(), plan.display().to_string());
    let run = |more: &[&str]| {
        let args = ["harness", "run", "--project", &p, "--plan", &plan];
        let out = env.run(&[&args, more].concat());
        assert!(!out.status.success(), "no plan");
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };
    let config = env.paths().config_file();
    let before = std::fs::read_to_string(&config).expect("config");
    let said = run(&[]);
    assert!(!said.contains("rules for agents"), "nobody is told: {said}");
    let api = "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"http://127.0.0.1:9/v1\"\n\
               [harness.backends.lab]\nmodels = { fast = \"fixture\" }\n";
    std::fs::write(&config, format!("{before}{api}")).expect("config");
    let said = run(&[]);
    assert!(
        said.contains("rules for agents: AGENTS.md (9 B)."),
        "{said}"
    );
    assert!(said.contains("not answered yet"), "{said}");
    let said = run(&["--trust"]);
    assert!(
        said.contains("agents work by the project's rules for agents"),
        "{said}"
    );
    assert!(!run(&[]).contains("rules for agents"), "once");
    // It is in place of an answer, and does not take one back.
    assert!(env.run(&["trust", "--no", &p]).status.success());
    run(&["--trust"]);
    let list = env.run(&["trust", "--list"]);
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    assert!(list.contains("(rules for agents: no)"), "{list}");
}

/// In a window the question comes before the first message, and the answer is
/// there the next time.
#[test]
fn an_agent_window_asks_about_a_projects_rules() {
    let (base, bodies) = mock_provider(|_| {
        vec![
            chunk(
                serde_json::json!({"content": "All done here."}),
                Some("stop"),
            ),
            "data: [DONE]\n\n".into(),
        ]
    });
    let env = Env::new(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\n\
         [agents.profiles.default]\nmodel = \"fixture-model\"\n"
    ));
    let project = env.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&project)
        .status();
    assert!(git.is_ok_and(|s| s.success()));
    std::fs::write(project.join("AGENTS.md"), "Use tabs.").expect("write");
    let t = Termos::start_in(Arc::clone(&env));
    t.wait_ready();
    t.send(format!("cd {}\r", project.display()).as_bytes());
    std::thread::sleep(Duration::from_millis(500));
    t.send(b"\x02a");
    t.wait_for("the question", T, |s| {
        s.contains("rules for agents: AGENTS.md (9 B)") && s.contains("Use them?")
    });
    std::thread::sleep(termos_core::agents::Calm::TIME);
    t.send(b"y");
    t.wait_for("the agent", T, |s| s.contains("Enter sends"));
    t.send(b"go on\r");
    let screen = t.wait_for("the answer", T, |s| s.contains("All done here."));
    assert!(screen.contains("Rules: AGENTS.md ("), "{screen}");
    let sent = bodies.lock().expect("lock").clone();
    assert!(sent[0].contains("Use tabs."), "{}", sent[0]);
    let list = env.run(&["trust", "--list"]);
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    assert!(list.contains("(rules for agents: yes)"), "{list}");
}
