// SPDX-License-Identifier: GPL-3.0-or-later
//! A plan with the real Claude Code or Codex: told something while it works,
//! asking, and answered (D-176). Started by `.github/scripts/live-plan.py`, which
//! plays the model; never by itself, and never with an account.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use termos_ai::agent::SecretSlot;
use termos_core::agents::{Agents, Answer, Kind};
use termos_core::config::Config;
use termos_core::config::agents::SecretStoreKind;
use termos_core::config::harness::BackendKind;
use termos_core::paths::Paths;
use termos_harness::backends::{ApiContext, Program, Programs};
use termos_harness::plan::Plan;
use termos_harness::queue::Plans;
use termos_harness::runner::{Context, Harness, Phase, RunView, TaskState};

const T: Duration = Duration::from_secs(120);

struct Real(BackendKind, Program);

impl Programs for Real {
    fn cli(&self, kind: BackendKind, _: Option<&str>) -> Result<Program, String> {
        (kind == self.0)
            .then(|| self.1.clone())
            .ok_or("not this one".into())
    }
}

fn of(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn log(v: &RunView) -> String {
    v.tasks[0]
        .log
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn until(h: &Harness, what: &str, ok: impl Fn(&RunView) -> bool) -> RunView {
    let start = Instant::now();
    loop {
        let v = h.view.lock().expect("view").clone();
        if ok(&v) {
            return v;
        }
        let over = matches!(v.phase, Phase::Finished { .. } | Phase::Failed(_));
        assert!(
            !over && start.elapsed() < T,
            "waiting for {what}: {:?}\n{}\n{:#?}",
            v.phase,
            log(&v),
            v.tasks[0]
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A plan of one task for the real one.
struct One {
    h: Harness,
    list: Agents,
    project: PathBuf,
    /// Codex's settings, and what was in them.
    settings: PathBuf,
    before: String,
}

fn begins(plans: bool) -> One {
    let who = of("REAL_CLI");
    let (claude, port, python) = (who == "claude", of("REAL_PORT"), of("REAL_PYTHON"));
    // It says where, so that what the CLI keeps can be looked at.
    let top = PathBuf::from(of("REAL_WORK"));
    let at = |n: &str| top.join(n);
    let (project, account) = (at("project"), at("account"));
    for d in [&project, &account] {
        std::fs::create_dir_all(d).expect("mkdir");
    }
    let git = std::process::Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(&project)
        .status();
    assert!(git.expect("git").success());
    let wait = "import sys, time\ntime.sleep(float(sys.argv[1]))\nopen('waited-' + sys.argv[1], 'w').write('x')\n";
    std::fs::write(project.join("wait.py"), wait).expect("write");
    let env = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    let settings = account.join("config.toml");
    let env = if claude {
        vec![
            env("CLAUDE_CONFIG_DIR", &account.display().to_string()),
            env("ANTHROPIC_BASE_URL", &format!("http://127.0.0.1:{port}")),
            // Only who is signed in with a plan has a limit that resets. This
            // is no sign-in, and leads nowhere but to the model here.
            match plans {
                true => env("CLAUDE_CODE_OAUTH_TOKEN", "fixture-token"),
                false => env("ANTHROPIC_API_KEY", "fixture-key"),
            },
            env("HTTPS_PROXY", "http://127.0.0.1:9"),
            env("NO_PROXY", "127.0.0.1,localhost"),
            env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            // At a limit it would try again for minutes.
            env("CLAUDE_CODE_MAX_RETRIES", "0"),
        ]
    } else {
        let text = format!(
            "model = \"fixture-model\"\nmodel_provider = \"fixture\"\n[model_providers.fixture]\nname = \"fixture\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nwire_api = \"responses\"\n"
        );
        std::fs::write(&settings, text).expect("write");
        vec![env("CODEX_HOME", &account.display().to_string())]
    };
    let before = std::fs::read_to_string(&settings).unwrap_or_default();
    let paths = Paths {
        config_dir: at("c"),
        state_dir: at("s"),
        runtime_dir: at("r"),
        data_dir: at("d"),
    };
    let config = format!(
        "[harness]\norder = [{who:?}]\nfallback = false\nworktrees = false\nclaude-sandbox = \"off\"\nallow-commands = [\"{python} wait.py 5\", \"{python} wait.py 1\"]\n"
    );
    let config = Config::parse(&config, Path::new("config.toml")).expect("config");
    let list = Agents::default();
    let kind = if claude {
        BackendKind::Claude
    } else {
        BackendKind::Codex
    };
    let program = Program {
        path: of("REAL_PATH").into(),
        env,
        ..Program::default()
    };
    let ctx = Context {
        api: Some(ApiContext {
            agents: config.agents.clone(),
            secrets: Arc::new(SecretSlot::new(SecretStoreKind::File, at("secrets"))),
            paths: paths.clone(),
            helper: Some(of("REAL_HELPER").into()),
            config_file: None,
            home: None,
            record_dir: None,
            journal: None,
        }),
        config,
        programs: Arc::new(Real(kind, program)),
        state_dir: paths.state_dir.clone(),
        data_dir: Some(paths.data_dir.clone()),
        sandbox: None,
        list: Some(list.clone()),
        plans: plans.then(|| Plans::new(&paths.state_dir)),
        journal: None,
        project: project.clone(),
    };
    let h = Harness::start(ctx).expect("start");
    let plan: Plan = serde_json::from_value(serde_json::json!({
        "goal": "g", "summary": "s",
        "tasks": [{"id": "t1", "kind": "coding", "title": "Do it", "prompt": "Do it."}],
    }))
    .expect("plan");
    h.load(plan).expect("load");
    h.run();
    One {
        h,
        list,
        project,
        settings,
        before,
    }
}

/// Both say when the limit resets, and take up the conversation after it.
#[test]
#[ignore = "needs the real CLIs: .github/scripts/live-plan.py"]
fn a_real_one_goes_on_after_its_limit() {
    let r = begins(true);
    let paused = |v: &RunView| matches!(v.phase, Phase::Paused { .. });
    let start = Instant::now();
    // On Windows Codex asks before its first command.
    let v = loop {
        let v = r.h.view.lock().expect("view").clone();
        if paused(&v) {
            break v;
        }
        let over = matches!(v.phase, Phase::Finished { .. } | Phase::Failed(_));
        assert!(!over && start.elapsed() < T, "no pause: {}", log(&v));
        for q in r.list.rows().iter().filter_map(|r| r.question.clone()) {
            let _ = r.list.answer(q.id(), Answer::Allow);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    println!("{:?}\n{}", v.phase, log(&v));
    let Phase::Paused { until, waits, .. } = v.phase else {
        unreachable!("paused");
    };
    assert!(waits && until.is_some(), "it did not say when");
    let session = v.tasks[0].begun.as_ref().and_then(|b| b.session.clone());
    assert!(session.is_some(), "no conversation to go on with");
    let over = |v: &RunView| matches!(v.phase, Phase::Finished { .. });
    let v = self::until(&r.h, "the end", over);
    println!("{}", log(&v));
    assert_eq!(v.tasks[0].state, TaskState::Done, "{:#?}", v.tasks[0]);
    assert_eq!(v.tasks[0].session, session);
    assert!(r.project.join("waited-1").exists());
}

#[test]
#[ignore = "needs the real CLIs: .github/scripts/live-plan.py"]
fn a_real_one_listens_and_asks() {
    let One {
        h,
        list,
        project,
        settings,
        before,
    } = begins(false);
    // On Windows Codex has no sandbox here, and asks before the first one, too.
    let first = |v: &RunView| log(v).contains("wait.py 5") || !v.tasks[0].asks.is_empty();
    until(&h, "its first command", first);
    h.tell("t1", "STEER to the left").expect("told");
    let mut asked = Vec::new();
    loop {
        let v = h.view.lock().expect("view").clone();
        if matches!(v.phase, Phase::Finished { .. }) {
            break;
        }
        assert!(asked.len() < 5, "{asked:?}");
        let rows = list.rows();
        let row = rows
            .iter()
            .find(|r| r.question.is_some() && matches!(r.kind, Kind::Task { .. }));
        if let Some(q) = row.and_then(|r| r.question.clone())
            && list.answer(q.id(), Answer::Allow).is_ok()
        {
            println!("it asks: {} {:?}", q.text(), q.more());
            asked.push(q.text().to_owned());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let v = until(&h, "the end", |v| matches!(v.phase, Phase::Finished { .. }));
    println!("{}", log(&v));
    assert_eq!(v.tasks[0].state, TaskState::Done, "{:#?}", v.tasks[0]);
    assert!(v.tasks[0].told[0].read, "it has not read the message");
    assert!(asked.iter().any(|a| a.contains("wait.py 0")), "{asked:?}");
    assert!(project.join("waited-5").exists() && project.join("waited-0").exists());
    assert!(!log(&v).contains("you cannot talk with it"));
    // Codex must not have written down that the project is trusted.
    assert_eq!(
        std::fs::read_to_string(&settings).unwrap_or_default(),
        before
    );
}
