// SPDX-License-Identifier: GPL-3.0-or-later
//! Plans run by stand-in CLIs on a small `make` project, for the tests about
//! its checks and its setup.
#![cfg(unix)]
#![allow(dead_code, unreachable_pub)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use termos_core::config::Config;
use termos_core::config::harness::BackendKind;
use termos_harness::backends::{Program, Programs};
use termos_harness::plan::Plan;
use termos_harness::runner::{Context, Harness, Phase, RunView};

pub const T: Duration = Duration::from_secs(60);

/// The CLIs in a folder. The account in use is what its file `account` says.
struct StandIns(PathBuf);

impl Programs for StandIns {
    fn cli(&self, kind: BackendKind, account: Option<&str>) -> Result<Program, String> {
        let name = match kind {
            BackendKind::Claude => "claude",
            BackendKind::Codex => "codex",
            BackendKind::Api => return Err("not a CLI".into()),
        };
        let path = self.0.join(name);
        if !path.exists() {
            return Err(format!("{name} is not installed"));
        }
        let in_use = std::fs::read_to_string(self.0.join("account")).unwrap_or_default();
        let account = account.map_or_else(|| in_use.trim().to_owned(), str::to_owned);
        Ok(Program {
            path,
            env: vec![("STAND_IN_ACCOUNT".into(), account.clone())],
            account: Some(account),
            // Too old for its sandbox and to be talked with, and nobody has to
            // ask it.
            version: Some(
                if name == "claude" {
                    "2.1.100"
                } else {
                    "0.100.0"
                }
                .into(),
            ),
            ..Program::default()
        })
    }
}

pub fn stand_ins(bin: PathBuf) -> Arc<dyn Programs> {
    Arc::new(StandIns(bin))
}

pub fn git(dir: &Path, args: &[&str]) -> String {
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

pub fn script(path: &Path, body: &str) {
    // As in runner.rs: written by a shell, so that no other test's child
    // holds it open.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("sh");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("#!/bin/sh\n{body}").as_bytes())
        .expect("write");
    assert!(child.wait().expect("sh").success());
}

/// The tests of the project: each file in `cases/` that says "bad" is a
/// failing test of that name.
const MAKEFILE: &str = "test:\n\t@sh test.sh\n";
const TESTS: &str = "touch left-by-the-tests\n\
    bad=0; n=0\n\
    echo 'TAP version 13'\n\
    for f in cases/*; do\n\
      n=$((n + 1))\n\
      if grep -q bad \"$f\"; then echo \"not ok $n - ${f#cases/}\"; bad=1; else echo \"ok $n - ${f#cases/}\"; fi\n\
    done\n\
    echo \"1..$n\"\n\
    exit $bad\n";

pub struct Fixture {
    _dir: tempfile::TempDir,
    pub bin: PathBuf,
    pub project: PathBuf,
    pub ctx: Context,
}

/// `claude` and `codex` run `$bin/do`, with `$task` (`t1`), `$round` (how
/// often they were asked for that task) and `$prompt`; what that prints is
/// the answer (`LIMIT`: the plan's limit is reached, which resets when `$bin/resets`
/// says). Each turn uses 15
/// tokens; `codex` says the sum of its conversation, as the real one does.
pub fn fixture(work: &str, files: &[(&str, &str)], config: &str) -> Fixture {
    fixture_in(&std::env::temp_dir(), work, files, config)
}

/// [`fixture`] in a folder in `parent`. (The sandbox has a `/tmp` of its own.)
pub fn fixture_in(parent: &Path, work: &str, files: &[(&str, &str)], config: &str) -> Fixture {
    let dir = tempfile::tempdir_in(parent).expect("tempdir");
    let bin = dir.path().join("bin");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&bin).expect("bin");
    script(&bin.join("do"), work);
    std::fs::write(bin.join("account"), "first").expect("account");
    let b = bin.display();
    for name in ["claude", "codex"] {
        script(
            &bin.join(name),
            &format!(
                r#"prompt="$(cat)"
case "$*" in
*resume*) id="$(echo "$*" | sed 's/.*resume \([a-z0-9-]*\).*/\1/')"; task="${{id#s-}}";;
*) task="$(printf '%s' "$prompt" | sed -n 's/^This is task \([a-z0-9]*\) .*/\1/p' | head -1)"; rm -f "{b}/$task-turns";;
esac
echo x >> "{b}/$task-rounds"
echo x >> "{b}/$task-turns"
round=$(wc -l < "{b}/$task-rounds" | tr -d ' ')
turns=$(wc -l < "{b}/$task-turns" | tr -d ' ')
echo "{name} $task $round $STAND_IN_ACCOUNT $*" >> "{b}/calls"
printf '%s' "$prompt" > "{b}/prompt-$task-$round"
export task round prompt
if [ {name} = claude ]; then printf '{{"type":"system","subtype":"init","session_id":"s-%s","model":"fixture"}}\n' "$task"; fi
said="$({b}/do | tr '\n' '~' | sed 's/~/\\n/g')"
if [ "$said" = 'LIMIT\n' ]; then
[ -f "{b}/resets" ] && printf '{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":%s}}}}\n' "$(cat "{b}/resets")"
printf '{{"type":"result","subtype":"error_during_execution","is_error":true,"result":"Claude AI usage limit reached|1800000000"}}\n'
exit 1
elif [ {name} = claude ]; then
printf '{{"type":"result","subtype":"success","is_error":false,"result":"%s","session_id":"s-%s","usage":{{"input_tokens":10,"output_tokens":5}}}}\n' "$said" "$task"
else
printf '{{"type":"thread.started","thread_id":"s-%s"}}\n' "$task"
printf '{{"type":"item.completed","item":{{"type":"agent_message","text":"%s"}}}}\n' "$said"
printf '{{"type":"turn.completed","usage":{{"input_tokens":%s,"output_tokens":%s}}}}\n' $((10 * turns)) $((5 * turns))
fi
"#
            ),
        );
    }
    std::fs::create_dir_all(&project).expect("project");
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["config", "user.name", "Fixture"]);
    git(&project, &["config", "user.email", "fixture@example.com"]);
    git(&project, &["config", "commit.gpgsign", "false"]);
    let own = [
        ("Makefile", MAKEFILE),
        ("test.sh", TESTS),
        ("cases/first", "good\n"),
    ];
    for (name, body) in own.iter().chain(files) {
        let file = project.join(name);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, body).expect("write");
    }
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "first"]);
    let ctx = Context {
        api: None,
        config: Config::parse(config, Path::new("config.toml")).expect("config"),
        programs: Arc::new(StandIns(bin.clone())),
        state_dir: dir.path().join("state"),
        data_dir: Some(dir.path().join("data")),
        sandbox: None,
        list: None,
        plans: None,
        journal: None,
        project: project.clone(),
    };
    Fixture {
        _dir: dir,
        bin,
        project,
        ctx,
    }
}

impl Fixture {
    /// The checks may run here, as a machine without a sandbox asks.
    pub fn allow(&self) {
        let data = self.ctx.data_dir.as_deref().expect("data");
        termos_devkit::trust::unsandboxed_checks(Some(data), &self.project)
            .save(data, true)
            .expect("saved");
    }

    /// The project may run its own commands.
    pub fn trust(&self) {
        let data = self.ctx.data_dir.as_deref().expect("data");
        termos_devkit::trust::check(Some(data), &self.project)
            .save(data, true)
            .expect("trusted");
    }

    /// Runs a plan of `tasks`, and does not wait for it.
    pub fn start(&self, tasks: serde_json::Value) -> Harness {
        let h = Harness::start(self.ctx.clone()).expect("start");
        let plan: Plan = serde_json::from_value(
            serde_json::json!({"goal": "g", "summary": "s", "tasks": tasks}),
        )
        .expect("plan");
        h.load(plan).expect("load");
        h.run();
        h
    }

    /// The end of a plan of `tasks`, whose checks may run here.
    pub fn run(&self, tasks: serde_json::Value) -> RunView {
        self.allow();
        finished(&self.start(tasks))
    }

    /// What is in the audit log.
    pub fn audit(&self) -> String {
        let logs = std::fs::read_dir(self.ctx.state_dir.join("audit")).expect("audit");
        logs.flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
            .collect()
    }

    pub fn prompt(&self, task: &str, round: usize) -> String {
        std::fs::read_to_string(self.bin.join(format!("prompt-{task}-{round}"))).unwrap_or_default()
    }

    pub fn calls(&self) -> String {
        std::fs::read_to_string(self.bin.join("calls")).unwrap_or_default()
    }
}

pub fn coding(id: &str, after: &[&str]) -> serde_json::Value {
    serde_json::json!({"id": id, "kind": "coding", "title": format!("Do {id}"),
        "prompt": format!("Work on {id}."), "depends_on": after})
}

pub fn file(v: &RunView, name: &str) -> String {
    let tree = v.worktree.as_ref().expect("the plan's worktree");
    std::fs::read_to_string(tree.path.join(name)).unwrap_or_default()
}

/// Waits until the view of `h` is `ok`.
pub fn until(h: &Harness, what: &str, ok: impl Fn(&RunView) -> bool) -> RunView {
    let start = Instant::now();
    loop {
        let v = h.view.lock().expect("view").clone();
        if ok(&v) {
            return v;
        }
        assert!(start.elapsed() < T, "waiting for {what}: {v:#?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn finished(h: &Harness) -> RunView {
    until(h, "the end", |v| matches!(v.phase, Phase::Finished { .. }))
}
