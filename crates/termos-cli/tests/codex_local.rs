// SPDX-License-Identifier: GPL-3.0-or-later
//! Codex CLI on a model on this computer (D-160), with the real `termos` and
//! its router. Codex and llama-server are stand-ins; the first asks as it is
//! told to, and writes down how it was started.

// The stand-ins are scripts run by their shebang.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Env, Termos};
use serde_json::Value;
use termos_models::cache::Cache;
use termos_models::gguf::{self, Value as G};

const T: Duration = Duration::from_mins(1);
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn fixture(name: &str) -> PathBuf {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    here.join(name).canonicalize().expect("the stand-in")
}

/// A chat model's file, with what its chat template can do.
fn chat_file(template: &str) -> Vec<u8> {
    let mut file = gguf::build(
        &[
            ("general.architecture", G::Str("llama".into())),
            ("llama.block_count", G::U64(2)),
            ("llama.context_length", G::U64(131_072)),
            ("llama.embedding_length", G::U64(64)),
            ("llama.attention.head_count", G::U64(4)),
            ("tokenizer.chat_template", G::Str(template.into())),
        ],
        0,
    );
    file.extend(std::iter::repeat_n(7u8, 1000));
    file
}

/// An environment with models and a Codex. Dropping it stops the router.
struct World {
    env: Arc<Env>,
    dir: tempfile::TempDir,
}

impl World {
    fn new(config: &str, models: &[&str]) -> Self {
        Self::below(&std::env::temp_dir(), |_| config.to_owned(), models)
    }

    /// Below `parent`; `config` of the folder where the stand-in writes.
    fn below(parent: &Path, config: impl FnOnce(&Path) -> String, models: &[&str]) -> Self {
        let dir = tempfile::tempdir_in(parent).expect("tempdir");
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).expect("mkdir");
        std::os::unix::fs::symlink(fixture("tests/fixtures/fake_codex.py"), bin.join("codex"))
            .expect("link");
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::iter::once(bin).chain(std::env::split_paths(&path));
        let vars = vec![
            ("PATH", std::env::join_paths(path).expect("PATH").into()),
            ("HF_HUB_CACHE", dir.path().join("hub")),
            ("FAKE_CODEX", dir.path().to_owned()),
            (
                "TERMOS_LLAMA_SERVER",
                fixture("../termos-models/tests/fixtures/fake_openai.py"),
            ),
        ];
        let world = Self {
            env: Env::below(parent, &config(dir.path()), vars),
            dir,
        };
        for m in models {
            world.model(m, "{{ tools }}{{ messages }}");
        }
        world
    }

    fn model(&self, repo: &str, template: &str) {
        let snapshot = Cache::new(self.dir.path().join("hub")).snapshot_dir(repo, COMMIT);
        std::fs::create_dir_all(&snapshot).expect("mkdir");
        std::fs::write(snapshot.join("m.gguf"), chat_file(template)).expect("write");
    }

    /// `termos agent external ARGS`: whether it went well, and what it said.
    fn external(&self, args: &[&str]) -> (bool, String) {
        let out = self.env.run(&[&["agent", "external"], args].concat());
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.success(), text(&out.stdout) + &text(&out.stderr))
    }

    /// How Codex was started, each time.
    fn calls(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default();
        let one = |l| serde_json::from_str(l).expect("JSON");
        text.lines().map(one).collect()
    }

    fn home(&self) -> PathBuf {
        self.env.paths().data_dir.join("accounts/codex-local/home")
    }

    /// Codex's own words on the command line, without TermOS's options.
    fn words(call: &Value) -> Vec<&str> {
        let mut args = call["args"].as_array().expect("arguments").iter();
        let mut out = Vec::new();
        while let Some(a) = args.next().and_then(Value::as_str) {
            if a == "-c" || a == "--model" {
                args.next();
            } else {
                out.push(a);
            }
        }
        out
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.env.run(&["models", "stop"]);
    }
}

#[test]
fn codex_opens_on_the_one_model() {
    // Not what fits the graphics card of whoever runs this.
    let w = World::new("[models]\ncontext = 32768", &["org/m"]);
    let (well, said) = w.external(&["codex", "--local", "exec", "say hello"]);
    assert!(well, "{said}");
    assert!(
        said.contains("termos: Codex on org/m, on this computer: 32K of context, no account."),
        "{said}"
    );
    assert!(said.contains("said: served org/m as org/m"), "{said}");
    let calls = w.calls();
    let [call] = calls.as_slice() else {
        panic!("{calls:?}");
    };
    assert_eq!(World::words(call), ["exec", "say hello"]);
    assert_eq!(call["settings"]["model"], "org/m");
    let model = &call["catalog"]["models"][0];
    assert_eq!(
        (&model["slug"], &model["context_window"]),
        (&"org/m".into(), &32_768.into())
    );
    let env = &call["env"];
    assert_eq!(env["CODEX_HOME"], w.home().display().to_string());
    assert_eq!(env["TERMOS_LOCAL_MODEL"], "org/m");
    for no_proxy in ["NO_PROXY", "no_proxy"] {
        let said = env[no_proxy].as_str().expect("one");
        assert!(said.split(',').any(|h| h == "127.0.0.1"), "{said}");
    }
    // TermOS's tools, those a small model needs, and its hooks.
    let settings = std::fs::read_to_string(w.home().join("config.toml")).expect("settings");
    assert!(
        settings.contains("[mcp_servers.termos]")
            && settings.contains("enabled_tools = [\"list_panes\""),
        "{settings}"
    );
    assert!(w.home().join("hooks.json").exists());

    // Its window, as the shared server would have another one's address.
    let daemon = World::new("[agents]\ncodex-daemon = true", &["org/m", "org/n"]);
    let (well, said) = daemon.external(&["--account", "local:org/n", "codex", "fix it"]);
    assert!(well && said.contains("said: served org/n"), "{said}");
    let call = daemon.calls().pop().expect("a call");
    assert_eq!(World::words(&call), ["--no-daemon", "fix it"]);
    assert_eq!(call["catalog"]["models"].as_array().map(Vec::len), Some(2));
}

/// Without a network its sandbox has none to this computer either: Codex would
/// ask a model that it cannot reach for ever.
#[test]
fn a_sandbox_without_a_network_is_said_before_it_starts() {
    let config = "[agents.external.codex]\nsandbox = true\nnetwork = false\n";
    let w = World::new(config, &["org/m"]);
    let (well, said) = w.external(&["codex", "--local", "exec", "hello"]);
    assert!(!well, "{said}");
    assert!(
        said.contains("has `network = false`. Write `network = \"ask\"` there"),
        "{said}"
    );
    assert!(w.calls().is_empty(), "{:?}", w.calls());
}

/// Behind the wall the model is the one server of this computer that it
/// reaches, without a word from the user.
#[cfg(target_os = "linux")]
#[test]
fn the_model_is_reached_from_a_window_that_asks() {
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_termos"))
        .args(["sandbox", "status"])
        .output();
    let status = String::from_utf8_lossy(&status.expect("termos").stdout).into_owned();
    if !status.contains("sandbox: bubblewrap") {
        let must = std::env::var_os("TERMOS_REQUIRE_SANDBOX").is_some();
        assert!(!must, "no sandbox here: {status}");
        return;
    }
    let config = |dir: &Path| {
        format!(
            "[agents.external.codex]\nsandbox = true\nnetwork = \"ask\"\nwrite-paths = [\"~/.codex\", {:?}]\n",
            dir.display().to_string()
        )
    };
    // The sandbox has a `/tmp` of its own.
    let w = World::below(Path::new("/var/tmp"), config, &["org/m"]);
    let (well, said) = w.external(&["codex", "--local", "exec", "say hello"]);
    assert!(
        well && said.contains("said: served org/m as org/m"),
        "{said}"
    );
}

/// `codex exec --json` is for programs: they read what Codex prints, all of it.
#[test]
fn what_codex_prints_is_all_there_is() {
    let w = World::new("", &["org/m"]);
    let args = ["agent", "external", "codex", "--local", "exec", "--json"];
    let out = w.env.run(&args);
    let printed = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(printed.starts_with("said: served org/m"), "{printed}");
    let told = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(told.contains("termos: Codex on org/m"), "{told}");
}

/// What the user has set for Codex elsewhere (another model, a profile that is
/// in their own folder) would not work here.
#[test]
fn the_arguments_of_their_preset_stay_out() {
    let preset = "[agents.external.codex]\ncommand = [\"codex\", \"-m\", \"theirs\", \
                  \"--profile\", \"work\"]";
    let w = World::new(preset, &["org/m"]);
    let (well, said) = w.external(&["codex", "--local", "exec"]);
    assert!(well && said.contains("said: served org/m"), "{said}");
    let call = w.calls().pop().expect("a call");
    assert_eq!(World::words(&call), ["exec"]);

    // Nor is one of its own Codex, whose settings TermOS does not know.
    let preset = "[agents.external.codex]\ncommand = [\"/opt/codex/codex\", \"--search\"]";
    let w = World::new(preset, &["org/m"]);
    for args in [
        &["codex", "--local", "hello"][..],
        &["--account", "local:org/m", "codex", "hello"],
    ] {
        let (well, said) = w.external(args);
        assert!(well && said.contains("said: served org/m"), "{said}");
        let call = w.calls().pop().expect("a call");
        assert_eq!(World::words(&call), ["--no-daemon", "hello"]);
    }
}

/// A file's name is part of a model's where there are several, and an old
/// repository has no owner's.
#[test]
fn a_model_can_have_any_name() {
    let w = World::new("", &["org/m", "plain"]);
    let dir = Cache::new(w.dir.path().join("hub")).snapshot_dir("org/m", COMMIT);
    for name in ["My \"best\" = one.gguf", "it's.gguf"] {
        std::fs::write(dir.join(name), chat_file("{{ tools }}{{ messages }}")).expect("write");
    }
    let (_, said) = w.external(&["codex", "--local"]);
    let lines: Vec<&str> = said.lines().filter(|l| l.contains("--local")).collect();
    assert_eq!(lines.len(), 4, "{said}");
    for (model, line) in [
        ("plain", "--local plain"),
        ("org/m:it's.gguf", "--local \"org/m:it's.gguf\""),
        ("org/m:My \"best\" = one.gguf", "one.gguf'"),
    ] {
        assert!(lines.iter().any(|l| l.ends_with(line)), "{said}");
        for args in [
            vec!["codex", "--local", model, "exec", "say hello"],
            vec![
                "--account",
                &format!("local:{model}"),
                "codex",
                "exec",
                "say hello",
            ],
        ] {
            let (well, said) = w.external(&args);
            assert!(
                well && said.contains(&format!("said: served {model} as")),
                "{said}"
            );
            let call = w.calls().pop().expect("a call");
            assert_eq!(World::words(&call), ["exec", "say hello"]);
            assert_eq!(call["settings"]["model"], model);
        }
    }
}

/// Codex takes `--model` once before its command and once after it.
#[test]
fn the_users_own_model_comes_first() {
    let w = World::new("", &["org/a", "org/b"]);
    for more in [
        &["-m", "org/b", "exec", "say hello"][..],
        &["exec", "--model", "org/b", "say hello"],
    ] {
        let mut args = vec!["codex", "--local", "org/a"];
        args.extend(more);
        let (well, said) = w.external(&args);
        assert!(well && said.contains("said: served org/b as"), "{said}");
    }
}

#[test]
fn the_key_is_not_on_the_command_line() {
    let w = World::new("", &["org/m"]);
    let mut cmd = w
        .env
        .command_in(w.env.path(), &["agent", "external", "codex", "--local"]);
    cmd.env("CODEX_API_KEY", "sk-fixture")
        .env("CODEX_ACCESS_TOKEN", "fixture")
        .env("TERMOS_ACCOUNT_CODEX", "work");
    let out = cmd.output().expect("termos");
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains("said: served org/m"), "{said}");
    let call = w.calls().pop().expect("a call");
    let env = call["env"].as_object().expect("the environment");
    let key = env["TERMOS_CODEX_LOCAL_KEY"].as_str().expect("a key");
    assert_eq!(key.len(), 32);
    assert!(!call["args"].to_string().contains(key) && !said.contains(key));
    // Nothing of an account, and not the router's own token, with which one
    // could stop it.
    for gone in [
        "CODEX_API_KEY",
        "CODEX_ACCESS_TOKEN",
        "TERMOS_ACCOUNT_CODEX",
    ] {
        assert!(!env.contains_key(gone), "{gone}");
    }
    let file = termos_core::models_endpoint::path(&w.env.paths());
    let router: Value =
        serde_json::from_str(&std::fs::read_to_string(file).expect("the router")).expect("JSON");
    let token = router["token"].as_str().expect("a token");
    assert!(!call.to_string().contains(token));
    // Nor anywhere on the disk.
    let mut files = BTreeMap::new();
    read_all(&w.home(), &mut files);
    assert!(files.len() >= 3, "{files:?}");
    assert!(files.values().all(|text| !text.contains(key)), "{files:?}");
}

/// What the user writes, and their code, stay on this computer. A proxy would
/// also look for the model on its own.
#[test]
fn a_proxy_of_the_environment_gets_nothing() {
    let w = World::new("", &["org/m"]);
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let at = format!("http://{}", proxy.local_addr().expect("address"));
    let (tell, asked) = std::sync::mpsc::channel();
    // It hangs up on everybody.
    std::thread::spawn(move || {
        for _ in proxy.incoming() {
            let _ = tell.send(());
        }
    });
    let mut cmd = w
        .env
        .command_in(w.env.path(), &["agent", "external", "codex", "--local"]);
    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        cmd.env(name, &at);
    }
    for name in ["NO_PROXY", "no_proxy"] {
        cmd.env_remove(name);
    }
    let out = cmd.output().expect("termos");
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("said: served org/m"), "{said}");
    assert!(asked.try_recv().is_err(), "somebody asked the proxy");
}

fn read_all(dir: &Path, into: &mut BTreeMap<PathBuf, String>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            read_all(&p, into);
        } else {
            let bytes = std::fs::read(&p).unwrap_or_default();
            into.insert(p, String::from_utf8_lossy(&bytes).into_owned());
        }
    }
}

#[test]
fn their_codex_folder_stays_untouched() {
    let w = World::new("", &["org/m"]);
    let theirs = w.env.path().join(".codex");
    std::fs::create_dir_all(&theirs).expect("mkdir");
    let settings = "model = \"theirs\"\n[mcp_servers.large]\ncommand = \"x\"\n";
    std::fs::write(theirs.join("config.toml"), settings).expect("write");
    std::fs::write(theirs.join("AGENTS.md"), "Be brief.").expect("write");
    let read = || {
        let mut files = BTreeMap::new();
        read_all(&theirs, &mut files);
        files
    };
    let before = read();
    let accounts = || {
        let out = w.env.run(&["account", "list"]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let listed = accounts();
    for _ in 0..2 {
        let (well, said) = w.external(&["codex", "--local"]);
        assert!(well && said.contains("said: "), "{said}");
    }
    assert_eq!(read(), before);
    assert_eq!(accounts(), listed, "it is no account");
    let mut ours = BTreeMap::new();
    read_all(&w.home(), &mut ours);
    let of = |name: &str| ours[&w.home().join(name)].as_str();
    assert_eq!(of("AGENTS.md"), "Be brief.");
    assert!(!of("config.toml").contains("theirs") && !of("config.toml").contains("large"));

    // What is said to all of Codex's folders reaches this one as well.
    let hooks = |args: &[&str]| {
        let out = w.env.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(said.contains("Codex CLI · local models"), "{said}");
    };
    hooks(&["agent", "hooks", "--remove", "codex"]);
    hooks(&["mcp", "unregister", "codex"]);
    let settings = std::fs::read_to_string(w.home().join("config.toml")).expect("settings");
    assert!(!settings.contains("mcp_servers.termos"), "{settings}");
    // Taken out is taken out, also at the next start.
    assert!(w.external(&["codex", "--local"]).0);
    let settings = std::fs::read_to_string(w.home().join("config.toml")).expect("settings");
    assert!(!settings.contains("mcp_servers.termos"), "{settings}");
}

#[test]
fn too_short_or_without_tools_is_not_started() {
    let none = World::new("", &[]);
    let (well, said) = none.external(&["codex", "--local"]);
    assert!(!well);
    assert!(
        said.contains("there is no model on this computer yet"),
        "{said}"
    );
    // Nothing was started, nor made, for that.
    assert!(!none.home().exists());
    assert!(!termos_core::models_endpoint::path(&none.env.paths()).exists());

    let w = World::new("[models]\ncontext = 8192", &["org/m"]);
    let (well, said) = w.external(&["codex", "--local"]);
    assert!(!well);
    assert!(
        said.contains("termos: org/m would get 8K of context here. Codex needs 16K, better 32K.")
            && said.contains("TermOS's own agent makes do with less."),
        "{said}"
    );
    let talks = World::new("", &[]);
    talks.model("org/talks", "{{ messages }}");
    let (well, said) = talks.external(&["codex", "--local", "org/talks"]);
    assert!(!well);
    assert!(
        said.contains("org/talks was not made to use tools"),
        "{said}"
    );

    let two = World::new("", &["org/a", "org/b"]);
    let (well, said) = two.external(&["codex", "--local"]);
    assert!(!well);
    assert!(
        said.contains("which model?\n  termos agent external codex --local org/a\n")
            && said.contains("--local org/b"),
        "{said}"
    );
    let (well, said) = two.external(&["codex", "--local", "org/c"]);
    assert!(
        !well && said.contains("`termos model pull org/c`"),
        "{said}"
    );
    let (well, said) = two.external(&["claude", "--local"]);
    assert!(
        !well && said.contains("only Codex CLI runs on a local model"),
        "{said}"
    );
    std::fs::write(two.dir.path().join("version"), "0.179.4").expect("write");
    let (well, said) = two.external(&["codex", "--local", "org/a"]);
    assert!(!well);
    assert!(
        said.contains("this needs Codex 0.180 or newer: `termos agent update codex`"),
        "{said}"
    );
    for world in [none, w, talks, two] {
        assert_eq!(world.calls(), [Value::Null; 0], "Codex was started");
    }
}

/// The router stops when it is told to, or with the computer's memory. Codex
/// has the address it began with, and must not wait there for ever.
#[test]
fn a_window_outlives_the_router() {
    let w = World::new("", &["org/m"]);
    std::fs::write(w.dir.path().join("twice"), "").expect("write");
    let mut cmd = w
        .env
        .command_in(w.env.path(), &["agent", "external", "codex", "--local"]);
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("termos");
    let file = termos_core::models_endpoint::path(&w.env.paths());
    let since = Instant::now();
    let starts = Cache::new(w.dir.path().join("hub"))
        .snapshot_dir("org/m", COMMIT)
        .join("m.gguf.asked");
    while !starts.exists() {
        assert!(since.elapsed() < T, "it asks nothing");
        std::thread::sleep(Duration::from_millis(20));
    }
    let first = std::fs::read_to_string(&file).expect("a router");
    let out = w.env.run(&["models", "stop"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!file.exists());
    std::fs::write(w.dir.path().join("again"), "").expect("write");
    let out = child.wait_with_output().expect("it ended");
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(said.matches("said: served org/m").count(), 2, "{said}");
    let second = std::fs::read_to_string(&file).expect("a router");
    assert_ne!(first, second, "another address and token");
}

/// A window that TermOS brings back: the model it had, and its conversation.
#[test]
fn it_continues_with_its_model() {
    let w = World::new("", &["org/a", "org/b"]);
    let here = w.env.path().canonicalize().expect("a folder");
    let talk = |folder: &Path, id: &str| {
        let day = folder.join("sessions/2026/11/04");
        std::fs::create_dir_all(&day).expect("mkdir");
        let meta = serde_json::json!({"type": "session_meta",
            "payload": {"id": id, "cwd": here, "source": "cli"}});
        let file = day.join(format!("rollout-2026-11-04T10-00-00-{id}.jsonl"));
        std::fs::write(file, format!("{meta}\n")).expect("write");
    };
    talk(&w.env.path().join(".codex"), "theirs");
    let resume = ["--account", "local:org/b", "--resume", "codex"];
    let (well, said) = w.external(&resume);
    // One with an account is none of a local model's.
    assert!(
        well && said.contains("no conversation in this folder"),
        "{said}"
    );
    talk(&w.home(), "ours");
    let (well, said) = w.external(&resume);
    assert!(well && said.contains("said: served org/b"), "{said}");
    let call = w.calls().pop().expect("a call");
    assert_eq!(World::words(&call), ["--no-daemon", "resume", "ours"]);
    // The options come first: `resume` takes them as `codex` does.
    assert_eq!(call["args"][1], "--model");
    assert_eq!(call["settings"]["model"], "org/b");
    // Nor does one go on as another account's.
    let from = [
        "--account",
        "local:org/b",
        "--resume-from",
        "default",
        "codex",
    ];
    let (well, said) = w.external(&from);
    assert!(
        !well && said.contains("does not go on on a local model"),
        "{said}"
    );
}

/// From the menu, with the model named nowhere.
#[test]
fn the_desktop_opens_it_on_the_one_model() {
    let w = World::new("", &["org/m"]);
    // It stays for a second question.
    std::fs::write(w.dir.path().join("twice"), "").expect("write");
    // macOS has long names for its temporary folders, and all is to be seen.
    let t = Termos::spawn_sized(Arc::clone(&w.env), &[], (200, 50));
    t.wait_ready();
    let out = t.run(&["msg", "agent.codex-local"]);
    assert!(out.status.success(), "{out:?}");
    let screen = t.wait_for("the answer", T, |s| s.contains("said: served org/m"));
    assert!(
        screen.contains("Codex on org/m, on this computer"),
        "{screen}"
    );
    let call = w.calls().pop().expect("a call");
    assert_eq!(call["env"]["TERMOS_LOCAL_MODEL"], "org/m");
    // Its hooks know the way back to this pane.
    assert!(call["env"]["TERMOS_PANE"].is_string(), "{call}");
}

/// In a window nobody could read why it is gone.
#[test]
fn a_window_stays_until_the_reason_is_read() {
    let w = World::new("", &["org/m"]);
    let args = ["agent", "external", "--account", "local:org/gone", "codex"];
    let mut t = Termos::spawn(Arc::clone(&w.env), &args);
    t.wait_output(T, "[press Enter to close]");
    let said = t.raw_output();
    assert!(
        said.contains("there is no model org/gone on this computer"),
        "{said}"
    );
    assert!(
        t.child.try_wait().expect("try_wait").is_none(),
        "it is there"
    );
    t.send(b"\r");
    assert!(!t.wait_exit(T).success());
}
