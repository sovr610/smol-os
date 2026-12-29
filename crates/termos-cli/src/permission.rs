// SPDX-License-Identifier: GPL-3.0-or-later
//! The hook that Claude Code and Codex run when they ask for a permission.
//!
//! It tells the TermOS server all of what is asked (`agent.ask`), and where a
//! person could answer that in the command center, it waits for the answer and
//! gives it back in the CLI's own form. In every other case, and whenever
//! anything goes wrong, it prints nothing and succeeds: the CLI then asks as
//! it would without TermOS.
//!
//! Which requests can wait is decided here, by what the CLI says of itself:
//!
//! | Request | Its own question meanwhile | Waits |
//! | --- | --- | --- |
//! | Claude Code, its main conversation | is on the screen | until answered |
//! | Claude Code, a subagent | may come only afterwards | while nobody is at that pane |
//! | Codex, when the user decides | comes only afterwards | the same, a minute at most |
//! | the last two, in tmux in a pane | | not at all |
//! | anything else | | not at all |

use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};
use termos_core::agents::{Answer, LONGEST};
use termos_core::redact::Redactor;
use termos_core::transport::{ConnectError, Control};
use termos_core::wire::codes;

use crate::agent_hooks::{ANSWER, text};

/// How long a request waits at most. Both CLIs end the hook after ten minutes
/// (as it is registered: [`termos_devkit::cli_agents::ASKS_FOR`]), and on Windows a hook that was
/// ended can count as a no.
const CLAUDE_WAITS: Duration = Duration::from_secs(570);
/// Codex does not show its question before the hook has ended. It also runs
/// the hook for what the user has allowed for the session, which nobody would
/// be asked about.
const CODEX_WAITS: Duration = Duration::from_secs(60);
/// How much longer than the server the hook waits: a server that hangs must
/// not hold up the agent.
const GRACE: Duration = Duration::from_secs(5);

/// The end of Codex's conversation that is searched for the turn's settings.
const TAILS: [u64; 3] = [1 << 20, 8 << 20, 64 << 20];

/// What is told to an agent whose request the user turned down here.
const NO: &str = "The user said no to this in TermOS. Ask them how to go on.";

/// Who runs the CLI, from the hook's environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Session {
    /// Somebody sits in front of it. `None`: it does not say.
    pub attended: Option<bool>,
    /// Claude Code runs it in the background.
    pub background: bool,
    /// It is in tmux or the like, which a pane of TermOS once started: whether
    /// the user is there now cannot be told.
    pub in_tmux: bool,
}

impl Session {
    pub(crate) fn read(env: &dyn Fn(&str) -> Option<String>) -> Self {
        // Not documented, so an older or a newer one may not set it.
        let attended = match env("CLAUDE_CODE_SESSION_ATTENDED").as_deref() {
            Some("1") => Some(true),
            Some("0") => Some(false),
            Some(_) => None,
            None => match env("CLAUDE_CODE_ENTRYPOINT").as_deref() {
                Some("cli") => Some(true),
                Some(e) if e.starts_with("sdk") => Some(false),
                _ => None,
            },
        };
        Self {
            attended,
            background: crate::agent_hooks::in_background(env),
            in_tmux: ["TMUX", "STY", "ZELLIJ"].iter().any(|v| env(v).is_some()),
        }
    }
}

/// Who decides about Codex's requests in this turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reviewer {
    User,
    /// Codex's own automatic one.
    Automatic,
    Unknown,
}

/// How a request can wait, as the server names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hold {
    Beside,
    First,
}

/// A request, in a form a person can judge. Not for a log: it quotes what the
/// agent wrote.
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Wants {
    pub what: &'static str,
    /// In a few words, for the mark on the pane.
    pub message: String,
    /// The command, or the change: all of it.
    pub text: String,
    pub more: Vec<(String, String)>,
    pub hold: Option<Hold>,
}

/// The input of a tool: what is read is taken out, so that the rest can be
/// shown too. Nothing of it may go unseen.
struct Input(Map<String, Value>);

impl Input {
    fn text(&mut self, key: &str) -> Option<String> {
        match self.0.get(key) {
            Some(Value::String(_)) => match self.0.remove(key) {
                Some(Value::String(s)) => Some(s),
                _ => None,
            },
            _ => None,
        }
    }

    /// A switch; one that is off is not worth a line.
    fn is_on(&mut self, key: &str) -> bool {
        match self.0.get(key) {
            Some(Value::Bool(on)) => {
                let on = *on;
                self.0.remove(key);
                on
            }
            _ => false,
        }
    }

    /// What is left, a line for each. The names are the agent's words too: they
    /// must not look like TermOS's, and one like `password` says what to mask.
    fn rest(self) -> Option<String> {
        let lines: Vec<String> = self
            .0
            .into_iter()
            .map(|(name, value)| match value {
                Value::String(s) if !s.contains('\n') => format!("{name}: {s}"),
                other => format!("{name}: {other}"),
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

fn each_line(sign: char, text: &str) -> String {
    text.split('\n').map(|l| format!("{sign} {l}\n")).collect()
}

/// What a call of `tool` would do, and what else there is to know. `None`: a
/// tool TermOS does not know, or not with this input.
fn known(cli: &str, tool: &str, input: &mut Input) -> Option<(String, Vec<(String, String)>)> {
    let mut more: Vec<(String, String)> = Vec::new();
    let mut note = |label: &str, text: String| more.push((label.to_owned(), text));
    let change = |old: Option<String>, new: Option<String>| {
        let old = old.filter(|o| !o.is_empty());
        let old = old.map(|o| each_line('-', &o)).unwrap_or_default();
        old + &new.map(|n| each_line('+', &n)).unwrap_or_default()
    };
    let what = match (cli, tool) {
        (_, "Bash") | ("claude", "PowerShell") => {
            let command = input.text("command")?;
            let by_sandbox = input.text("sandbox_permissions");
            if input.is_on("dangerouslyDisableSandbox")
                || by_sandbox.is_some_and(|p| p != "use_default")
            {
                note("runs outside the sandbox", String::new());
            }
            if input.is_on("run_in_background") {
                note("runs in the background", String::new());
            }
            if let Some(d) = input.text("description") {
                // Codex asks for the network with the command again. That is
                // only a note of its own, which the model could write too.
                match d.strip_prefix("network-access ").filter(|_| cli == "codex") {
                    Some(host) => note("reaches the network, says Codex", host.to_owned()),
                    None => note("the agent calls it", d),
                }
            }
            command
        }
        ("codex", "apply_patch") => {
            note("can be written outside the sandbox too", String::new());
            input.text("command")?
        }
        ("claude", "Edit") => {
            let file = input.text("file_path")?;
            if input.is_on("replace_all") {
                note("everywhere in the file", String::new());
            }
            let (old, new) = (input.text("old_string")?, input.text("new_string")?);
            format!("edit {file}\n{}", change(Some(old), Some(new)))
        }
        ("claude", "Write") => {
            let file = input.text("file_path")?;
            let content = input.text("content")?;
            format!("write {file}\n{}", change(None, Some(content)))
        }
        ("claude", "NotebookEdit") => {
            let file = input.text("notebook_path")?;
            let source = input.text("new_source");
            format!("edit {file}\n{}", change(None, source))
        }
        ("claude", "Read") => format!("read {}", input.text("file_path")?),
        ("claude", "Glob" | "Grep") => format!("search for {}", input.text("pattern")?),
        ("claude", "WebFetch") => format!("fetch {}", input.text("url")?),
        ("claude", "WebSearch") => format!("search the web for {}", input.text("query")?),
        ("claude", _) => {
            let (server, name) = tool.strip_prefix("mcp__")?.split_once("__")?;
            // A browser's calls come one by one before any of them is made,
            // and mean nothing without the page they are for.
            let lower = server.to_lowercase();
            if ["chrome", "browser", "computer"]
                .iter()
                .any(|w| lower.contains(w))
            {
                return None;
            }
            format!("{name} (MCP server {server})")
        }
        _ => return None,
    };
    Some((what, more))
}

/// The first characters of a text that is too long to be judged here. Masked
/// first: half a key is not known as one.
fn start_of(text: &str) -> String {
    const SHOWN: usize = 2000;
    // Of more than this the mask need not know.
    let near: String = text.chars().take(8 * SHOWN).collect();
    let start: String = Redactor::new().command(&near).chars().take(SHOWN).collect();
    match text.chars().count().saturating_sub(SHOWN) {
        0 => start,
        n => format!("{start}\n… ({n} more characters)"),
    }
}

/// Reads a `PermissionRequest`. `None`: nobody has to be told of it.
pub(crate) fn wants(cli: &str, v: &Value, s: Session, reviewer: Reviewer) -> Option<Wants> {
    let tool = text(v, "tool_name").unwrap_or_default();
    let of_subagent = text(v, "agent_id").is_some();
    let mode = text(v, "permission_mode").unwrap_or_default();
    let mut hold = match cli {
        "claude" => {
            // Without somebody in front of it, it has no question: the call
            // is denied.
            if s.attended == Some(false) && !s.background {
                return None;
            }
            // In the other modes a yes can be ignored, or a safety check has
            // asked for the person.
            let asks = matches!(mode.as_str(), "default" | "acceptEdits" | "plan");
            let hold = if of_subagent {
                Hold::First
            } else {
                Hold::Beside
            };
            (asks && (s.background || s.attended == Some(true))).then_some(hold)
        }
        _ => match reviewer {
            Reviewer::Automatic => return None,
            Reviewer::User if mode == "default" => Some(Hold::First),
            Reviewer::User | Reviewer::Unknown => None,
        },
    };
    let message = match tool.as_str() {
        "" => "asks for permission".to_owned(),
        t => format!("wants to use {t}"),
    };
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let mut wants = Wants {
        what: "permission",
        message,
        text: String::new(),
        more: Vec::new(),
        hold: None,
    };
    match tool.as_str() {
        "AskUserQuestion" => {
            let questions = input["questions"].as_array().into_iter().flatten();
            let asked: Vec<&str> = questions.filter_map(|q| q["question"].as_str()).collect();
            wants.what = "question";
            wants.message = "asks you something".to_owned();
            wants.text = start_of(&asked.join("\n"));
            return Some(wants);
        }
        "ExitPlanMode" => {
            wants.what = "plan";
            wants.message = "has a plan for you to read".to_owned();
            wants.text.clone_from(&wants.message);
            return Some(wants);
        }
        _ => {}
    }
    let Value::Object(input) = input else {
        wants.text.clone_from(&wants.message);
        return Some(wants);
    };
    let mut input = Input(input);
    match known(cli, &tool, &mut input) {
        Some((text, more)) => (wants.text, wants.more) = (text, more),
        None => {
            hold = None;
            wants.text.clone_from(&wants.message);
        }
    }
    wants
        .more
        .extend(input.rest().map(|r| ("with".to_owned(), r)));
    if of_subagent {
        let which = text(v, "agent_type").unwrap_or_default();
        wants.more.push(("asked by its subagent".to_owned(), which));
    }
    if let Some(folder) = text(v, "cwd") {
        wants.more.push(("in".to_owned(), folder));
    }
    // What nobody can read whole is only shown, by its start.
    let size: usize = wants.more.iter().map(|(l, t)| l.len() + t.len()).sum();
    if wants.text.len() + size > LONGEST {
        hold = None;
        wants.text = start_of(&wants.text);
        wants.more.clear();
    }
    // Else a CLI could wait for the hook before the user's eyes.
    wants.hold = hold.filter(|h| *h == Hold::Beside || !s.in_tmux);
    Some(wants)
}

/// Who decides in the turn `turn` of the Codex conversation kept in `file`:
/// Codex writes a turn's settings there before the first request of it.
pub(crate) fn reviewer(file: &Path, turn: &str) -> Reviewer {
    let Ok(meta) = std::fs::metadata(file) else {
        return Reviewer::Unknown;
    };
    if !meta.is_file() {
        return Reviewer::Unknown;
    }
    for tail in TAILS {
        let from = meta.len().saturating_sub(tail);
        let mut bytes = Vec::new();
        let read = std::fs::File::open(file).and_then(|mut f| {
            f.seek(SeekFrom::Start(from))?;
            f.take(tail).read_to_end(&mut bytes)
        });
        if read.is_err() {
            return Reviewer::Unknown;
        }
        if let Some(found) = reviewer_in(&bytes, turn) {
            return found;
        }
        if from == 0 {
            break;
        }
    }
    Reviewer::Unknown
}

/// The same in the end of the file: the last word on that turn.
fn reviewer_in(bytes: &[u8], turn: &str) -> Option<Reviewer> {
    const KIND: &[u8] = b"\"turn_context\"";
    let mut lines = bytes.rsplit(|b| *b == b'\n');
    lines.find_map(|line| {
        if !line.windows(KIND.len()).any(|w| w == KIND) {
            return None;
        }
        // A line that begins before this part is none.
        let v: Value = serde_json::from_slice(line).ok()?;
        if v["type"] != "turn_context" || v["payload"]["turn_id"] != turn {
            return None;
        }
        Some(match v["payload"]["approvals_reviewer"].as_str() {
            Some("user") => Reviewer::User,
            Some("auto_review" | "guardian_subagent") => Reviewer::Automatic,
            _ => Reviewer::Unknown,
        })
    })
}

/// The answer in the form both CLIs read, and nothing else: Codex does not
/// take an answer with more in it.
pub(crate) fn printed(answer: Answer) -> String {
    let decision = match answer {
        Answer::Allow => json!({ "behavior": "allow" }),
        // Nobody can say the second to a command.
        Answer::Deny | Answer::Always => json!({ "behavior": "deny", "message": NO }),
    };
    json!({
        "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision }
    })
    .to_string()
}

/// Ends when nobody reads what this program prints any more: a CLI that was
/// killed leaves its hooks behind. Where that cannot be told, never; the
/// server lets go when the pane's program ends.
async fn unheard() {
    #[cfg(unix)]
    {
        use rustix::event::{PollFd, PollFlags, poll};
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let out = std::io::stdout();
            let gone = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
            loop {
                // Linux tells of the end unasked, macOS wants to be asked.
                let mut fds = [PollFd::new(&out, PollFlags::HUP)];
                match poll(&mut fds, None) {
                    Err(rustix::io::Errno::INTR) => {}
                    Ok(_) if fds[0].revents().intersects(gone) => {
                        let _ = tx.send(());
                        return;
                    }
                    _ => return,
                }
            }
        });
        if rx.await.is_ok() {
            return;
        }
    }
    std::future::pending().await
}

/// Tells the server `pid`, and waits for the user's answer where it says that
/// one can come.
fn answer(
    socket: &Path,
    pid: Option<u32>,
    params: Value,
    waits: Option<Duration>,
) -> Result<Option<Answer>, ConnectError> {
    let limit = waits.map_or(ANSWER, |w| w + GRACE);
    let late = |_| std::io::Error::from(std::io::ErrorKind::TimedOut);
    let runtime = crate::runtime().map_err(std::io::Error::other)?;
    runtime.block_on(async {
        // Its loop has to be alive, not only the part that says hello: what
        // follows can take minutes. And it has to be the one that has the
        // pane: a shell in tmux outlives a server, and the next one has
        // another pane of that number.
        let open = tokio::time::timeout(ANSWER, async {
            let mut server = Control::open(socket).await?;
            let is = server.call("server.info", None).await?;
            Ok::<_, ConnectError>((server, is["pid"].as_u64()))
        });
        let (mut server, is) = open.await.map_err(late)??;
        if is != pid.map(u64::from) {
            return Ok(None);
        }
        let ask = server.call("agent.ask", Some(params));
        let said = tokio::select! {
            said = tokio::time::timeout(limit, ask) => said.map_err(late)??,
            () = unheard() => return Ok(None),
        };
        Ok(match (said["state"].as_str(), said["answer"].as_str()) {
            (Some("answered"), Some("allow")) => Some(Answer::Allow),
            (Some("answered"), Some("deny")) => Some(Answer::Deny),
            _ => None,
        })
    })
}

/// Handles a request of `cli`, for the pane and the session in `whose`; `can`:
/// the CLI gives this hook the time to wait.
pub(crate) fn asked(
    cli: &str,
    can: bool,
    v: &Value,
    t: &crate::Target,
    whose: Value,
) -> anyhow::Result<()> {
    let session = Session::read(&|k| std::env::var(k).ok());
    let who = match (text(v, "transcript_path"), text(v, "turn_id")) {
        (Some(file), Some(turn)) if cli == "codex" => reviewer(Path::new(&file), &turn),
        _ => Reviewer::Unknown,
    };
    let Some(mut wants) = wants(cli, v, session, who) else {
        return Ok(());
    };
    wants.hold = wants.hold.filter(|_| can);
    let waits = wants.hold.map(|_| match cli {
        "codex" => CODEX_WAITS,
        _ => CLAUDE_WAITS,
    });
    let mut params = whose;
    // All that a server from before this version knows of it.
    let mut before = params.clone();
    before["kind"] = Value::from("needs-you");
    before["message"] = Value::from(wants.message.as_str());
    params["what"] = Value::from(wants.what);
    params["message"] = Value::from(wants.message);
    params["text"] = Value::from(wants.text);
    params["more"] = json!(wants.more);
    if let Some(hold) = wants.hold {
        params["hold"] = Value::from(match hold {
            Hold::Beside => "beside",
            Hold::First => "first",
        });
    }
    params["timeout"] = Value::from(waits.unwrap_or_default().as_secs());
    match answer(&t.socket, crate::server_of_pane(), params, waits) {
        Ok(None) => {}
        Ok(Some(answer)) => {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{}", printed(answer))?;
            out.flush()?;
        }
        Err(ConnectError::Rpc(e)) if e.code == codes::METHOD_NOT_FOUND => {
            crate::call_within(t, "agent.event", Some(before), ANSWER)?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use termos_core::agents::{Asks, Question};

    const HERE: Session = Session {
        attended: Some(true),
        background: false,
        in_tmux: false,
    };

    fn claude(tool: &str, input: Value) -> Value {
        json!({
            "hook_event_name": "PermissionRequest", "session_id": "s1", "cwd": "/w/app",
            "permission_mode": "default", "tool_name": tool, "tool_input": input,
        })
    }

    fn codex(tool: &str, input: Value) -> Value {
        json!({
            "hook_event_name": "PermissionRequest", "session_id": "t1", "turn_id": "u1",
            "permission_mode": "default", "tool_name": tool, "tool_input": input,
        })
    }

    fn hold_of(v: &Value, s: Session) -> Option<Option<Hold>> {
        wants("claude", v, s, Reviewer::Unknown).map(|w| w.hold)
    }

    /// Who is asked, and who must not be kept waiting.
    #[test]
    fn which_requests_can_wait() {
        let bash = claude("Bash", json!({ "command": "ls" }));
        let with = |key: &str, value: &str| {
            let mut v = bash.clone();
            v[key] = Value::from(value);
            v
        };
        assert_eq!(hold_of(&bash, HERE), Some(Some(Hold::Beside)));
        assert_eq!(
            hold_of(&with("agent_id", "a1"), HERE),
            Some(Some(Hold::First))
        );
        for (mode, waits) in [
            ("acceptEdits", true),
            ("plan", true),
            ("auto", false),
            ("bypassPermissions", false),
            ("dontAsk", false),
            ("something new", false),
        ] {
            let hold = hold_of(&with("permission_mode", mode), HERE);
            assert_eq!(hold, Some(waits.then_some(Hold::Beside)), "{mode}");
        }
        let mut no_mode = bash.clone();
        no_mode
            .as_object_mut()
            .expect("an object")
            .remove("permission_mode");
        assert_eq!(hold_of(&no_mode, HERE), Some(None));
        // `claude -p`: nobody is asked, and nobody told.
        let session = |attended, background| Session {
            attended,
            background,
            in_tmux: false,
        };
        assert_eq!(hold_of(&bash, session(Some(false), false)), None);
        assert_eq!(hold_of(&bash, session(None, false)), Some(None));
        // A session in the background can wait for its user.
        for attended in [Some(true), Some(false), None] {
            let hold = hold_of(&bash, session(attended, true));
            assert_eq!(hold, Some(Some(Hold::Beside)));
        }

        let bash = codex("Bash", json!({ "command": "ls" }));
        let hold = |v: &Value, r| wants("codex", v, HERE, r).map(|w| w.hold);
        assert_eq!(hold(&bash, Reviewer::User), Some(Some(Hold::First)));
        assert_eq!(hold(&bash, Reviewer::Unknown), Some(None));
        assert_eq!(hold(&bash, Reviewer::Automatic), None, "it needs nobody");
        let mut bypass = bash.clone();
        bypass["permission_mode"] = Value::from("bypassPermissions");
        assert_eq!(hold(&bypass, Reviewer::User), Some(None));
        // In tmux nobody knows whether the user is there: only what is on the
        // screen meanwhile waits.
        let in_tmux = Session {
            in_tmux: true,
            ..HERE
        };
        let codex = wants(
            "codex",
            &codex("Bash", json!({ "command": "ls" })),
            in_tmux,
            Reviewer::User,
        );
        assert_eq!(codex.map(|w| w.hold), Some(None));
        let main = claude("Bash", json!({ "command": "ls" }));
        assert_eq!(hold_of(&main, in_tmux), Some(Some(Hold::Beside)));
    }

    #[test]
    fn only_what_can_be_judged_waits() {
        for (tool, input) in [
            (
                "AskUserQuestion",
                json!({ "questions": [{ "question": "Which one?" }] }),
            ),
            ("ExitPlanMode", json!({ "plan": "1. rm" })),
            ("SomethingNew", json!({ "command": "ls" })),
            ("Bash", json!({ "cmd": "ls" })),
            ("Bash", json!({ "command": ["ls"] })),
            ("Bash", json!("ls")),
            ("Edit", json!({ "file_path": "/a" })),
            ("mcp__claude-in-chrome__click", json!({ "x": 1 })),
            ("mcp__Browser_Tools__open", json!({})),
            ("Bash", json!({ "command": "x".repeat(LONGEST + 1) })),
            (
                "Bash",
                json!({ "command": "ls", "description": "x".repeat(LONGEST) }),
            ),
            ("", json!({ "command": "ls" })),
        ] {
            let w = wants("claude", &claude(tool, input), HERE, Reviewer::Unknown);
            let w = w.expect("told");
            assert_eq!(w.hold, None, "{tool}");
            assert!(!w.text.is_empty() && w.text.len() < 9000, "{tool}");
        }
        for tool in ["write_stdin", "request_permissions", "mcp__files__read"] {
            let v = codex(tool, json!({ "chars": "y\n" }));
            let w = wants("codex", &v, HERE, Reviewer::User).expect("told");
            assert_eq!(w.hold, None, "{tool}");
        }
        let v = claude(
            "AskUserQuestion",
            json!({ "questions": [{ "question": "Which?" }] }),
        );
        let w = wants("claude", &v, HERE, Reviewer::Unknown).expect("told");
        assert_eq!((w.what, w.text.as_str()), ("question", "Which?"));
    }

    /// All of the input is there to be read, also what TermOS has no word for.
    #[test]
    fn nothing_of_a_request_goes_unseen() {
        let read = |cli: &str, v: &Value| {
            let w = wants(cli, v, HERE, Reviewer::User).expect("told");
            assert!(w.hold.is_some(), "{w:?}");
            let more: Vec<String> = w.more.iter().map(|(l, t)| format!("{l}={t}")).collect();
            (w.text, more)
        };
        let v = claude(
            "Bash",
            json!({
                "command": "make\nrm -rf x", "description": "Builds it", "timeout": 5000,
                "dangerouslyDisableSandbox": true, "run_in_background": true, "new": { "a": 1 },
            }),
        );
        let (text, more) = read("claude", &v);
        assert_eq!(text, "make\nrm -rf x");
        assert_eq!(
            more,
            [
                "runs outside the sandbox=",
                "runs in the background=",
                "the agent calls it=Builds it",
                "with=new: {\"a\":1}\ntimeout: 5000",
                "in=/w/app",
            ]
        );
        let edit = json!({
            "file_path": "/w/a.rs", "old_string": "one\ntwo", "new_string": "three",
            "replace_all": true,
        });
        let (text, more) = read("claude", &claude("Edit", edit));
        assert_eq!(text, "edit /w/a.rs\n- one\n- two\n+ three\n");
        assert_eq!(more, ["everywhere in the file=", "in=/w/app"]);
        let write = json!({ "file_path": "/w/b", "content": "x\n" });
        assert_eq!(
            read("claude", &claude("Write", write)).0,
            "write /w/b\n+ x\n+ \n"
        );
        let args = json!({ "command": "make\nin: /safe", "in": "/safe" });
        let mut v = claude("mcp__termos__run_in_pane", args);
        v["agent_id"] = Value::from("a1");
        v["agent_type"] = Value::from("Explore");
        let (text, more) = read("claude", &v);
        assert_eq!(text, "run_in_pane (MCP server termos)");
        assert_eq!(
            more,
            [
                "with=command: \"make\\nin: /safe\"\nin: /safe",
                "asked by its subagent=Explore",
                "in=/w/app"
            ]
        );

        let net = json!({ "command": "curl x", "description": "network-access example.org:443" });
        let (_, more) = read("codex", &codex("Bash", net));
        assert_eq!(more, ["reaches the network, says Codex=example.org:443"]);
        let out = json!({
            "command": "make", "sandbox_permissions": "require_escalated", "description": "why",
        });
        let (_, more) = read("codex", &codex("Bash", out));
        assert_eq!(
            more,
            ["runs outside the sandbox=", "the agent calls it=why"]
        );
        let patch = json!({ "command": "*** Begin Patch\n+x\n*** End Patch" });
        let (text, more) = read("codex", &codex("apply_patch", patch));
        assert!(text.starts_with("*** Begin Patch\n+x"));
        assert_eq!(more, ["can be written outside the sandbox too="]);
    }

    #[test]
    fn who_sits_in_front_of_it() {
        let read = |vars: &[(&str, &str)]| {
            Session::read(&|k| {
                let var = vars.iter().find(|(name, _)| *name == k);
                var.map(|(_, v)| (*v).to_owned())
            })
        };
        let attended = |vars: &[(&str, &str)]| read(vars).attended;
        let var = "CLAUDE_CODE_SESSION_ATTENDED";
        let entry = "CLAUDE_CODE_ENTRYPOINT";
        assert_eq!(attended(&[(var, "1")]), Some(true));
        // `claude -p` started by a Claude Code with a window.
        assert_eq!(attended(&[(var, "0"), (entry, "cli")]), Some(false));
        assert_eq!(attended(&[(var, "maybe"), (entry, "cli")]), None);
        assert_eq!(attended(&[(entry, "cli")]), Some(true));
        assert_eq!(attended(&[(entry, "sdk-cli")]), Some(false));
        assert_eq!(attended(&[(entry, "claude-vscode")]), None);
        assert_eq!(attended(&[]), None);
        assert!(read(&[("CLAUDE_CODE_SESSION_KIND", "bg")]).background);
        assert!(read(&[("STY", "1.x")]).in_tmux && !read(&[]).in_tmux);
    }

    #[test]
    fn the_reviewer_is_that_of_the_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("rollout.jsonl");
        let context = |turn: &str, reviewer: &str| {
            json!({ "type": "turn_context", "payload": {
                "turn_id": turn, "approvals_reviewer": reviewer,
            }})
            .to_string()
        };
        let quoted = json!({ "type": "response_item", "payload": {
            "turn_id": "u2", "approvals_reviewer": "user", "text": "\"turn_context\"",
        }})
        .to_string();
        let old = json!({ "type": "turn_context", "payload": { "turn_id": "u3" } }).to_string();
        let lines = [
            context("u1", "user"),
            context("u2", "user"),
            context("u2", "auto_review"),
            quoted,
            old,
            "{\"type\":\"turn_context\",\"payl".to_owned(),
        ];
        std::fs::write(&file, lines.join("\n")).expect("write");
        assert_eq!(reviewer(&file, "u1"), Reviewer::User);
        assert_eq!(reviewer(&file, "u2"), Reviewer::Automatic, "the last word");
        assert_eq!(reviewer(&file, "u3"), Reviewer::Unknown);
        assert_eq!(reviewer(&file, "u4"), Reviewer::Unknown);
        assert_eq!(reviewer(dir.path(), "u1"), Reviewer::Unknown);
        assert_eq!(reviewer(&dir.path().join("none"), "u1"), Reviewer::Unknown);
        // Far back in a long turn.
        let output = json!({ "type": "output", "text": "x".repeat(1000) }).to_string();
        let mut long = context("u1", "user");
        for _ in 0..3000 {
            long.push('\n');
            long.push_str(&output);
        }
        std::fs::write(&file, long).expect("write");
        assert_eq!(reviewer(&file, "u1"), Reviewer::User);
    }

    /// A server that says hello and then hangs, at once or when it is asked:
    /// the hook gives up, and always before its CLI would end it.
    #[cfg(unix)]
    #[test]
    fn a_server_that_hangs_gives_no_answer() {
        use std::io::{BufRead as _, BufReader};
        let dir = tempfile::tempdir().expect("tempdir");
        // The process the server says it is, if it still says so.
        let ask = |name: &str, says: Option<u32>, waits: Option<Duration>| {
            let socket = dir.path().join(name);
            let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let lines = BufReader::new(stream.try_clone().expect("clone")).lines();
                let hello = json!({
                    "version": 1, "server": "termos", "pid": 1, "session": null,
                });
                let info = says.map(|pid| json!({ "pid": pid }));
                let mut answers = [(0, Some(hello)), (1, info)].into_iter();
                // Until the hook goes.
                let mut last = String::new();
                for line in lines {
                    last = line.expect("read");
                    if let Some((id, Some(answer))) = answers.next() {
                        let answer = json!({ "jsonrpc": "2.0", "id": id, "result": answer });
                        writeln!(stream, "{answer}").expect("write");
                    }
                }
                last
            });
            let start = std::time::Instant::now();
            let end = answer(&socket, Some(7), json!({ "text": "make" }), waits);
            let took = start.elapsed();
            (end, took, server.join().expect("the server"))
        };
        let waits = Duration::from_secs(20);
        let (end, took, last) = ask("at-once", None, Some(waits));
        assert!(end.is_err() && took < waits, "{end:?} {took:?}");
        assert!(last.contains("server.info"), "{last}");
        let (end, took, last) = ask("later", Some(7), None);
        assert!(end.is_err() && took >= ANSWER, "{end:?} {took:?}");
        assert!(last.contains("agent.ask"), "{last}");
        // Another server than the one of this pane hears of nothing.
        let (end, _, last) = ask("another", Some(8), Some(waits));
        assert!(matches!(end, Ok(None)), "{end:?}");
        assert!(last.contains("server.info"), "{last}");
        let registered = Duration::from_secs(termos_devkit::cli_agents::ASKS_FOR);
        let longest = CLAUDE_WAITS + GRACE + 2 * ANSWER;
        assert!(longest < registered && CODEX_WAITS < CLAUDE_WAITS);
    }

    /// What is too long is cut, but not through a key: its first half would not
    /// be known as one any more.
    #[test]
    fn a_long_text_is_masked_before_it_is_cut() {
        let key = format!("ghp_{}", "a1B2c3D4".repeat(5));
        for before in [1980, 1990, 1998] {
            let long = format!("{} {key} {}", "x".repeat(before), "y".repeat(LONGEST));
            for (tool, input) in [
                ("Bash", json!({ "command": long })),
                (
                    "AskUserQuestion",
                    json!({ "questions": [{ "question": long }] }),
                ),
            ] {
                let w = wants("claude", &claude(tool, input), HERE, Reviewer::Unknown);
                let w = w.expect("told");
                assert!(w.hold.is_none() && w.text.contains("more characters"));
                assert!(!w.text.contains("ghp_"), "{tool} {before}");
            }
        }
    }

    /// A key given as an argument is known by its name.
    #[test]
    fn a_key_among_the_arguments_is_masked() {
        let input = json!({
            "api_key": "abcdef0123456", "to": { "password": "hunter2hunter2" },
            "args": ["--token", "xyz987xyz"],
        });
        let v = claude("mcp__mail__send", input);
        let w = wants("claude", &v, HERE, Reviewer::Unknown).expect("told");
        let asked = Question::new(Asks::Permission, &w.text);
        let asked = w.more.iter().fold(asked, |q, (l, t)| q.with(l, t));
        let shown = format!("{:?}", asked.more());
        assert!(
            !["abcdef0", "hunter2", "xyz987"]
                .iter()
                .any(|s| shown.contains(s)),
            "{shown}"
        );
        assert!(
            shown.contains("api_key") && shown.contains("password"),
            "{shown}"
        );
    }

    /// Codex takes no answer with a field it does not know, and Claude Code
    /// reads one object.
    #[test]
    fn the_answer_has_the_clis_form() {
        assert_eq!(
            printed(Answer::Allow),
            r#"{"hookSpecificOutput":{"decision":{"behavior":"allow"},"hookEventName":"PermissionRequest"}}"#
        );
        let no: Value = serde_json::from_str(&printed(Answer::Deny)).expect("json");
        let decision = &no["hookSpecificOutput"]["decision"];
        assert_eq!(decision["behavior"], "deny");
        assert!(decision["message"].as_str().is_some_and(|m| !m.is_empty()));
        assert_eq!(decision.as_object().map(Map::len), Some(2));
    }
}
