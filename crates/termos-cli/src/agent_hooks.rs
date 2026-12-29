// SPDX-License-Identifier: GPL-3.0-or-later
//! The coding CLIs' hooks (D-115, D-116).
//!
//! Claude Code, Codex and Gemini CLI run a command at points of their
//! work, passing JSON that says which. TermOS registers `termos agent
//! event --cli NAME` in each account's settings for: a permission prompt
//! or question (needs you), the end of a turn (done), a prompt submitted
//! (working again), and a conversation starting or ending (its id, for
//! restoring the pane). The command tells the TermOS server which pane
//! (`$TERMOS_PANE`), waits for a second at most, and returns; outside TermOS
//! it does nothing.
//! It prints nothing and always succeeds, so it can never block or
//! change the agent's work. With one exception: the user's answer to a
//! request for a permission, given in the command center
//! ([`crate::permission`]).
//!
//! Where a turn begins and ends it also keeps the project's files, so that
//! the turn can be taken back (D-141): the agent waits for that, at most as
//! long as its hooks may take.

use std::io::{IsTerminal as _, Read as _};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde_json::{Value, json};
use termos_core::paths::Paths;
use termos_core::turns::{Moment, Turn};
use termos_devkit::accounts::Account;
use termos_devkit::cli_agents::{self as ca, HookForm, Tool};
use termos_devkit::turns::Agents;

use crate::coding_agents::{accounts, describe, env, home, say};
use crate::undo_cmd;

/// The most of a hook's JSON read.
const MAX_INPUT: u64 = 16 * 1024 * 1024;
/// The longest last message passed on whole.
const MAX_SAID: usize = 64 * 1024;
/// How long the server may take to answer: the agent waits for its hook, and
/// a server that hangs must not hang it too.
pub(crate) const ANSWER: Duration = Duration::from_secs(1);

/// What a hook reported, for the server's `agent.event`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reported {
    /// `needs-you`, `done`, `working`, `idle`, `started` or `ended`.
    pub kind: &'static str,
    pub message: String,
    pub conversation: Option<String>,
    pub cwd: Option<String>,
    /// All it said at the end of a turn, for the review of its work
    /// (D-139). Not when it is too long: half of it would mislead.
    pub said: Option<String>,
    /// Where a turn begins or ends, and the CLI's own id for it.
    pub moment: Option<Moment>,
    pub turn: Option<String>,
    /// It only reminds of a request that was told already.
    pub reminder: bool,
}

/// Where a turn begins or ends, for the undo. What a sub-agent does belongs
/// to the turn it works for.
fn moment(v: &Value, kind: &str) -> Option<Moment> {
    if text(v, "agent_id").is_some() {
        return None;
    }
    match text(v, "hook_event_name").as_deref()? {
        // Claude Code sends the report of what ran in the background as a
        // prompt. That can be long after it said that it was done.
        "UserPromptSubmit"
            if text(v, "prompt").is_some_and(|p| p.starts_with("<task-notification>")) =>
        {
            Some(Moment::GoesOn)
        }
        "UserPromptSubmit" | "BeforeAgent" => Some(Moment::Begins),
        // Not while agents work on in the background.
        "Stop" | "AfterAgent" => (kind == "done").then_some(Moment::Ends),
        "StopFailure" | "Interrupt" => Some(Moment::Ends),
        "SessionEnd" => Some(Moment::Closes),
        // A notification comes in the middle of a turn as well.
        _ => None,
    }
}

pub(crate) fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The first line of a reply, as a summary.
fn first_line(s: Option<String>) -> String {
    s.and_then(|t| {
        t.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_owned)
    })
    .unwrap_or_default()
}

/// Why Claude Code's turn ended (`StopFailure`), in words. It does not say
/// whether a 429 was the plan's limit; its own message, which follows,
/// often does.
fn failure(v: &Value) -> String {
    let what = match text(v, "error").as_deref() {
        Some("rate_limit") => "stopped: too many requests, or a limit was reached",
        Some("authentication_failed" | "oauth_org_not_allowed") => {
            "stopped: signed out (/login signs in again)"
        }
        Some("billing_error" | "account_on_hold") => "stopped: a billing problem",
        Some("server_error") => "stopped: the service is overloaded or failed",
        Some("model_not_found") => "stopped: this account does not have that model",
        Some("max_output_tokens") => "stopped: the answer was too long",
        Some("cloud_credential_error") => "stopped: the cloud provider's credentials failed",
        _ => "the turn stopped with an error",
    };
    match first_line(text(v, "last_assistant_message")) {
        said if said.is_empty() => what.to_owned(),
        said => format!("{what}: {said}"),
    }
}

/// A finished turn (`Stop`), unless work goes on that will open the next
/// one by itself. A command left running (a dev server, `tail -f`) may
/// never end: the turn is done, and the message says so.
fn finished(v: &Value) -> (&'static str, String) {
    let tasks: Vec<String> = v
        .get("background_tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| text(t, "type"))
        .collect();
    let commands = tasks
        .iter()
        .filter(|t| matches!(t.as_str(), "shell" | "monitor"))
        .count();
    if tasks.len() > commands {
        return ("working", String::new());
    }
    let said = first_line(text(v, "last_assistant_message").or_else(|| text(v, "prompt_response")));
    let still = match commands {
        0 => return ("done", said),
        1 => "1 command still runs".to_owned(),
        n => format!("{n} commands still run"),
    };
    if said.is_empty() {
        ("done", still)
    } else {
        ("done", format!("{said} ({still})"))
    }
}

/// Reads a hook's JSON as a TermOS event (`None`: one TermOS ignores).
pub(crate) fn translate(cli: &str, v: &Value) -> Option<Reported> {
    let conversation = text(v, "session_id").or_else(|| text(v, "thread-id"));
    let cwd = text(v, "cwd");
    let tool = || {
        text(v, "tool_name")
            .map(|t| format!("wants to use {t}"))
            .unwrap_or_else(|| "asks for permission".into())
    };
    let (kind, message) = match text(v, "hook_event_name").as_deref() {
        Some("PermissionRequest") => ("needs-you", tool()),
        Some("Notification") => {
            let message = text(v, "message").unwrap_or_default();
            match text(v, "notification_type").as_deref() {
                // Claude Code: these wait for an answer.
                Some(
                    "permission_prompt" | "elicitation_dialog" | "elicitation_url_dialog"
                    | "agent_needs_input",
                )
                // Gemini CLI's only kind.
                | Some("ToolPermission")
                | None => ("needs-you", message),
                Some("agent_completed") => ("done", message),
                // A reminder after the turn ended (`Stop` said so), a
                // sign-in, quota notices.
                Some(_) => return None,
            }
        }
        Some("Stop" | "AfterAgent") => finished(v),
        Some("StopFailure") => ("failed", failure(v)),
        Some("Interrupt") => ("idle", String::new()),
        Some("UserPromptSubmit" | "BeforeAgent") => ("working", String::new()),
        Some("SessionStart") => ("started", String::new()),
        Some("SessionEnd") => ("ended", String::new()),
        Some(_) => return None,
        // Codex's `notify` program: its JSON names a type instead.
        None => match text(v, "type").as_deref() {
            Some("agent-turn-complete") if cli == "codex" => {
                ("done", first_line(text(v, "last-assistant-message")))
            }
            _ => return None,
        },
    };
    let said = (kind == "done")
        .then(|| {
            text(v, "last_assistant_message")
                .or_else(|| text(v, "prompt_response"))
                .or_else(|| text(v, "last-assistant-message"))
        })
        .flatten()
        .filter(|s| s.len() <= MAX_SAID);
    // Claude Code sends this one when nobody has answered for some seconds.
    let reminder = text(v, "notification_type").is_some_and(|t| t == "permission_prompt");
    Some(Reported {
        reminder,
        moment: moment(v, kind),
        turn: text(v, "prompt_id").or_else(|| text(v, "turn_id")),
        kind,
        message: message.chars().take(500).collect(),
        conversation,
        cwd,
        said,
    })
}

/// Whether this is a session Claude Code runs in the background, or a CLI
/// that such a one started. It has the environment of whoever started Claude
/// Code's service first, and `$TERMOS_PANE` with it: that pane is not where
/// it is.
pub(crate) fn in_background(env: impl Fn(&str) -> Option<String>) -> bool {
    env("CLAUDE_JOB_DIR").is_some_and(|d| !d.is_empty())
        || env("CLAUDE_CODE_SESSION_KIND").is_some_and(|k| k == "bg")
}

/// The account `tool` runs as, or what stands in its place in a window on a
/// model on this computer (D-160): the window comes back with that model.
pub(crate) fn account_of(tool: Tool, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let set = |k: &str| env(k).filter(|v| !v.is_empty());
    let local = || {
        let model = set(crate::codex_local::MODEL_VARIABLE).filter(|_| tool == Tool::Codex)?;
        Some(format!("{}{model}", termos_core::agents::LOCAL_MODEL))
    };
    set(&crate::shim::pin_variable(tool)).or_else(local)
}

/// `termos agent event --cli NAME [waits|JSON]`: what a hook runs.
pub(crate) fn event(cli: &str, arg: Option<&str>) -> ExitCode {
    let waits = arg == Some(ca::WAITS);
    if let Err(e) = report(cli, waits, arg.filter(|_| !waits)) {
        // Never in the agent's way: the log only.
        tracing::debug!("agent event from {cli}: {e:#}");
    }
    ExitCode::SUCCESS
}

fn report(cli: &str, waits: bool, json_arg: Option<&str>) -> anyhow::Result<()> {
    let until = Instant::now() + undo_cmd::hook_time();
    let inside = crate::inside_termos().zip(crate::tos::pane_id());
    // `TERMOS_HOOK_LOG`: also write what the hook reported to that file
    // (to see a CLI's hooks reach TermOS, as CI does).
    let log = std::env::var_os("TERMOS_HOOK_LOG").map(std::path::PathBuf::from);
    if inside.is_none() && log.is_none() {
        // Not in a TermOS pane.
        return Ok(());
    }
    let input = match json_arg {
        Some(j) => j.to_owned(),
        None => {
            let stdin = std::io::stdin();
            if stdin.is_terminal() {
                return Ok(());
            }
            let mut s = String::new();
            stdin.take(MAX_INPUT).read_to_string(&mut s)?;
            s
        }
    };
    let v: Value = serde_json::from_str(&input).context("the hook's JSON")?;
    let Some(r) = translate(cli, &v) else {
        return Ok(());
    };
    if let Some(log) = log {
        use std::io::Write as _;
        // Names and ids only, never what the agent said.
        let line = json!({ "cli": cli, "kind": r.kind, "conversation": r.conversation });
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .with_context(|| format!("cannot write {}", log.display()))?;
        writeln!(f, "{line}")?;
    }
    let Some(((socket, session), pane)) = inside else {
        return Ok(());
    };
    let t = crate::Target {
        socket,
        name: String::new(),
        session: None,
    };
    let pane = (!in_background(|k| std::env::var(k).ok())).then_some(pane);
    let tool = Tool::from_name(cli);
    let account = tool.and_then(|t| account_of(t, &env));
    // Claude Code runs a hook where its shell is by then.
    let folder = std::env::var("CLAUDE_PROJECT_DIR")
        .ok()
        .filter(|_| cli == "claude")
        .or_else(|| r.cwd.clone());
    let pid = std::env::var("CLAUDE_PID").ok();
    let pid = pid
        .and_then(|p| p.parse::<u32>().ok())
        .filter(|_| cli == "claude");
    if text(&v, "hook_event_name").as_deref() == Some("PermissionRequest")
        && matches!(tool, Some(Tool::Claude | Tool::Codex))
    {
        let mut whose = json!({ "pane": pane, "cli": cli, "session": session });
        for (key, value) in [
            ("conversation", &r.conversation),
            ("account", &account),
            ("cwd", &r.cwd),
        ] {
            if let Some(value) = value {
                whose[key] = Value::from(value.as_str());
            }
        }
        if let Some(pid) = pid {
            whose["pid"] = Value::from(pid);
        }
        return crate::permission::asked(cli, waits, &v, &t, whose);
    }
    // An agent can run this too: whatever it calls itself is no name for the
    // list of turns.
    let turn = tool.and(folder).map(|f| Turn {
        who: cli.to_owned(),
        account: account.clone(),
        conversation: r.conversation.clone(),
        turn: r.turn,
        pane,
        folder: f.into(),
    });
    let mut params = json!({
        "pane": pane,
        "cli": cli,
        "kind": r.kind,
        "message": r.message,
        "session": session,
        "of_subagent": text(&v, "agent_id").is_some(),
        "reminder": r.reminder,
    });
    if let Some(pid) = pid {
        params["pid"] = Value::from(pid);
    }
    if let Some(c) = r.conversation {
        params["conversation"] = Value::from(c);
    }
    if let Some(a) = account {
        params["account"] = Value::from(a);
    }
    if let Some(d) = r.cwd {
        params["cwd"] = Value::from(d);
    }
    if let Some(s) = r.said {
        params["said"] = Value::from(s);
    }
    // Without a pane there is nothing to mark, but what it asked can be over.
    let told = match crate::call_within(&t, "agent.event", Some(params), ANSWER) {
        // A server that still runs an older TermOS wants a pane here.
        Err(_) if pane.is_none() => crate::call_within(&t, "agent.running", None, ANSWER),
        told => told,
    };
    let answer = match (told, r.moment) {
        (Ok(a), _) => a,
        // Its window is gone already. What it began ends all the same.
        (Err(e), Some(Moment::Ends | Moment::Closes)) => {
            tracing::debug!("agent event from {cli}: {e:#}");
            Value::Null
        }
        (Err(e), _) => return Err(e),
    };
    let Some(turn) = turn else {
        return Ok(());
    };
    // The server knows the settings.
    let undo = answer["undo"].as_bool().unwrap_or(false);
    let days = answer["undo_days"]
        .as_u64()
        .and_then(|d| u16::try_from(d).ok());
    let state = Paths::detect().state_dir;
    let Some(moment) = r.moment else {
        if undo && r.kind == "started" {
            undo_cmd::warm_up(&state, &turn.folder, until)?;
        }
        return Ok(());
    };
    let server = t.socket.display().to_string();
    let here = undo_cmd::Here {
        undo,
        server: server.clone(),
        // Of another server nothing is known, and there is no time to ask.
        ask: std::sync::Arc::new(move |s| {
            if s == server {
                undo_cmd::agents_in(&answer)
            } else {
                Agents::Unknown
            }
        }),
    };
    let done = undo_cmd::note(&state, &turn, moment, &here, until);
    if let Err(e) = &done {
        let why = json!({ "cli": cli, "pane": pane, "why": format!("{e:#}") });
        // The server's log is where the user looks.
        let _ = crate::call_within(&t, "agent.not-kept", Some(why), ANSWER);
    }
    if let (Some(days), Moment::Ends | Moment::Closes) = (days, moment) {
        undo_cmd::clean_soon(&state, days);
    }
    done
}

/// The hooks file of `account`. An account's settings may be a link to
/// the main ones (D-097): the file it points to, so the link stays.
fn file_of(account: &Account) -> Option<std::path::PathBuf> {
    let file = account
        .home(&env, home().as_deref())
        .map(|d| d.join(ca::hooks_file(account.tool)))?;
    Some(std::fs::canonicalize(&file).unwrap_or(file))
}

fn read(file: &Path) -> anyhow::Result<String> {
    match std::fs::read_to_string(file) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", file.display())),
    }
}

/// Writes `file` through a temporary file beside it.
fn write(file: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("json.termos-{}", std::process::id()));
    std::fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Ok(meta) = std::fs::metadata(file) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, file).with_context(|| format!("cannot replace {}", file.display()))
}

/// What every Claude Code that reads `account`'s settings (`file`) knows: an
/// older one warns at each start about a hook it does not know, and runs a
/// program without the arguments it does not read. TermOS's own says its
/// version; the default account's settings, which other accounts can share by
/// a link, are also read by one the user installed.
fn form_for(account: &Account, file: &Path) -> HookForm {
    if account.tool != Tool::Claude {
        return HookForm::default();
    }
    let data = Paths::detect().data_dir;
    let ours = ca::installed(&data, Tool::Claude);
    let theirs = termos_devkit::accounts::default_home(Tool::Claude, &env, home().as_deref())
        .map(|d| d.join(ca::hooks_file(Tool::Claude)));
    let shared = account.is_default()
        || theirs.is_some_and(|t| std::fs::canonicalize(&t).unwrap_or(t) == file);
    if shared && crate::shim::another_on_path(&data, Tool::Claude) {
        return HookForm::default();
    }
    ours.map(|i| HookForm::of_claude(&i.version))
        .unwrap_or_default()
}

/// Adds TermOS's hooks to `account`'s settings (replacing older ones);
/// what it did. `false` in the result: they were there already.
pub(crate) fn register(account: &Account) -> anyhow::Result<(bool, String)> {
    let termos = crate::coding_agents::termos_exe()?;
    let file = file_of(account).context("cannot find your home folder")?;
    let before = read(&file)?;
    let form = form_for(account, &file);
    if ca::hooks_registered(account.tool, &before, &termos, form) {
        return Ok((false, format!("{} has TermOS's hooks", describe(account))));
    }
    let after = ca::with_hooks(account.tool, &before, &termos, form)?;
    write(&file, &after)?;
    let mut how = format!(
        "added TermOS's hooks to {} (in {})",
        describe(account),
        file.display()
    );
    if account.tool == Tool::Codex {
        how.push_str(
            "; Codex asks you to trust new or changed hooks when it next starts, \
             and runs them only then",
        );
    }
    Ok((true, how))
}

/// Takes TermOS's hooks out of `account`'s settings.
pub(crate) fn unregister(account: &Account) -> anyhow::Result<bool> {
    let Some(file) = file_of(account) else {
        return Ok(false);
    };
    let before = read(&file)?;
    if before.is_empty() {
        return Ok(false);
    }
    let after = ca::without_hooks(account.tool, &before)?;
    if after == before {
        return Ok(false);
    }
    write(&file, &after)?;
    Ok(true)
}

/// Registers the hooks with `account` unless they are there, quietly:
/// for agent windows started before this TermOS had hooks (D-116).
pub(crate) fn ensure(config: &termos_core::config::Config, account: &Account) {
    if !config.agents.hooks.register || account.tool.by_hand() {
        return;
    }
    match register(account) {
        // What the CLI itself prints may be for a program.
        Ok((true, how)) => eprintln!("termos: {how}"),
        Ok((false, _)) => {}
        Err(e) => eprintln!(
            "termos: could not add TermOS's hooks to {}: {e:#}",
            describe(account)
        ),
    }
}

/// Brings TermOS's hooks up to date where an earlier TermOS has put them, when
/// the server starts: who types `claude` in a shell opens no agent window.
/// Where there are none it adds none, and those of another TermOS that is
/// still there stay: two that start in turn would else change them each time,
/// and Codex asks for the user's trust after each change.
pub(crate) fn refresh(paths: &Paths, config: &termos_core::config::Config) {
    if !config.agents.hooks.register {
        return;
    }
    let (Ok(all), Ok(termos)) = (accounts(paths), crate::coding_agents::termos_exe()) else {
        return;
    };
    let is_another = |p: &std::path::PathBuf| *p != termos && p.exists();
    let every = |t: &Tool| crate::codex_local::every(paths, &all, *t);
    for account in Tool::WITH_ACCOUNTS.iter().flat_map(every) {
        let has = file_of(&account).and_then(|f| read(&f).ok());
        let programs = has.map(|text| ca::hook_programs(&text)).unwrap_or_default();
        if programs.is_empty() || programs.iter().any(is_another) {
            continue;
        }
        match register(&account) {
            Ok((true, how)) => tracing::info!("{how}"),
            Ok((false, _)) => {}
            Err(e) => tracing::warn!("the hooks of {}: {e:#}", describe(&account)),
        }
    }
}

/// `termos agent hooks [--remove] [NAME]`.
pub(crate) fn command(paths: &Paths, remove: bool, name: Option<&str>) -> anyhow::Result<ExitCode> {
    let tools = match name {
        Some(n) => vec![
            Tool::from_name(n)
                .with_context(|| format!("no coding CLI named {n} (claude, codex or gemini)"))?,
        ],
        None => Tool::WITH_ACCOUNTS.to_vec(),
    };
    if tools.iter().any(|t| t.by_hand()) {
        say("Antigravity CLI tells TermOS itself how it stands: it needs no hooks");
        return Ok(ExitCode::SUCCESS);
    }
    let mut failed = false;
    for tool in tools {
        for account in crate::codex_local::every(paths, &accounts(paths)?, tool) {
            if remove {
                match unregister(&account) {
                    Ok(true) => say(&format!(
                        "removed TermOS's hooks from {}",
                        describe(&account)
                    )),
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("termos: {}: {e:#}", describe(&account));
                        failed = true;
                    }
                }
                continue;
            }
            match register(&account) {
                Ok((_, how)) => say(&how),
                Err(e) => {
                    eprintln!("termos: {}: {e:#}", describe(&account));
                    failed = true;
                }
            }
        }
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(cli: &str, j: &str) -> Option<(&'static str, String, Option<String>)> {
        let v: Value = serde_json::from_str(j).expect("json");
        translate(cli, &v).map(|r| (r.kind, r.message, r.conversation))
    }

    #[test]
    fn a_window_on_a_local_model_says_so() {
        let of = |tool, vars: &[(&str, &str)]| {
            account_of(tool, &|k| {
                let found = vars.iter().find(|(name, _)| *name == k);
                found.map(|(_, v)| (*v).to_owned())
            })
        };
        let local = ("TERMOS_LOCAL_MODEL", "org/m:q4");
        assert_eq!(of(Tool::Codex, &[local]), Some("local:org/m:q4".into()));
        // Another CLI that was started from there has nothing to do with it.
        assert_eq!(of(Tool::Claude, &[local]), None);
        let pinned = ("TERMOS_ACCOUNT_CODEX", "work");
        assert_eq!(of(Tool::Codex, &[local, pinned]), Some("work".into()));
        assert_eq!(of(Tool::Codex, &[("TERMOS_LOCAL_MODEL", "")]), None);
    }

    #[test]
    fn a_background_session_is_known_by_its_environment() {
        let bg = |name: &str, value: &str| in_background(|k| (k == name).then(|| value.to_owned()));
        assert!(bg("CLAUDE_JOB_DIR", "/jobs/1"));
        assert!(bg("CLAUDE_CODE_SESSION_KIND", "bg"));
        assert!(!bg("CLAUDE_CODE_SESSION_KIND", "interactive"));
        assert!(!bg("CLAUDE_JOB_DIR", ""));
    }

    #[test]
    fn claude_code_hooks() {
        assert_eq!(
            kind(
                "claude",
                r#"{"hook_event_name":"PermissionRequest","session_id":"s1","tool_name":"Bash","tool_input":{"command":"rm -rf x"}}"#
            ),
            Some(("needs-you", "wants to use Bash".into(), Some("s1".into())))
        );
        assert_eq!(
            kind(
                "claude",
                r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Claude needs your permission to use Bash"}"#
            ),
            Some((
                "needs-you",
                "Claude needs your permission to use Bash".into(),
                None
            ))
        );
        assert_eq!(
            kind(
                "claude",
                r#"{"hook_event_name":"Notification","notification_type":"idle_prompt","message":"waiting"}"#
            ),
            None
        );
        assert_eq!(
            kind(
                "claude",
                r#"{"hook_event_name":"Stop","session_id":"s1","last_assistant_message":"\n Done: tests pass.\nMore"}"#
            ),
            Some(("done", "Done: tests pass.".into(), Some("s1".into())))
        );
        assert_eq!(
            kind(
                "claude",
                r#"{"hook_event_name":"SessionStart","session_id":"s2","source":"resume"}"#
            ),
            Some(("started", String::new(), Some("s2".into())))
        );
        assert_eq!(
            kind(
                "claude",
                r#"{"hook_event_name":"UserPromptSubmit","prompt":"hi"}"#
            )
            .map(|k| k.0),
            Some("working")
        );
        assert_eq!(kind("claude", r#"{"hook_event_name":"PreToolUse"}"#), None);
        assert_eq!(
            kind(
                "claude",
                r#"{"hook_event_name":"Interrupt","source":"user","reason":"stop","session_id":"s1"}"#
            ),
            Some(("idle", String::new(), Some("s1".into())))
        );
    }

    /// Which reports begin and end a turn that can be taken back.
    #[test]
    fn where_a_turn_begins_and_ends() {
        let at = |cli: &str, j: Value| translate(cli, &j).and_then(|r| r.moment);
        let of = |name: &str| {
            at(
                "claude",
                json!({ "hook_event_name": name, "session_id": "s" }),
            )
        };
        for (name, m) in [
            ("UserPromptSubmit", Some(Moment::Begins)),
            ("BeforeAgent", Some(Moment::Begins)),
            ("Stop", Some(Moment::Ends)),
            ("AfterAgent", Some(Moment::Ends)),
            ("StopFailure", Some(Moment::Ends)),
            ("Interrupt", Some(Moment::Ends)),
            ("SessionEnd", Some(Moment::Closes)),
            ("SessionStart", None),
            ("PermissionRequest", None),
            ("PreToolUse", None),
        ] {
            assert_eq!(of(name), m, "{name}");
        }
        // A sub-agent's belong to the turn it works for.
        for name in ["UserPromptSubmit", "Stop", "StopFailure", "Interrupt"] {
            let j = json!({ "hook_event_name": name, "agent_id": "a1" });
            assert_eq!(at("claude", j), None, "{name}");
        }
        let prompt = |p: &str| {
            at(
                "claude",
                json!({ "hook_event_name": "UserPromptSubmit", "prompt": p }),
            )
        };
        assert_eq!(
            prompt("<task-notification>\n<task-id>b1</task-id>"),
            Some(Moment::GoesOn)
        );
        assert_eq!(prompt("what is <task-notification>?"), Some(Moment::Begins));
        let stop = |kind: &str| {
            let tasks = json!([{ "id": "1", "type": kind, "status": "running" }]);
            at(
                "claude",
                json!({ "hook_event_name": "Stop", "background_tasks": tasks }),
            )
        };
        assert_eq!(stop("subagent"), None, "it goes on when that one is done");
        assert_eq!(stop("shell"), Some(Moment::Ends));
        // Another conversation's, or in the middle of a turn.
        let done =
            json!({ "hook_event_name": "Notification", "notification_type": "agent_completed" });
        assert_eq!(translate("claude", &done).map(|r| r.kind), Some("done"));
        assert_eq!(at("claude", done), None);
        assert_eq!(at("codex", json!({ "type": "agent-turn-complete" })), None);
    }

    #[test]
    fn a_turn_that_failed_says_why() {
        let said = |error: &str, message: &str| {
            kind(
                "claude",
                &json!({"hook_event_name": "StopFailure", "error": error, "last_assistant_message": message})
                    .to_string(),
            )
            .map(|k| (k.0, k.1))
        };
        assert_eq!(
            said("authentication_failed", ""),
            Some((
                "failed",
                "stopped: signed out (/login signs in again)".into()
            ))
        );
        assert_eq!(
            said("rate_limit", "You've hit your limit · resets 3am"),
            Some((
                "failed",
                "stopped: too many requests, or a limit was reached: You've hit your limit · resets 3am".into()
            ))
        );
        assert_eq!(
            said("new_kind", ""),
            Some(("failed", "the turn stopped with an error".into()))
        );
    }

    #[test]
    fn work_in_the_background() {
        let stop = |types: &[&str]| {
            let tasks: Vec<Value> = types
                .iter()
                .map(|t| json!({"id": "1", "type": t, "status": "running"}))
                .collect();
            kind(
                "claude",
                &json!({"hook_event_name": "Stop", "last_assistant_message": "Started it.", "background_tasks": tasks})
                    .to_string(),
            )
            .map(|k| (k.0, k.1))
        };
        assert_eq!(stop(&[]), Some(("done", "Started it.".into())));
        // It wakes the agent when it ends: the turn goes on.
        assert_eq!(stop(&["subagent"]), Some(("working", String::new())));
        assert_eq!(
            stop(&["shell", "MCP task"]),
            Some(("working", String::new()))
        );
        // A dev server never does.
        assert_eq!(
            stop(&["shell"]),
            Some(("done", "Started it. (1 command still runs)".into()))
        );
        assert_eq!(
            stop(&["shell", "monitor"]),
            Some(("done", "Started it. (2 commands still run)".into()))
        );
    }

    #[test]
    fn codex_and_gemini() {
        assert_eq!(
            kind(
                "codex",
                r#"{"type":"agent-turn-complete","thread-id":"t1","last-assistant-message":"All set"}"#
            ),
            Some(("done", "All set".into(), Some("t1".into())))
        );
        assert_eq!(kind("claude", r#"{"type":"agent-turn-complete"}"#), None);
        assert_eq!(
            kind(
                "gemini",
                r#"{"hook_event_name":"Notification","notification_type":"ToolPermission","message":"Allow shell?"}"#
            )
            .map(|k| k.0),
            Some("needs-you")
        );
        assert_eq!(
            kind(
                "gemini",
                r#"{"hook_event_name":"AfterAgent","prompt_response":"Fixed it"}"#
            ),
            Some(("done", "Fixed it".into(), None))
        );
    }
}
