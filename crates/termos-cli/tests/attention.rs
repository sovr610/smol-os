// SPDX-License-Identifier: GPL-3.0-or-later
//! Agent attention and resume (M12b, D-115, D-116) with the real binary:
//! hooks registered in each CLI's settings, a hook's event marking its
//! pane, `tos read --command` reading a shell's last command, and an
//! agent window continuing its conversation.

mod common;

use std::path::Path;
use std::time::Duration;

const T: Duration = Duration::from_secs(30);

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// `termos ARGS` with the test's folder as home on every platform
/// (Windows finds the CLIs' folders through `USERPROFILE`, not `HOME`).
fn run_home(env: &common::Env, args: &[&str]) -> std::process::Output {
    env.command_in(env.path(), args)
        .env("USERPROFILE", env.path())
        .output()
        .expect("termos runs")
}

#[test]
fn hooks_are_added_to_every_cli_and_taken_out() {
    let env = common::Env::new("");
    let out = run_home(&env, &["agent", "hooks"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let home = env.path();
    let claude = home.join(".claude/settings.json");
    let codex = home.join(".codex/hooks.json");
    let gemini = home.join(".gemini/settings.json");
    for (file, cli) in [(&claude, "claude"), (&codex, "codex"), (&gemini, "gemini")] {
        let t = read(file);
        assert!(
            t.contains(&format!("agent event --cli {cli}")),
            "{}: {t}",
            file.display()
        );
    }
    assert!(read(&claude).contains("PermissionRequest") && read(&claude).contains("\"Stop\""));
    assert!(read(&gemini).contains("AfterAgent"));
    assert!(
        text.contains("Codex asks you to trust new or changed hooks"),
        "{text}"
    );
    // Again: nothing to change.
    let again = run_home(&env, &["agent", "hooks", "claude"]);
    assert!(String::from_utf8_lossy(&again.stdout).contains("has TermOS's hooks"));
    // Out again, the files' other settings kept.
    let out = run_home(&env, &["agent", "hooks", "--remove"]);
    assert!(out.status.success());
    for file in [&claude, &codex, &gemini] {
        assert!(!read(file).contains("agent event"), "{}", file.display());
    }
}

/// What an earlier TermOS registered is brought up to date when the server
/// starts, in its place; where the user took the hooks out, none come back.
#[test]
fn older_hooks_are_renewed_when_the_server_starts() {
    let env = common::Env::new("");
    let hooks = env.path().join(".codex/hooks.json");
    let theirs = serde_json::json!({ "hooks": [{ "type": "command", "command": "say hello" }] });
    let old = serde_json::json!({ "hooks": { "PermissionRequest": [
        { "hooks": [{ "type": "command", "command": "/old/termos agent event --cli codex", "timeout": 3 }] },
        theirs,
    ]}});
    std::fs::create_dir_all(env.path().join(".codex")).expect("mkdir");
    std::fs::write(&hooks, old.to_string()).expect("write");
    std::fs::create_dir_all(env.path().join(".claude")).expect("mkdir");
    std::fs::write(env.path().join(".claude/settings.json"), "{}").expect("write");
    let mut start = env.command_in(env.path(), &["new-session", "-d"]);
    start.env("USERPROFILE", env.path());
    assert!(start.output().expect("starts").status.success());
    let now: serde_json::Value = serde_json::from_str(&read(&hooks)).expect("json");
    let groups = &now["hooks"]["PermissionRequest"];
    assert_eq!(groups[1], theirs, "in its place");
    let ours = &groups[0]["hooks"][0];
    let command = ours["command"].as_str().expect("a command");
    assert!(
        command.ends_with("agent event --cli codex waits"),
        "{command}"
    );
    assert_eq!(ours["timeout"], 600);
    assert_eq!(read(&env.path().join(".claude/settings.json")), "{}");

    // Those of another TermOS that is there stay, or two that start in turn
    // would change them each time.
    let env = common::Env::new("");
    let hooks = env.path().join(".codex/hooks.json");
    let another = env.path().join("another-termos");
    std::fs::write(&another, "").expect("write");
    let another = another.display().to_string().replace('\\', "/");
    let theirs = old
        .to_string()
        .replace("/old/termos", &format!("\\\"{another}\\\""));
    std::fs::create_dir_all(env.path().join(".codex")).expect("mkdir");
    std::fs::write(&hooks, &theirs).expect("write");
    let mut start = env.command_in(env.path(), &["new-session", "-d"]);
    start.env("USERPROFILE", env.path());
    assert!(start.output().expect("starts").status.success());
    assert_eq!(read(&hooks), theirs);
}

/// `Interrupt` is only for a Claude Code that knows it: not in settings
/// that one the user installed reads too, whichever account shares them.
#[cfg(unix)]
#[test]
fn the_interrupt_hook_stays_out_of_shared_settings() {
    let env = common::Env::new("");
    let ours = env.paths().data_dir.join("agents/claude");
    std::fs::create_dir_all(ours.join("2.1.352")).expect("mkdir");
    std::fs::write(ours.join("2.1.352/claude"), "#!/bin/sh\n").expect("write");
    std::fs::write(ours.join("current"), "2.1.352\n").expect("write");
    let theirs = env.path().join("theirs");
    std::fs::create_dir_all(&theirs).expect("mkdir");
    let settings = env.path().join(".claude/settings.json");
    let run = |path: &Path, args: &[&str]| {
        let out = env
            .command_in(env.path(), args)
            .env("PATH", path)
            .output()
            .expect("termos runs");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // TermOS's alone: it gets the hook.
    run(&theirs, &["agent", "hooks", "claude"]);
    assert!(read(&settings).contains("\"Interrupt\""));
    // Another one on the PATH (never started here).
    std::fs::write(theirs.join("claude"), "#!/bin/sh\nexit 1\n").expect("write");
    run(&theirs, &["agent", "hooks", "claude"]);
    assert!(!read(&settings).contains("\"Interrupt\""));
    run(
        &theirs,
        &["account", "add", "claude", "work", "--no-sign-in"],
    );
    assert!(!read(&settings).contains("\"Interrupt\""));
    let again = run(&theirs, &["agent", "hooks", "claude"]);
    assert!(!again.contains("added"), "settled: {again}");
}

/// Outside TermOS a hook does nothing, quietly and successfully.
#[test]
fn a_hook_outside_termos_does_nothing() {
    let env = common::Env::new("");
    let mut cmd = env.command_in(env.path(), &["agent", "event", "--cli", "claude"]);
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn");
    {
        use std::io::Write as _;
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(br#"{"hook_event_name":"Stop"}"#)
            .expect("write");
    }
    let out = child.wait_with_output().expect("waits");
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

/// A stand-in for Claude Code: it tells of `event` through its hook, waits
/// for a line and ends without a word.
#[cfg(unix)]
fn stand_in(event: &str) -> String {
    format!(
        "#!/bin/sh\nprintf '%s' '{{\"hook_event_name\":\"{event}\",\"tool_name\":\"Bash\",\"session_id\":\"s1\"}}' | '{}' agent event --cli claude\necho \"told\"\nread line\n",
        env!("CARGO_BIN_EXE_termos")
    )
}

/// A session Claude Code runs in the background has the environment, and so
/// the pane, of whoever started its service: that pane is not marked.
#[cfg(unix)]
#[test]
fn a_background_session_marks_no_pane() {
    let env = common::Env::new("");
    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    let agent = env.path().join("asks");
    common::write_script(&agent, &stand_in("PermissionRequest"));
    let listed = || {
        let out = env.run(&["msg", "agents.list"]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    for kind in ["CLAUDE_JOB_DIR=/tmp/job", "CLAUDE_CODE_SESSION_KIND=bg"] {
        t.send(format!("{kind} {}\r", agent.display()).as_bytes());
        t.wait_for("the hook", T, |s| s.contains("told"));
        assert_eq!(listed().trim(), "[]");
        t.send(b"\rclear\r");
        t.wait_for("a clean screen", T, |s| !s.contains("told"));
    }
    // The same session in the pane.
    t.send(format!("{}\r", agent.display()).as_bytes());
    t.wait_for("the agent's mark", T, |s| s.contains("\u{25cf} needs you"));
    let agents = listed();
    assert!(
        agents.contains("\"asking\"") && agents.contains("\"claude\""),
        "{agents}"
    );
    assert!(
        !agents.contains("Bash") && !agents.contains("s1"),
        "{agents}"
    );
    // It ends without a word: its question goes with it.
    t.send(b"\r");
    t.wait_for("the mark to go", T, |s| !s.contains("\u{25cf} needs you"));
    let end = std::time::Instant::now() + T;
    while listed().trim() != "[]" {
        assert!(
            std::time::Instant::now() < end,
            "still listed: {}",
            listed()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A server that does not answer holds an agent up for a second, not for
/// ever.
#[cfg(unix)]
#[test]
fn a_hook_does_not_wait_for_a_server_that_hangs() {
    use std::io::Write as _;
    let env = common::Env::new("");
    let socket = env.path().join("hangs.sock");
    // It takes the connection and never says a word.
    let _hangs = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let start = std::time::Instant::now();
    let mut child = env
        .command_in(env.path(), &["agent", "event", "--cli", "claude"])
        .env("TERMOS", format!("{},1,$1", socket.display()))
        .env("TERMOS_PANE", "1")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin
        .write_all(br#"{"hook_event_name":"PermissionRequest","session_id":"s1"}"#)
        .expect("write");
    drop(stdin);
    assert!(child.wait().expect("waits").success());
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
}

/// A hook in a pane marks it: the toast, the tab's badge; typing into the
/// pane answers it.
#[test]
fn a_hooks_event_marks_its_pane_until_answered() {
    let env = common::Env::new("[notifications]\nsystem = false\n");
    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    #[cfg(windows)]
    t.send(
        format!(
            "echo {{\"hook_event_name\":\"PermissionRequest\",\"tool_name\":\"Bash\",\"session_id\":\"s1\"}} | \"{}\" agent event --cli claude\r",
            env!("CARGO_BIN_EXE_termos")
        )
        .as_bytes(),
    );
    #[cfg(unix)]
    {
        let agent = env.path().join("asks");
        common::write_script(&agent, &stand_in("PermissionRequest"));
        t.send(format!("{}\r", agent.display()).as_bytes());
    }
    let screen = t.wait_for("the agent's mark", T, |s| s.contains("\u{25cf} needs you"));
    let tabs = screen.lines().last().unwrap_or_default().to_owned();
    assert!(tabs.contains('\u{25cf}'), "{tabs}");
    // An answer clears it.
    t.send(b"\r");
    t.wait_for("the mark to go", T, |s| !s.contains("\u{25cf} needs you"));
}

/// `tos read --command` gives a pane's last command, its output and
/// status (bash 4.4 or later marks them with TermOS's integration).
#[cfg(unix)]
#[test]
fn tos_reads_the_last_command() {
    let Some(bash) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("bash"))
        .find(|p| p.is_file())
    else {
        eprintln!("skipped: no bash");
        return;
    };
    let v = std::process::Command::new(&bash)
        .args(["-c", "echo $((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1]))"])
        .output()
        .expect("bash");
    if String::from_utf8_lossy(&v.stdout)
        .trim()
        .parse::<u32>()
        .unwrap_or(0)
        < 404
    {
        eprintln!("skipped: bash older than 4.4");
        return;
    }
    let env = common::Env::new(&format!(
        "[shell]\nprogram = {:?}\n",
        bash.display().to_string()
    ));
    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    // What is typed before the prompt stands on its line too, and leaves no
    // room for the mark.
    t.wait_for("the prompt", T, |s| {
        s.lines().any(|l| l.trim_end().ends_with(['$', '#']))
    });
    t.send(b"echo alpha; echo beta; false\r");
    // The failed mark: the command has ended, not only been typed.
    t.wait_for("the command", T, |s| s.contains("\u{2717} 1"));
    t.send(b"tos read --command\r");
    let screen = t.wait_for("tos's answer", T, |s| s.contains("[exit status 1]"));
    let text = screen.replace(' ', "");
    assert!(
        text.contains("$echoalpha;echobeta;false\nalpha\nbeta\n[exitstatus1]"),
        "{screen}"
    );
}

/// An agent window restored after a restart continues its conversation:
/// the one its hooks reported, when it is still there.
#[cfg(unix)]
#[test]
fn an_agent_window_continues_its_conversation() {
    let bin = tempfile::tempdir().expect("tempdir");
    common::write_script(
        &bin.path().join("claude"),
        "#!/bin/sh\necho \"claude got: $*\"\n",
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = common::Env::with_vars(
        "[agents.external.claude]\nsandbox = false\n",
        vec![("PATH", path.into())],
    );
    let work = env.path().join("work");
    std::fs::create_dir_all(&work).expect("mkdir");
    let work = work.canonicalize().expect("real path");
    let folder = env
        .path()
        .join(".claude/projects")
        .join(termos_devkit::conversations::project_folder(&work));
    std::fs::create_dir_all(&folder).expect("mkdir");
    std::fs::write(folder.join("older.jsonl"), "{}\n").expect("write");
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(folder.join("newest.jsonl"), "{}\n").expect("write");
    let run = |args: &[&str]| {
        let out = env.run_in(&work, args);
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    // The one reported.
    let text = run(&[
        "agent",
        "external",
        "--resume",
        "--conversation",
        "older",
        "claude",
    ]);
    assert!(
        text.contains(&format!(
            "claude got: --resume {}",
            folder.join("older.jsonl").display()
        )),
        "{text}"
    );
    // Gone: the folder's latest.
    let text = run(&[
        "agent",
        "external",
        "--resume",
        "--conversation",
        "gone",
        "claude",
    ]);
    assert!(text.contains("newest.jsonl"), "{text}");
    // The window added TermOS's hooks to the account.
    assert!(read(&env.path().join(".claude/settings.json")).contains("agent event --cli claude"));
}

/// `[agents] claude-lsp`: a Claude Code window gets the language servers
/// TermOS installed, in projects where the user said yes (D-134).
#[cfg(unix)]
#[test]
fn claude_code_gets_the_language_servers_once_allowed() {
    let bin = tempfile::tempdir().expect("tempdir");
    common::write_script(
        &bin.path().join("claude"),
        "#!/bin/sh\necho \"claude got: $*\"\nsleep 1\n",
    );
    // Not mise: says what it has installed.
    let mise = bin.path().join("mise");
    common::write_script(
        &mise,
        "#!/bin/sh\ncase \"$1\" in\n--version) echo '2026.10.14';;\n\
         ls) echo '{\"node\": [{\"version\": \"24.1.0\", \"install_path\": \"/m/n\", \"active\": true}], \"npm:@vtsls/language-server\": [{\"version\": \"0.3.0\", \"install_path\": \"/m/v\"}]}';;\n\
         esac\n",
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = common::Env::with_vars(
        "[agents]\nclaude-lsp = true\n[agents.external.claude]\nsandbox = false\n",
        vec![("PATH", path.into()), ("TERMOS_MISE", mise)],
    );
    let work = env.path().join("work");
    std::fs::create_dir_all(work.join(".git")).expect("mkdir");
    std::fs::write(work.join("package.json"), "{}").expect("write");
    let args = ["agent", "external", "claude"];
    let text = |out: std::process::Output| String::from_utf8_lossy(&out.stdout).into_owned();
    // Nobody to ask: without them.
    let got = text(env.run_in(&work, &args));
    assert!(
        got.contains("claude got:") && !got.contains("--plugin-dir"),
        "{got}"
    );
    // Asked on a terminal, once.
    let t = common::Termos::start_in(std::sync::Arc::clone(&env));
    t.wait_ready();
    let exe = env!("CARGO_BIN_EXE_termos");
    t.send(format!("cd '{}' && '{exe}' agent external claude\r", work.display()).as_bytes());
    let screen = t.wait_for("the question", T, |s| s.contains("Start them here?"));
    assert!(screen.contains("vtsls"), "{screen}");
    t.send(b"y\r");
    t.wait_for("Claude Code", T, |s| {
        s.contains("claude got: --plugin-dir=")
    });
    let got = text(env.run_in(&work, &args));
    let dir = got
        .split("--plugin-dir=")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or_else(|| panic!("{got}"));
    let plugin = read(&Path::new(dir).join(".claude-plugin/plugin.json"));
    assert!(
        plugin.contains("\"vtsls\"") && plugin.contains("\".tsx\""),
        "{plugin}"
    );
    // `termos trust` shows that answer and changes it, both ways, also
    // where the repository brings nothing of its own.
    let trust = |arg: &[&str]| text(env.run_in(&work, &[&["trust"], arg].concat()));
    assert!(trust(&[]).contains("they may start here"));
    assert!(trust(&["--no"]).contains("they do not start here"));
    assert!(trust(&["--list"]).contains("(language servers: no)"));
    assert!(!text(env.run_in(&work, &args)).contains("--plugin-dir"));
    assert!(trust(&["--yes"]).contains("they may start here"));
    assert!(text(env.run_in(&work, &args)).contains("--plugin-dir"));
    // A thing that changed since is not "trusted" in the list.
    std::fs::create_dir_all(work.join(".claude")).expect("mkdir");
    let hook = |command: &str| {
        let text = format!(
            r#"{{"hooks": {{"SessionStart": [{{"hooks": [{{"type": "command", "command": "{command}"}}]}}]}}}}"#
        );
        std::fs::write(work.join(".claude/settings.json"), text).expect("write");
    };
    hook("./one.sh");
    trust(&["--yes"]);
    assert!(trust(&["--list"]).starts_with("trusted"));
    hook("./two.sh");
    assert!(trust(&["--list"]).starts_with("changed"));
    trust(&["--no"]);
    assert!(trust(&["--list"]).starts_with("not trusted"));
}
