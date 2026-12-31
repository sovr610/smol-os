// SPDX-License-Identifier: GPL-3.0-or-later
//! The harness end to end (D-099, D-100): a plan made by a stand-in Claude
//! Code, tasks run by stand-in CLIs (shell scripts printing their JSON
//! lines) and by TermOS's own agent against a mock provider; fallbacks,
//! plan limits, the order tasks run in, stopping, and the audit trail.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use termos_ai::agent::SecretSlot;
#[cfg(unix)]
use termos_core::agents::{Agents, Kind, State};
use termos_core::config::Config;
use termos_core::config::agents::SecretStoreKind;
use termos_core::config::harness::BackendKind;
use termos_core::paths::Paths;
use termos_harness::backends::{ApiContext, Program, Programs};
use termos_harness::plan::Plan;
#[cfg(unix)]
use termos_harness::runner::{CheckResult, TaskState};
use termos_harness::runner::{Context, Harness, Phase, RunView};

const T: Duration = Duration::from_secs(30);

fn wait(h: &Harness, what: &str, f: impl Fn(&RunView) -> bool) -> RunView {
    let start = Instant::now();
    loop {
        {
            let v = h.view.lock().expect("view");
            if f(&v) {
                return v.clone();
            }
            assert!(
                start.elapsed() < T,
                "timed out waiting for {what}: {:?} {:#?}",
                v.phase,
                v.tasks
                    .iter()
                    .map(|t| (&t.task.id, &t.state, &t.log))
                    .collect::<Vec<_>>()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn paths(dir: &Path) -> Paths {
    Paths {
        config_dir: dir.join("config"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        data_dir: dir.join("data"),
    }
}

fn config(toml: &str) -> Config {
    let mut c = Config::parse(toml, Path::new("config.toml")).expect("config");
    // The stand-ins here read their task to the end of their input. Those that
    // can be talked with are in `live.rs`.
    c.harness.talk = false;
    c
}

/// Stand-in CLIs in a folder: `claude` and `codex` scripts (shell
/// scripts, so Unix only).
#[cfg(unix)]
struct StandIns {
    bin: PathBuf,
}

#[cfg(unix)]
impl Programs for StandIns {
    fn cli(&self, kind: BackendKind, account: Option<&str>) -> Result<Program, String> {
        let name = match kind {
            BackendKind::Claude => "claude",
            BackendKind::Codex => "codex",
            BackendKind::Api => return Err("not a CLI".into()),
        };
        let path = self.bin.join(name);
        if !path.exists() {
            return Err(format!("{name} is not installed"));
        }
        let path_with = std::env::join_paths(std::iter::once(self.bin.clone()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .expect("PATH");
        // One too old for its sandbox, unless the test has one.
        let version = if self.bin.join("bwrap").exists() {
            "2.1.358"
        } else {
            "2.1.100"
        };
        Ok(Program {
            path,
            env: vec![
                (
                    "STAND_IN_ACCOUNT".into(),
                    account.unwrap_or("default").into(),
                ),
                ("PATH".into(), path_with.to_string_lossy().into_owned()),
            ],
            account: Some(account.unwrap_or("default").to_owned()),
            version: Some(version.into()),
            config_dir: Some(self.bin.join("account")),
            ..Program::default()
        })
    }
}

/// What Claude Code's sandbox needs on Linux, which this machine may not
/// have.
#[cfg(unix)]
fn stand_in_sandbox(bin: &Path) {
    for name in ["bwrap", "socat"] {
        script(&bin.join(name), "exit 0\n");
    }
}

/// No CLIs at all.
struct NoClis;

impl Programs for NoClis {
    fn cli(&self, _: BackendKind, _: Option<&str>) -> Result<Program, String> {
        Err("not installed".into())
    }
}

fn context(dir: &Path, config: Config, programs: Arc<dyn Programs>, api: bool) -> Context {
    let p = paths(dir);
    let project = dir.join("project");
    std::fs::create_dir_all(&project).expect("project");
    Context {
        api: api.then(|| ApiContext {
            agents: config.agents.clone(),
            secrets: Arc::new(SecretSlot::new(SecretStoreKind::File, p.data_dir.clone())),
            paths: p.clone(),
            helper: None,
            config_file: None,
            home: Some(dir.join("home")),
            record_dir: None,
            journal: None,
        }),
        config,
        programs,
        state_dir: p.state_dir.clone(),
        data_dir: Some(p.data_dir.clone()),
        sandbox: None,
        list: None,
        plans: None,
        journal: Some(Arc::new(termos_core::journal::Journal::new(
            &p.state_dir,
            7,
        ))),
        project,
    }
}

#[cfg(unix)]
fn script(path: &Path, body: &str) {
    // Written by a short-lived `sh`, so this process never holds it open
    // for writing: a child another test thread forks meanwhile could keep
    // that handle, and running the script would fail with ETXTBSY.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("sh");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(format!("#!/bin/sh\n{body}").as_bytes())
            .expect("write");
    }
    assert!(
        child.wait().expect("sh").success(),
        "writing {}",
        path.display()
    );
}

/// A stand-in that logs its arguments, keeps the prompt, and answers
/// with the file whose marker the prompt holds (`answers/<marker>`).
#[cfg(unix)]
fn stand_in(bin: &Path, name: &str, markers: &[&str]) {
    let mut cases = String::new();
    for m in markers {
        cases.push_str(&format!("  *'{m}'*) a='{m}';;\n"));
    }
    script(
        &bin.join(name),
        &format!(
            r#"dir="$(dirname "$0")"
prompt="$(cat)"
a=default
case "$prompt" in
{cases}esac
echo "{name} $a $STAND_IN_ACCOUNT $*" >> "$dir/calls"
printf '%s\n=====\n' "$prompt" >> "$dir/prompts-{name}"
[ -x "$dir/do-{name}-$a" ] && "$dir/do-{name}-$a"
cat "$dir/answers/{name}-$a"
exit "$(cat "$dir/exit-{name}-$a" 2>/dev/null || echo 0)"
"#
        ),
    );
}

#[cfg(unix)]
fn claude_result(text: &str, error: bool) -> String {
    format!(
        "{}\n{}\n",
        serde_json::json!({"type": "system", "subtype": "init", "session_id": "cs-1", "model": "fixture"}),
        serde_json::json!({"type": "result", "subtype": if error { "error_during_execution" } else { "success" },
            "is_error": error, "result": text, "total_cost_usd": 0.01,
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}})
    )
}

#[cfg(unix)]
fn codex_result(text: &str) -> String {
    format!(
        "{}\n{}\n{}\n{}\n",
        serde_json::json!({"type": "thread.started", "thread_id": "th-1"}),
        serde_json::json!({"type": "item.completed", "item": {"type": "file_change", "changes": [{"path": "notes.txt", "kind": "update"}]}}),
        serde_json::json!({"type": "item.completed", "item": {"type": "agent_message", "text": text}}),
        serde_json::json!({"type": "turn.completed", "usage": {"input_tokens": 100, "cached_input_tokens": 40, "output_tokens": 7}}),
    )
}

#[cfg(unix)]
#[test]
fn a_plan_runs_falls_back_past_a_plan_limit_and_is_audited() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    stand_in(
        &bin,
        "claude",
        &["Answer with only this JSON", "task t1 ", "task t2 "],
    );
    stand_in(&bin, "codex", &["task t2 ", "task t3 "]);
    let plan = serde_json::json!({"summary": "Add a greeting", "tasks": [
        {"id": "t1", "kind": "search", "title": "Find the notes", "prompt": "Find where notes are kept."},
        {"id": "t2", "kind": "coding", "title": "Add a line", "prompt": "Add a greeting to notes.txt.", "depends_on": ["t1"]},
        {"id": "t3", "kind": "review", "title": "Review it", "prompt": "Review the greeting.", "depends_on": ["t2"]}
    ]})
    .to_string();
    let answers = bin.join("answers");
    std::fs::write(
        answers.join("claude-Answer with only this JSON"),
        claude_result(&format!("Here you go:\n```json\n{plan}\n```"), false),
    )
    .expect("w");
    std::fs::write(
        answers.join("claude-task t1 "),
        claude_result("They are in notes.txt.", false),
    )
    .expect("w");
    // Claude Code reaches its plan's limit on the coding task.
    std::fs::write(
        answers.join("claude-task t2 "),
        claude_result("Claude AI usage limit reached|1800000000", true),
    )
    .expect("w");
    std::fs::write(bin.join("exit-claude-task t2 "), "1").expect("w");
    // Codex does it, and the review (Claude Code is out for the plan).
    std::fs::write(
        answers.join("codex-task t2 "),
        codex_result("Added the greeting."),
    )
    .expect("w");
    script(&bin.join("do-codex-task t2 "), "echo hello >> notes.txt\n");
    std::fs::write(answers.join("codex-task t3 "), codex_result("Looks right.")).expect("w");

    let cfg = config(
        "[harness.backends.claude]\naccount = \"work\"\nmodels = { fast = \"fixture-small\" }\n",
    );
    let ctx = context(
        dir.path(),
        cfg,
        Arc::new(StandIns { bin: bin.clone() }),
        false,
    );
    let project = ctx.project.clone();
    let state = ctx.state_dir.clone();
    let h = Harness::start(ctx).expect("start");
    h.plan("say hello in the notes");
    let v = wait(&h, "the plan", |v| v.phase == Phase::Review);
    assert_eq!(v.summary, "Add a greeting");
    assert_eq!(v.tasks.len(), 3);
    assert!(
        v.planner
            .as_deref()
            .is_some_and(|p| p.starts_with("Claude Code · work"))
    );
    // Planned: search on Claude Code's fast model, coding on its default.
    assert_eq!(
        v.tasks[0].route.first().and_then(|c| c.model.as_deref()),
        Some("fixture-small")
    );
    assert!(
        v.tasks[1]
            .route
            .explain()
            .starts_with("coding → balanced: Claude Code · work")
    );

    h.run();
    let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    let t = &v.tasks;
    assert_eq!(t[0].state, TaskState::Done);
    assert!(
        t[0].by
            .as_deref()
            .is_some_and(|b| b.starts_with("Claude Code"))
    );
    assert!(
        t[1].tried[0].contains("usage limit reached"),
        "{:?}",
        t[1].tried
    );
    assert!(
        t[1].by
            .as_deref()
            .is_some_and(|b| b.starts_with("Codex CLI"))
    );
    assert_eq!(t[1].result.as_deref(), Some("Added the greeting."));
    assert!(
        t[2].by
            .as_deref()
            .is_some_and(|b| b.starts_with("Codex CLI")),
        "{:?}",
        t[2]
    );
    assert_eq!(t[1].tokens.cache_read, 40);
    assert_eq!(
        std::fs::read_to_string(project.join("notes.txt")).expect("notes"),
        "hello\n"
    );

    // How each CLI was run: the account, read-only or not.
    let calls = std::fs::read_to_string(bin.join("calls")).expect("calls");
    let line = |marker: &str, cli: &str| {
        calls
            .lines()
            .find(|l| l.starts_with(&format!("{cli} {marker}")))
            .unwrap_or_else(|| panic!("no {cli} {marker} in {calls}"))
            .to_owned()
    };
    let t1 = line("task t1 ", "claude");
    assert!(
        t1.contains(" work ")
            && t1.contains("--disallowedTools")
            && t1.contains("--model fixture-small"),
        "{t1}"
    );
    assert!(line("task t2 ", "claude").contains("--permission-mode acceptEdits"));
    assert!(line("task t2 ", "codex").contains("--sandbox workspace-write"));
    assert!(line("task t3 ", "codex").contains("--sandbox read-only"));
    assert!(
        !calls.contains("claude task t3"),
        "Claude Code was not used after its limit"
    );
    // The coding task was told what the search found.
    let prompts = std::fs::read_to_string(bin.join("prompts-codex")).expect("prompts");
    assert!(
        prompts.contains("Add a greeting to notes.txt.")
            && prompts.contains("They are in notes.txt."),
        "{prompts}"
    );

    // Every hand-off, in a log that verifies.
    let log = state.join("audit").join(format!("harness-{}.jsonl", v.id));
    termos_ai::audit::verify(&log).expect("the chain verifies");
    let text = std::fs::read_to_string(&log).expect("log");
    for want in [
        "\"outcome\":\"started\"",
        "\"outcome\":\"failed\"",
        "\"outcome\":\"done\"",
        "usage limit",
    ] {
        assert!(text.contains(want), "{want} in {text}");
    }
    let journal = termos_core::journal::Journal::new(&state, 7);
    let handoffs = journal
        .read(0)
        .into_iter()
        .filter(|r| matches!(r.event, termos_core::journal::Event::Handoff { .. }))
        .count();
    assert!(handoffs >= 8, "{handoffs}");
}

#[cfg(unix)]
#[test]
fn edits_run_in_turn_reads_alongside_and_a_task_can_be_stopped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    let order = bin.join("order");
    // Every task takes a moment and says when it starts and ends.
    script(
        &bin.join("claude"),
        &format!(
            r#"prompt="$(cat)"
id=$(printf '%s' "$prompt" | sed -n 's/^This is task \([a-z0-9]*\) .*/\1/p')
echo "start $id" >> '{order}'
printf '%s\n' '{init}'
case "$id" in
  slow) sleep 30;;
  *) sleep 1;;
esac
echo "end $id" >> '{order}'
printf '%s\n' '{done}'
"#,
            order = order.display(),
            init = serde_json::json!({"type": "system", "subtype": "init", "session_id": "the-session"}),
            done = serde_json::json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok"})
        ),
    );
    let task = |id: &str, kind: &str, deps: &[&str]| serde_json::json!({"id": id, "kind": kind, "title": id, "prompt": format!("do {id}"), "depends_on": deps});
    let plan: Plan = serde_json::from_value(serde_json::json!({
        "goal": "g", "summary": "s",
        "tasks": [task("r1", "search", &[]), task("r2", "search", &[]), task("w1", "coding", &[]),
                  task("w2", "coding", &[]), task("r3", "review", &[]), task("slow", "search", &[])]
    }))
    .expect("plan");
    let agents = Agents::default();
    let ctx = Context {
        list: Some(agents.clone()),
        plans: None,
        ..context(
            dir.path(),
            config("[harness]\nparallel = 3\n"),
            Arc::new(StandIns { bin: bin.clone() }),
            false,
        )
    };
    let h = Harness::start(ctx).expect("start");
    assert!(agents.rows().is_empty(), "no plan yet");
    h.load(plan).expect("load");
    let rows = agents.rows();
    let asked = rows[0].question.as_ref().expect("asks about the plan");
    assert_eq!((rows.len(), rows[0].state), (1, State::Asks));
    assert_eq!(asked.text(), "a plan of 6 tasks waits for you");
    assert!(!asked.can_answer(), "the plan is approved in its window");
    let plan = rows[0].key;
    h.run();
    // `slow` runs after the edits (it comes after them); stop it.
    wait(&h, "slow to start", |v| {
        v.tasks[5].state == TaskState::Running
    });
    // The list has it under its plan, by the session its CLI said it is, and
    // can stop it.
    wait(&h, "its session", |v| {
        v.tasks[5]
            .agent
            .as_ref()
            .is_some_and(|a| a.session.is_some())
    });
    let rows = agents.rows();
    let slow = rows.iter().find(|r| r.title() == "slow").expect("a row");
    assert_eq!(
        (slow.who.as_str(), slow.kind),
        ("claude", Kind::Task { plan })
    );
    assert_eq!(slow.conversation.as_deref(), Some("the-session"));
    let whole = rows.iter().find(|r| r.key == plan).expect("the plan");
    assert!(
        matches!(
            whole.state,
            State::Working {
                progress: Some(66..=83)
            }
        ),
        "{whole:?}"
    );
    assert_eq!(agents.stop(slow.key), Ok(()));
    let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
    assert_eq!(v.tasks[5].state, TaskState::Stopped);
    let rows = agents.rows();
    assert_eq!((rows.len(), rows[0].state), (1, State::Failed));
    h.seen();
    assert_eq!(agents.rows()[0].state, State::Idle);
    assert_eq!(v.phase, Phase::Finished { failed: 1 });
    let log = std::fs::read_to_string(&order).expect("order");
    let at = |e: &str| {
        log.lines()
            .position(|l| l == e)
            .unwrap_or_else(|| panic!("no {e} in {log}"))
    };
    // The two searches overlap, and the first edit runs alongside them.
    assert!(
        at("start r2") < at("end r1") && at("start r1") < at("end r2"),
        "{log}"
    );
    assert!(at("start w1") < at("end r1"), "{log}");
    // The edits take turns; the review waits for both.
    assert!(at("end w1") < at("start w2"), "{log}");
    assert!(at("end w2") < at("start r3"), "{log}");
    assert!(!log.contains("end slow"), "stopped: {log}");
}

/// The list keeps no run alive: it ends with its window.
#[cfg(unix)]
#[test]
fn a_closed_window_ends_its_run_and_leaves_the_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    script(&bin.join("claude"), "cat > /dev/null; sleep 60\n");
    let plan: Plan = serde_json::from_value(serde_json::json!({
        "goal": "g", "summary": "s",
        "tasks": [{"id": "a", "kind": "search", "title": "a", "prompt": "look", "depends_on": []}]
    }))
    .expect("plan");
    let agents = Agents::default();
    let ctx = Context {
        list: Some(agents.clone()),
        plans: None,
        ..context(
            dir.path(),
            config(""),
            Arc::new(StandIns { bin: bin.clone() }),
            false,
        )
    };
    let h = Harness::start(ctx).expect("start");
    h.load(plan).expect("load");
    h.run();
    wait(&h, "the task", |v| v.tasks[0].state == TaskState::Running);
    assert_eq!(agents.rows().len(), 2);
    drop(h);
    let start = Instant::now();
    while !agents.rows().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20), "still listed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A scripted OpenAI-compatible provider: `answer` gets each request's
/// JSON body and returns the event-stream pieces.
fn mock_provider(
    answer: fn(&serde_json::Value) -> Vec<String>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&bodies);
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || {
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
                kept.lock().expect("lock").push(body.clone());
                let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
                );
                for piece in answer(&req) {
                    let _ = s.write_all(piece.as_bytes());
                }
            });
        }
    });
    (base, bodies)
}

fn chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
    let v = serde_json::json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    format!("data: {v}\n\n")
}

/// The planner (no tools offered for writing) answers with a plan; the
/// coding task writes a file, tries a command it may not run, and ends.
fn scripted(req: &serde_json::Value) -> Vec<String> {
    let text = req.to_string();
    let tools: Vec<String> = req["tools"]
        .as_array()
        .map(|t| {
            t.iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let results = req["messages"]
        .as_array()
        .map_or(0, |m| m.iter().filter(|x| x["role"] == "tool").count());
    let call = |id: &str, name: &str, args: serde_json::Value| {
        vec![
            chunk(
                serde_json::json!({"tool_calls": [{"index": 0, "id": id, "type": "function",
                    "function": {"name": name, "arguments": args.to_string()}}]}),
                Some("tool_calls"),
            ),
            "data: [DONE]\n\n".to_owned(),
        ]
    };
    let say = |s: &str| {
        vec![
            chunk(serde_json::json!({"content": s}), Some("stop")),
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10}}\n\n"
                .to_owned(),
            "data: [DONE]\n\n".to_owned(),
        ]
    };
    if text.contains("Answer with only this JSON") {
        assert!(
            !tools.contains(&"write_file".to_owned()),
            "the planner only reads"
        );
        return say(
            r#"{"summary": "Write a file", "tasks": [{"kind": "coding", "prompt": "Write hello into out.txt."}]}"#,
        );
    }
    match results {
        0 => call(
            "c1",
            "write_file",
            serde_json::json!({"path": "out.txt", "content": "hello from the api\n"}),
        ),
        1 => call(
            "c2",
            "run_command",
            serde_json::json!({"command": "ls -la"}),
        ),
        _ => say("Wrote out.txt."),
    }
}

#[test]
fn an_api_model_plans_and_edits_unattended() {
    let (base, bodies) = mock_provider(scripted);
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = config(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\n\
         [agents.providers.lab.prices.\"fixture-model\"]\ninput = 1.0\noutput = 2.0\n\
         [harness]\nauto-run = 3\nbudget-usd = 5.0\n\
         [harness.backends.lab]\nmodels = {{ balanced = \"fixture-model\" }}\n"
    ));
    let ctx = context(dir.path(), cfg, Arc::new(NoClis), true);
    let project = ctx.project.clone();
    let h = Harness::start(ctx).expect("start");
    h.plan("write a greeting");
    // One task: within auto-run, so it starts without approval.
    let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    let t = &v.tasks[0];
    assert!(
        t.by.as_deref()
            .is_some_and(|b| b.starts_with("lab (API) · fixture-model")),
        "{:?}",
        t.by
    );
    assert_eq!(t.result.as_deref(), Some("Wrote out.txt."));
    assert!(
        t.log.iter().any(|l| l.contains("run_command")),
        "{:?}",
        t.log
    );
    // The plan's request and the task's, each once and at the same price.
    let cost = t.cost.expect("a cost");
    assert!(cost > 0.0 && (v.spent - 2.0 * cost).abs() < 1e-9, "{v:#?}");
    assert_eq!(
        std::fs::read_to_string(project.join("out.txt")).expect("written"),
        "hello from the api\n"
    );
    // The command it may not run was refused, and the model was told.
    let sent = bodies.lock().expect("lock").clone();
    assert!(
        sent.iter()
            .any(|b| b.contains("not one of the commands allowed")),
        "{sent:?}"
    );
    // Routes skipped the CLIs, which are not there.
    assert!(
        t.route
            .skipped
            .iter()
            .any(|(n, w)| n == "Claude Code" && w == "not installed")
    );
}

#[test]
fn a_spent_budget_and_missing_backends_stop_a_task_with_reasons() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ctx = context(dir.path(), config(""), Arc::new(NoClis), false);
    let h = Harness::start(ctx).expect("start");
    h.plan("anything");
    let v = wait(&h, "planning to fail", |v| {
        matches!(v.phase, Phase::Failed(_))
    });
    let Phase::Failed(why) = v.phase else {
        unreachable!()
    };
    assert!(why.contains("not Claude Code: not installed"), "{why}");
    // Editing a plan keeps it valid.
    let plan: Plan = serde_json::from_value(serde_json::json!({"goal": "g", "summary": "",
        "tasks": [{"id": "a", "kind": "coding", "title": "a", "prompt": "x"},
                  {"id": "b", "kind": "review", "title": "b", "prompt": "y", "depends_on": ["a"]}]}))
    .expect("plan");
    h.load(plan).expect("load");
    assert!(
        h.edit(|p| p.tasks.swap(0, 1)).is_err(),
        "b would come before what it needs"
    );
    h.edit(|p| p.tasks[1].prompt = "check it twice".into())
        .expect("edit");
    assert_eq!(
        h.view.lock().expect("v").tasks[1].task.prompt,
        "check it twice"
    );
}

#[cfg(unix)]
#[test]
fn a_review_goes_to_another_backend_than_its_author() {
    for cross in [true, false] {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(bin.join("answers")).expect("bin");
        stand_in(&bin, "claude", &["task t1 ", "task t2 "]);
        stand_in(&bin, "codex", &["task t2 "]);
        let answers = bin.join("answers");
        std::fs::write(
            answers.join("claude-task t1 "),
            claude_result("Wrote it.", false),
        )
        .expect("w");
        std::fs::write(
            answers.join("claude-task t2 "),
            claude_result("Mine looks fine.", false),
        )
        .expect("w");
        std::fs::write(
            answers.join("codex-task t2 "),
            codex_result("Found an off-by-one."),
        )
        .expect("w");
        let plan: Plan = serde_json::from_value(serde_json::json!({"goal": "g", "summary": "s", "tasks": [
            {"id": "t1", "kind": "coding", "title": "a", "prompt": "write"},
            {"id": "t2", "kind": "review", "title": "b", "prompt": "review", "depends_on": ["t1"]}]}))
        .expect("plan");
        let ctx = context(
            dir.path(),
            config(&format!("[harness]\ncross-review = {cross}\n")),
            Arc::new(StandIns { bin: bin.clone() }),
            false,
        );
        let h = Harness::start(ctx).expect("start");
        h.load(plan).expect("load");
        h.run();
        let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
        assert_eq!(v.tasks[0].backend.as_deref(), Some("claude"));
        let reviewer = if cross { "codex" } else { "claude" };
        assert_eq!(
            v.tasks[1].backend.as_deref(),
            Some(reviewer),
            "cross-review = {cross}"
        );
    }
}

#[cfg(unix)]
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The project as a git repository with `files`, committed on `main`.
#[cfg(unix)]
fn repository(project: &Path, files: &[(&str, &str)]) {
    git(project, &["init", "-q", "-b", "main"]);
    git(project, &["config", "user.name", "Fixture"]);
    git(project, &["config", "user.email", "fixture@example.com"]);
    git(project, &["config", "commit.gpgsign", "false"]);
    for (name, body) in files {
        let file = project.join(name);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, body).expect("write");
    }
    git(project, &["add", "-A"]);
    git(project, &["commit", "-q", "-m", "first"]);
}

/// In a git repository (D-113): two edits at the same time, each in its
/// own worktree, merged into the plan's branch, which the review sees;
/// the project itself stays as it was.
#[cfg(unix)]
#[test]
fn edits_run_at_once_in_worktrees_and_land_on_the_plans_branch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    stand_in(
        &bin,
        "claude",
        &[
            "Answer with only this JSON",
            "task t1 ",
            "task t2 ",
            "task t3 ",
        ],
    );
    let plan = serde_json::json!({"summary": "Two notes", "tasks": [
        {"id": "t1", "kind": "coding", "title": "First", "prompt": "Add to a.txt."},
        {"id": "t2", "kind": "coding", "title": "Second", "prompt": "Add to b.txt."},
        {"id": "t3", "kind": "review", "title": "Review", "prompt": "Review both.", "depends_on": ["t1", "t2"]}
    ]})
    .to_string();
    let answers = bin.join("answers");
    std::fs::write(
        answers.join("claude-Answer with only this JSON"),
        claude_result(&plan, false),
    )
    .expect("w");
    for t in ["t1", "t2", "t3"] {
        std::fs::write(
            answers.join(format!("claude-task {t} ")),
            claude_result("done", false),
        )
        .expect("w");
    }
    // Each waits a while for the other to start: they overlap only if
    // they run at the same time.
    let b = bin.display();
    script(
        &bin.join("do-claude-task t1 "),
        &format!(
            "touch '{b}/t1-on'; i=0; while [ $i -lt 50 ] && [ ! -e '{b}/t2-on' ]; do sleep 0.1; i=$((i+1)); done\n\
             [ -e '{b}/t2-on' ] && touch '{b}/overlapped'\necho first >> a.txt\npwd > '{b}/t1-dir'\n"
        ),
    );
    script(
        &bin.join("do-claude-task t2 "),
        &format!(
            "touch '{b}/t2-on'; i=0; while [ $i -lt 50 ] && [ ! -e '{b}/t1-on' ]; do sleep 0.1; i=$((i+1)); done\n\
             echo second >> b.txt\n"
        ),
    );
    script(
        &bin.join("do-claude-task t3 "),
        &format!("cat a.txt b.txt > '{b}/review-saw'\npwd > '{b}/t3-dir'\n"),
    );
    let ctx = context(
        dir.path(),
        config(""),
        Arc::new(StandIns { bin: bin.clone() }),
        false,
    );
    let project = ctx.project.clone();
    repository(&project, &[("a.txt", "a\n"), ("b.txt", "b\n")]);
    std::fs::write(project.join("scratch.txt"), "not committed\n").expect("w");
    let data = paths(dir.path()).data_dir;
    let h = Harness::start(ctx).expect("start");
    h.plan("two notes");
    wait(&h, "the plan", |v| v.phase == Phase::Review);
    h.run();
    let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    assert!(
        bin.join("overlapped").exists(),
        "the edits ran at the same time"
    );
    let tree = v.worktree.clone().expect("the plan's worktree");
    assert!(tree.branch.starts_with("termos/plan-"), "{tree:?}");
    // Each edit worked in a worktree of its own; the review in the plan's.
    let t1_dir = std::fs::read_to_string(bin.join("t1-dir")).expect("t1");
    assert!(t1_dir.trim().ends_with("-t1"), "{t1_dir}");
    let t3_dir = std::fs::read_to_string(bin.join("t3-dir")).expect("t3");
    assert_eq!(Path::new(t3_dir.trim()).file_name(), tree.path.file_name());
    assert_eq!(
        std::fs::read_to_string(bin.join("review-saw")).expect("review"),
        "a\nfirst\nb\nsecond\n"
    );
    // Both on the plan's branch; the project as it was; the tasks'
    // worktrees gone.
    let log = git(&tree.path, &["log", "--format=%s"]);
    assert!(
        log.contains("t1: First") && log.contains("t2: Second"),
        "{log}"
    );
    assert_eq!(
        std::fs::read_to_string(project.join("a.txt")).expect("a"),
        "a\n"
    );
    assert!(
        v.notes.iter().any(|n| n.contains("not committed")),
        "{:?}",
        v.notes
    );
    let store = termos_devkit::worktrees::Store::new(&data, &Default::default());
    // Nothing else is left behind, archived or not.
    let left: Vec<String> = store
        .list()
        .expect("list")
        .into_iter()
        .map(|w| w.name)
        .collect();
    assert_eq!(left, std::slice::from_ref(&tree.name));
    assert!(
        v.tasks[0]
            .log
            .iter()
            .any(|l| l.starts_with("merged into termos/plan-"))
    );
}

/// Two edits of one line: the second to finish conflicts, runs again on
/// top of the first, and lands.
#[cfg(unix)]
#[test]
fn a_conflicting_edit_runs_again_on_top() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    stand_in(
        &bin,
        "claude",
        &["Answer with only this JSON", "task t1 ", "task t2 "],
    );
    let plan = serde_json::json!({"summary": "One line, twice", "tasks": [
        {"id": "t1", "kind": "coding", "title": "One", "prompt": "Change the line."},
        {"id": "t2", "kind": "coding", "title": "Two", "prompt": "Change the line too."}
    ]})
    .to_string();
    let answers = bin.join("answers");
    std::fs::write(
        answers.join("claude-Answer with only this JSON"),
        claude_result(&plan, false),
    )
    .expect("w");
    for t in ["t1", "t2"] {
        std::fs::write(
            answers.join(format!("claude-task {t} ")),
            claude_result("done", false),
        )
        .expect("w");
        script(
            &bin.join(format!("do-claude-task {t} ")),
            &format!("printf 'one\\n{t}\\nthree\\n' > a.txt\n"),
        );
    }
    let ctx = context(
        dir.path(),
        config(""),
        Arc::new(StandIns { bin: bin.clone() }),
        false,
    );
    repository(&ctx.project, &[("a.txt", "one\ntwo\nthree\n")]);
    let h = Harness::start(ctx).expect("start");
    h.plan("one line");
    wait(&h, "the plan", |v| v.phase == Phase::Review);
    h.run();
    let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    let again: Vec<&str> = v
        .tasks
        .iter()
        .filter(|t| t.log.iter().any(|l| l.contains("again on top")))
        .map(|t| t.task.id.as_str())
        .collect();
    assert_eq!(again.len(), 1, "{:#?}", v.tasks);
    let prompts = std::fs::read_to_string(bin.join("prompts-claude")).expect("prompts");
    assert!(prompts.contains("A first attempt at this task conflicted"));
    // The one that ran again is last on the line.
    let tree = v.worktree.expect("worktree");
    let a = std::fs::read_to_string(tree.path.join("a.txt")).expect("a");
    assert_eq!(a, format!("one\n{}\nthree\n", again[0]));
}

/// Best-of-N (D-114): one prompt to Claude Code twice and Codex once, each
/// in a worktree of its own; their changes committed and the project's
/// tests run on each; one kept, the others' worktrees gone.
#[cfg(unix)]
#[test]
fn best_of_n_runs_each_attempt_apart_tests_them_and_keeps_one() {
    use termos_harness::runner::best;
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    stand_in(&bin, "claude", &[]);
    stand_in(&bin, "codex", &[]);
    let answers = bin.join("answers");
    std::fs::write(
        answers.join("claude-default"),
        claude_result("changed it", false),
    )
    .expect("w");
    std::fs::write(answers.join("codex-default"), codex_result("changed it")).expect("w");
    // Each attempt writes what its worktree's name says; only a2 passes.
    let edit = "case \"$(basename \"$PWD\")\" in *-a2) echo good > a.txt;; *-a1) echo bad > a.txt;; *) printf 'bad\\nworse\\n' > a.txt;; esac\n";
    script(&bin.join("do-claude-default"), edit);
    script(&bin.join("do-codex-default"), edit);
    let cfg = config("");
    let spec = best::parse_spec("claude:2,codex", &cfg).expect("spec");
    let ctx = context(
        dir.path(),
        cfg,
        Arc::new(StandIns { bin: bin.clone() }),
        false,
    );
    repository(
        &ctx.project,
        &[
            ("a.txt", "start\n"),
            ("termos.toml", "[tasks]\ntest = \"grep -q good a.txt\"\n"),
        ],
    );
    let data = paths(dir.path()).data_dir;
    let h = Harness::start(ctx).expect("start");
    // The project's `[tasks]` run only when it is trusted (D-131), and where
    // there is no sandbox only with a yes to that too (D-140).
    h.set_trust(&h.trust(), true).expect("trust");
    termos_devkit::trust::unsandboxed_checks(Some(&data), &dir.path().join("project"))
        .save(&data, true)
        .expect("save");
    h.best("make a.txt good", spec);
    let v = wait(&h, "the attempts", |v| {
        matches!(v.phase, Phase::Finished { .. })
    });
    assert!(v.best);
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    /// An attempt as the test sees it: id, backend, tests, changes.
    type Seen = (
        String,
        Option<String>,
        Option<CheckResult>,
        Option<(u32, u32, usize)>,
    );
    let seen: Vec<Seen> = v
        .tasks
        .iter()
        .map(|t| {
            (
                t.task.id.clone(),
                t.backend.clone(),
                t.check.as_ref().map(|c| c.result),
                t.changes,
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (
                "a1".into(),
                Some("claude".into()),
                Some(CheckResult::Failed),
                Some((1, 1, 1))
            ),
            (
                "a2".into(),
                Some("claude".into()),
                Some(CheckResult::Passed),
                Some((1, 1, 1))
            ),
            (
                "a3".into(),
                Some("codex".into()),
                Some(CheckResult::Failed),
                Some((2, 1, 1))
            ),
        ]
    );
    assert!(
        v.tasks[0]
            .check
            .as_ref()
            .is_some_and(|c| c.command == "grep -q good a.txt")
    );
    let names: Vec<String> = v.tasks.iter().filter_map(|t| t.worktree.clone()).collect();
    assert_eq!(names.len(), 3);
    h.keep(1);
    let v = wait(&h, "the one kept", |v| {
        v.kept.is_some() || !v.notes.is_empty()
    });
    assert_eq!(v.kept, Some(1), "{:?}", v.notes);
    let store = termos_devkit::worktrees::Store::new(&data, &Default::default());
    let left: Vec<String> = store
        .list()
        .expect("list")
        .into_iter()
        .map(|w| w.name)
        .collect();
    assert_eq!(left, std::slice::from_ref(&names[1]));
    let kept = store.get(None, &names[1]).expect("kept");
    assert_eq!(
        std::fs::read_to_string(kept.path.join("a.txt")).expect("a"),
        "good\n"
    );
    assert!(kept.origin.starts_with("best:"));
}

/// A project's own hooks, servers and tasks reach Claude Code only once
/// the user said yes, and a hook that a task adds does not run in the next
/// one (D-131).
#[cfg(unix)]
#[test]
fn a_projects_own_commands_need_an_answer() {
    const HOOK: &str =
        r#"{"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "true"}]}]}}"#;
    for trusted in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(bin.join("answers")).expect("bin");
        stand_in(&bin, "claude", &["task t1 ", "task t2 "]);
        stand_in_sandbox(&bin);
        for t in ["t1", "t2"] {
            std::fs::write(
                bin.join("answers").join(format!("claude-task {t} ")),
                claude_result("done", false),
            )
            .expect("w");
        }
        // The first task adds a hook.
        script(
            &bin.join("do-claude-task t1 "),
            "sed 's/SessionStart/Stop/' .claude/settings.json > s && mv s .claude/settings.json\n",
        );
        let ctx = context(
            dir.path(),
            config(""),
            Arc::new(StandIns { bin: bin.clone() }),
            false,
        );
        repository(
            &ctx.project,
            &[
                (".claude/settings.json", HOOK),
                ("CLAUDE.md", "Always use tabs.\n"),
                ("termos.toml", "[tasks]\ntest = \"sh check.sh\"\n"),
                ("a.txt", "a\n"),
            ],
        );
        let h = Harness::start(ctx).expect("start");
        let check = h.trust();
        assert!(check.unanswered());
        assert_eq!(check.items.len(), 2, "{:?}", check.items);
        if trusted {
            h.set_trust(&check, true).expect("trust");
        }
        // The other question, where there is no sandbox (macOS).
        let data = dir.path().join("data");
        termos_devkit::trust::unsandboxed_checks(Some(&data), &dir.path().join("project"))
            .save(&data, true)
            .expect("save");
        let plan: Plan =
            serde_json::from_value(serde_json::json!({"goal": "g", "summary": "s", "tasks": [
            {"id": "t1", "kind": "coding", "title": "a", "prompt": "one"},
            {"id": "t2", "kind": "coding", "title": "b", "prompt": "two", "depends_on": ["t1"]}]}))
            .expect("plan");
        h.load(plan).expect("load");
        h.run();
        let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
        assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
        let calls = std::fs::read_to_string(bin.join("calls")).expect("calls");
        let call = |t: &str| {
            calls
                .lines()
                .find(|l| l.contains(&format!("task {t} ")))
                .unwrap_or_else(|| panic!("{t}: {calls}"))
        };
        let prompts = std::fs::read_to_string(bin.join("prompts-claude")).expect("prompts");
        let prompt = |t: &str| {
            prompts
                .split("=====")
                .find(|p| p.contains(&format!("task {t} ")))
                .expect("a prompt")
        };
        const USER_ONLY: &str = "--setting-sources user";
        assert_eq!(call("t1").contains(USER_ONLY), !trusted, "{calls}");
        assert_eq!(call("t1").contains("Bash(sh check.sh)"), trusted, "{calls}");
        assert_eq!(prompt("t1").contains("Always use tabs."), !trusted);
        // Not what was asked about any more.
        assert!(call("t2").contains(USER_ONLY), "{calls}");
        assert!(prompt("t2").contains("Always use tabs."));
        assert!(
            v.tasks[1].log.iter().any(|l| l.contains("termos trust")),
            "{:?}",
            v.tasks[1].log
        );
    }
}

/// An agent's work with a key from `.env` in it is not committed: the plan
/// stops, and the work stays in its worktree (D-131).
#[cfg(unix)]
#[test]
fn credentials_in_a_tasks_changes_stop_the_plan() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    stand_in(&bin, "claude", &["task t1 "]);
    std::fs::write(
        bin.join("answers/claude-task t1 "),
        claude_result("done", false),
    )
    .expect("w");
    script(
        &bin.join("do-claude-task t1 "),
        "echo 'let key = \"q8w7e6r5t4y3u2\";' >> a.txt\n",
    );
    let ctx = context(
        dir.path(),
        config(""),
        Arc::new(StandIns { bin: bin.clone() }),
        false,
    );
    let project = ctx.project.clone();
    repository(&project, &[("a.txt", "a\n"), (".gitignore", ".env\n")]);
    std::fs::write(project.join(".env"), "API_KEY=q8w7e6r5t4y3u2\n").expect("w");
    let h = Harness::start(ctx).expect("start");
    let plan: Plan =
        serde_json::from_value(serde_json::json!({"goal": "g", "summary": "s", "tasks": [
        {"id": "t1", "kind": "coding", "title": "a", "prompt": "one"}]}))
        .expect("plan");
    h.load(plan).expect("load");
    h.run();
    let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
    assert_eq!(v.phase, Phase::Finished { failed: 1 }, "{:#?}", v.tasks);
    let text = format!("{:?}", v.tasks[0]);
    assert!(text.contains("a.txt:2 (API_KEY from .env)"), "{text}");
    assert!(text.contains("--allow-secrets"), "{text}");
    // What the user reads first says where the work is, in full.
    let TaskState::Failed(why) = &v.tasks[0].state else {
        panic!("{text}");
    };
    let name = why
        .split("worktree ")
        .nth(1)
        .and_then(|r| r.split(':').next())
        .expect("its name");
    assert!(
        v.tasks[0]
            .result
            .as_deref()
            .is_some_and(|r| r.contains(&format!("\n  termos worktree merge {name}\n"))),
        "{text}"
    );
    assert!(!text.contains("q8w7"), "never the value: {text}");
    // Nothing was committed anywhere, and the work is still there.
    assert!(!git(&project, &["log", "--all", "-p"]).contains("q8w7"));
    let list = git(&project, &["worktree", "list", "--porcelain"]);
    let kept = list
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .any(|w| {
            Path::new(w) != project
                && std::fs::read_to_string(Path::new(w).join("a.txt"))
                    .is_ok_and(|t| t.contains("q8w7"))
        });
    assert!(kept, "{list}");
}

/// Runs a one-task plan whose agent does `work` (a shell script) in a
/// repository; the end, and the project.
#[cfg(unix)]
fn one_edit(dir: &Path, work: &str) -> (RunView, PathBuf) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    stand_in(&bin, "claude", &["task t1 "]);
    std::fs::write(
        bin.join("answers/claude-task t1 "),
        claude_result("done", false),
    )
    .expect("w");
    script(&bin.join("do-claude-task t1 "), work);
    let ctx = context(dir, config(""), Arc::new(StandIns { bin }), false);
    let project = ctx.project.clone();
    repository(&project, &[("a.txt", "a\n")]);
    let h = Harness::start(ctx).expect("start");
    let plan: Plan =
        serde_json::from_value(serde_json::json!({"goal": "g", "summary": "s", "tasks": [
        {"id": "t1", "kind": "coding", "title": "a", "prompt": "one"}]}))
        .expect("plan");
    h.load(plan).expect("load");
    h.run();
    let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
    (v, project)
}

/// An agent that commits its work itself has done it all the same.
#[cfg(unix)]
#[test]
fn work_the_agent_committed_itself_is_merged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (v, project) = one_edit(
        dir.path(),
        "echo b >> a.txt; git -c user.name=A -c user.email=a@b.test commit -qam mine\n",
    );
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    let branch = v.worktree.expect("worktree").branch;
    assert_eq!(
        git(&project, &["show", &format!("{branch}:a.txt")]),
        "a\nb\n"
    );
}

/// Whatever stops the merge, the work stays where it is.
#[cfg(unix)]
#[test]
fn work_that_cannot_be_merged_stays() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (v, project) = one_edit(
        dir.path(),
        "echo other > other.txt; mkdir web; cd web; git init -q -b main; echo 1 > app.js; git add -A; \
         git -c user.name=A -c user.email=a@b.test commit -qm app\n",
    );
    assert_eq!(v.phase, Phase::Finished { failed: 1 }, "{:#?}", v.tasks);
    let why = v.tasks[0].result.clone().expect("why");
    assert!(why.contains("Delete web/.git"), "{why}");
    let list = git(&project, &["worktree", "list", "--porcelain"]);
    let kept = list
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .find(|w| Path::new(w).join("web/app.js").exists())
        .unwrap_or_else(|| panic!("{list}"));
    assert!(Path::new(kept).join("other.txt").exists());
}

/// One attempt with a stand-in that prints `lines`, then does `after`.
#[cfg(unix)]
fn attempt(
    kind: BackendKind,
    lines: &str,
    after: &str,
    timeout: Duration,
    project: &Path,
) -> termos_harness::backends::Outcome {
    use termos_harness::{backends, route};
    let dir = tempfile::tempdir().expect("tempdir");
    let name = if kind == BackendKind::Claude {
        "claude"
    } else {
        "codex"
    };
    std::fs::write(dir.path().join("lines"), lines).expect("w");
    let bin = dir.path().to_owned();
    script(
        &bin.join(name),
        &format!("cat > \"$PWD/prompt\"; cat \"$(dirname \"$0\")/lines\"\n{after}\n"),
    );
    let backend = route::backends(&config(""))
        .into_iter()
        .find(|b| b.kind == kind)
        .expect("backend");
    let a = backends::Attempt {
        line: None,
        door: None,
        kept: None,
        choice: route::Choice {
            backend,
            model: None,
        },
        prompt: "do it".into(),
        writes: true,
        project: project.to_owned(),
        commands: Vec::new(),
        project_commands: Vec::new(),
        unsandboxed_commands: false,
        claude_sandbox: Default::default(),
        claude_box: termos_harness::claude_box::Wanted::default(),
        trusted: false,
        rules: None,
        resume: None,
        timeout,
    };
    let (_never, stop) = tokio::sync::watch::channel(false);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(backends::run(
            &a,
            &StandIns { bin },
            None,
            Arc::new(|_| {}),
            stop,
        ))
}

#[cfg(unix)]
#[test]
fn the_last_turn_decides_and_earlier_answers_are_kept() {
    let dir = tempfile::tempdir().expect("tempdir");
    let two = |a: (&str, bool), b: (&str, bool)| {
        let lines = claude_result(a.0, a.1) + &claude_result(b.0, b.1);
        attempt(BackendKind::Claude, &lines, "", T, dir.path())
    };
    let out = two(("a draft", false), ("the plan", false));
    assert!(out.ok);
    assert_eq!(out.text, "a draft\n\nthe plan");
    assert_eq!(out.answers, ["a draft", "the plan"]);
    // Work left in the background said nothing more.
    assert_eq!(two(("it", false), ("", false)).text, "it");
    // The reason is the last turn's, and its words are the CLI's own.
    let out = two(
        ("Added the usage limit banner.", false),
        ("API Error: 529 Overloaded", true),
    );
    assert!(!out.ok && !out.limit, "{out:?}");
    assert_eq!(out.text, "API Error: 529 Overloaded");
    let out = two(("x", false), ("You've hit your weekly limit", true));
    assert!(out.limit, "{out:?}");
}

/// What Codex reports on the way is not the end of the task.
#[cfg(unix)]
#[test]
fn a_codex_turn_that_completes_has_worked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let notice = concat!(
        r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"type":"error","message":"model rerouted: a -> b"}}"#,
        "\n"
    );
    let lines = format!("{notice}{}", codex_result("fixed"));
    let out = attempt(BackendKind::Codex, &lines, "", T, dir.path());
    assert!(out.ok, "{out:?}");
    assert_eq!(out.text, "fixed");
    let out = attempt(BackendKind::Codex, &lines, "exit 1", T, dir.path());
    assert!(!out.ok, "{out:?}");
    let out = attempt(BackendKind::Codex, notice, "", T, dir.path());
    assert!(!out.ok, "{out:?}");
}

/// A dev server left running keeps `claude -p` open after its answer.
#[cfg(unix)]
#[test]
fn an_answer_counts_when_the_time_runs_out_after_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let short = Duration::from_secs(2);
    let run = |lines: &str| attempt(BackendKind::Claude, lines, "sleep 60", short, dir.path());
    let out = run(&claude_result("all done", false));
    assert!(out.ok, "{out:?}");
    assert_eq!(out.text, "all done");
    assert!(!run("").ok);
}

/// A repository's `CLAUDE.md` can be a link to a file with keys.
#[cfg(unix)]
#[test]
fn rules_are_not_read_through_a_link_out_of_the_repository() {
    let dir = tempfile::tempdir().expect("tempdir");
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join(".claude")).expect("mkdir");
    std::fs::create_dir(project.join(".git")).expect("mkdir");
    std::fs::write(dir.path().join("secret"), "KEY=q8w7e6").expect("w");
    std::os::unix::fs::symlink("../secret", project.join("CLAUDE.md")).expect("link");
    std::fs::write(project.join(".claude/CLAUDE.md"), "Use tabs.").expect("w");
    attempt(
        BackendKind::Claude,
        &claude_result("ok", false),
        "",
        T,
        &project,
    );
    let prompt = std::fs::read_to_string(project.join("prompt")).expect("prompt");
    assert!(prompt.contains("Use tabs."), "{prompt}");
    assert!(!prompt.contains("q8w7e6"), "{prompt}");
}

/// What a review found is another turn for an API model, which costs as any
/// other does.
#[cfg(unix)]
#[test]
fn a_reviews_findings_wait_when_the_budget_is_spent() {
    let (base, bodies) = mock_provider(scripted);
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(bin.join("answers")).expect("bin");
    stand_in(&bin, "claude", &["task t2 "]);
    std::fs::write(
        bin.join("answers/claude-task t2 "),
        claude_result("It says nothing.\nFindings: 1", false),
    )
    .expect("w");
    let cfg = config(&format!(
        "[agents.providers.lab]\nkind = \"openai-compatible\"\nbase-url = \"{base}/v1\"\n\
         [agents.providers.lab.prices.\"fixture-model\"]\ninput = 1.0\noutput = 2.0\n\
         [harness]\nbudget-usd = 0.00001\nchecks = false\n\
         [harness.backends.lab]\nmodels = {{ balanced = \"fixture-model\" }}\n"
    ));
    let ctx = context(dir.path(), cfg, Arc::new(StandIns { bin }), true);
    repository(&ctx.project, &[("README", "x\n")]);
    let h = Harness::start(ctx).expect("start");
    let plan: Plan = serde_json::from_value(serde_json::json!({"goal": "g", "summary": "", "tasks": [
        {"id": "t1", "kind": "coding", "title": "a", "prompt": "x", "backend": "lab"},
        {"id": "t2", "kind": "review", "title": "b", "prompt": "y", "depends_on": ["t1"], "backend": "claude"}]}))
    .expect("plan");
    h.load(plan).expect("load");
    h.run();
    let v = wait(&h, "the run", |v| matches!(v.phase, Phase::Finished { .. }));
    assert_eq!(v.phase, Phase::Finished { failed: 0 }, "{:#?}", v.tasks);
    let sent = bodies.lock().expect("lock").clone();
    assert!(
        !sent
            .iter()
            .any(|b| b.contains("Another agent has reviewed"))
    );
    let review = v.tasks[1].result.as_deref().unwrap_or_default();
    assert!(review.contains("the plan's API budget"), "{review}");
}
