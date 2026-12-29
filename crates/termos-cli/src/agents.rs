// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos secret`, `termos agent`, `termos audit` and `termos sandbox`
//! (M6, ARCHITECTURE.md §11).

use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use clap::Subcommand;
use secrecy::{ExposeSecret as _, SecretString};
use termos_ai::secrets::{Backend, SecretError, SecretStore};
use termos_ai::{audit, external, history, sandbox};
use termos_core::config::Config;
use termos_core::config::agents::AgentNetwork;
use termos_core::paths::{Paths, home};
use termos_devkit::accounts::Account;
use termos_devkit::cli_agents::Tool;

use crate::codex_local;
use crate::coding_agents::Resolved;
use crate::{window_box, window_wall};

const NO_PROVIDER: &str = "no providers are configured: “Get started” in the TermOS menu (AI agents) \
                           sets one up, or add one under [agents.providers.<name>] in config.toml \
                           (docs/agents.md)";

/// An agent CLI that fails within this time has not been used.
const AT_ONCE: Duration = Duration::from_secs(5);

#[derive(Debug, Subcommand)]
pub(crate) enum SecretCmd {
    /// Store an API key (asked for without echo, or read from stdin).
    Set {
        /// The name the config uses (`keyring:<name>`).
        name: String,
    },
    /// Remove a stored key.
    #[command(alias = "rm")]
    Remove { name: String },
    /// Where keys are kept, and whether each key the config names is set.
    #[command(alias = "ls")]
    List,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AgentCmd {
    /// Ask TermOS's agent once and print its answer: read-only (it reads
    /// and searches the files here, nothing else), for programs such as
    /// Claude Code or Codex handing it a question.
    Ask {
        /// The agent profile (`termos agent profiles` lists them).
        #[arg(long, default_value = "default")]
        profile: String,
        /// The provider, over the profile's.
        #[arg(long)]
        provider: Option<String>,
        /// The model, over the profile's.
        #[arg(long)]
        model: Option<String>,
        /// The folder it may read (default: the current one).
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        /// Print JSON: the answer, the model, its tokens and cost, the
        /// saved conversation.
        #[arg(long)]
        json: bool,
        /// Show its file reads and refusals on stderr as they happen.
        #[arg(long, short)]
        verbose: bool,
        /// The question; a lone `-` (or no question) reads standard input
        /// (`git diff | termos agent ask "Review this:" -`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        prompt: Vec<String>,
    },
    /// The agent profiles, with their provider and model.
    Profiles,
    /// List the models a provider offers (from its API).
    Models {
        /// A provider under [agents.providers].
        provider: String,
    },
    /// Saved conversations, newest first.
    History,
    /// What the agents did each day: the conversations with Claude Code,
    /// Codex, Gemini CLI and TermOS's agent, and the harness's plans, by
    /// title and folder. Read from their own logs; nothing is stored.
    Days {
        /// The last day: `today`, `yesterday` or a date (2026-12-24).
        #[arg(default_value = "today")]
        day: String,
        /// How many days, back from there (default: that day and the one
        /// before; only that day when one is named).
        #[arg(long, short)]
        days: Option<u16>,
        /// Also those nobody talked to (`claude -p`, `codex exec`, harness
        /// tasks).
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// The external agent presets (Claude Code, Codex CLI, …).
    Presets,
    /// Install a coding CLI: the vendor's own program, checked against the
    /// sum it publishes (`claude`, `codex`, `gemini`, `antigravity`,
    /// `claude@2.1.90`).
    Install {
        name: String,
        /// Install Antigravity CLI without asking: you know what TermOS says
        /// before it does (docs/agents.md).
        #[arg(long)]
        yes: bool,
        /// Wait for Enter when it ends (TermOS's windows).
        #[arg(long)]
        wait: bool,
    },
    /// Update what TermOS installed (or only the one named).
    Update {
        name: Option<String>,
        /// As with `install`, for one that is not here yet.
        #[arg(long)]
        yes: bool,
        /// Wait for Enter when it ends (TermOS's windows).
        #[arg(long)]
        wait: bool,
    },
    /// Remove one TermOS installed (your sign-in and settings stay).
    #[command(alias = "rm")]
    Remove { name: String },
    /// Which coding CLIs TermOS installed.
    Status,
    /// Claude Code's status line command: keeps the plan limits it passes
    /// (for the usage app), then shows your own status line or a short one.
    Statusline,
    /// Add TermOS's hooks to every account of Claude Code, Codex and
    /// Gemini CLI (or the one named): they mark an agent that needs you
    /// or finished (D-116).
    Hooks {
        /// Take them out instead.
        #[arg(long)]
        remove: bool,
        name: Option<String>,
    },
    /// What the CLIs' hooks run: tells TermOS about the agent in this
    /// pane (D-116).
    #[command(hide = true)]
    Event {
        /// claude, codex or gemini.
        #[arg(long)]
        cli: String,
        /// The event's JSON (Codex's `notify` passes it here); else it
        /// is read from standard input. `waits`: read there, and the CLI
        /// gives this hook the time to wait for the user's answer.
        json: Option<String>,
    },
    /// Where agent CLIs in the sandbox go on the network: what you said "Always
    /// here" to, and what `network = "record"` has written down.
    Hosts {
        /// Take a host out again, for every project and CLI.
        #[arg(long, value_name = "HOST")]
        forget: Option<String>,
    },
    /// What changed in the folders of agent CLIs while one was in the sandbox:
    /// hooks, servers, rules. Until you say that it is right, the harness does
    /// not run such a CLI outside of the sandbox.
    Changed {
        /// You have looked, and all of it is right.
        #[arg(long)]
        ok: bool,
    },
    /// Run an external agent preset here (what `agent.external` opens).
    External {
        /// For Claude Code and Codex: the account (default: the one in
        /// use). `local:MODEL` for Codex on a model on this computer.
        #[arg(long)]
        account: Option<String>,
        /// Continue this folder's latest conversation from that account
        /// (switching accounts, D-097).
        #[arg(long)]
        resume_from: Option<String>,
        /// Continue this folder's latest conversation (a restored pane,
        /// D-115).
        #[arg(long)]
        resume: bool,
        /// With --resume: this conversation, when it is still there.
        #[arg(long, requires = "resume")]
        conversation: Option<String>,
        name: String,
        /// Arguments for the agent. `codex --local [MODEL]` runs Codex on a
        /// model on this computer (docs/models.md).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum McpCmd {
    /// TermOS's own MCP server on stdin and stdout (what Claude Code and Codex
    /// CLI start).
    Serve,
    /// Register TermOS's own with Claude Code and Codex CLI (or the one named).
    Register { name: Option<String> },
    /// Take it out of their settings.
    Unregister { name: Option<String> },
    /// Sign in to an MCP server of TermOS's own agent ([agents.mcp]), in your
    /// browser.
    Login(crate::mcp_login::LoginArgs),
    /// Forget the sign-in to such a server, and tell the service.
    Logout { name: String },
    /// The MCP servers of TermOS's own agent, and where you are signed in.
    #[command(alias = "ls")]
    List,
}

pub(crate) fn mcp_command(
    action: &McpCmd,
    paths: &Paths,
    config_path: &Path,
) -> anyhow::Result<ExitCode> {
    match action {
        McpCmd::Login(args) => {
            let config = load_config(config_path);
            match config {
                Ok(config) => crate::mcp_login::login(args, &config, paths),
                Err(e) => pause(args.wait, Err(e)),
            }
        }
        McpCmd::Logout { name } => {
            crate::mcp_login::logout(name, &load_config(config_path)?, paths)
        }
        McpCmd::List => Ok(crate::mcp_login::list(&load_config(config_path)?, paths)),
        McpCmd::Serve => crate::coding_agents::serve(paths, config_path),
        McpCmd::Register { name } => crate::coding_agents::register(paths, name.as_deref()),
        McpCmd::Unregister { name } => crate::coding_agents::unregister(paths, name.as_deref()),
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum AuditCmd {
    /// Every agent session's audit log, checked.
    #[command(alias = "ls")]
    List,
    /// Check audit logs (a session id or a file; default: all). Exits
    /// non-zero if any was tampered with.
    Verify { target: Option<String> },
    /// Print a session's audit log.
    Show { session: String },
}

#[derive(Debug, Subcommand)]
pub(crate) enum SandboxCmd {
    /// What sandbox this machine offers agents.
    Status,
    /// Run a command in the agent sandbox, with this folder writable.
    Run {
        /// Let it reach the network.
        #[arg(long)]
        net: bool,
        /// Also writable.
        #[arg(long = "write", value_name = "PATH")]
        write: Vec<PathBuf>,
        /// Also readable (Windows, whose sandbox reads only what it is
        /// given beyond the system; everything not hidden is readable
        /// elsewhere).
        #[arg(long = "read", value_name = "PATH")]
        read: Vec<PathBuf>,
        /// Also hidden (made empty).
        #[arg(long = "hide", value_name = "PATH")]
        hide: Vec<PathBuf>,
        /// As a plugin, whose own folder is the workspace: on Windows in a
        /// container for it alone, with what its program needs.
        #[arg(long, hide = true, requires = "workspace")]
        plugin: bool,
        /// Kept reachable although under a hidden folder (a socket).
        #[arg(long = "keep", value_name = "PATH")]
        keep: Vec<PathBuf>,
        /// Pass the environment on unchanged.
        #[arg(long)]
        keep_env: bool,
        /// Let the command change the repository: `.git` is read-only
        /// otherwise.
        #[arg(long)]
        git: bool,
        /// The writable folder (default: the current one, where the
        /// command starts either way).
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Windows: take back every folder given to the AppContainers of agents
    /// and plugins and delete them (grants are kept otherwise).
    Reset,
}

/// `termos agent ask`'s options.
struct Ask {
    profile: String,
    provider: Option<String>,
    model: Option<String>,
    workspace: Option<PathBuf>,
    json: bool,
    verbose: bool,
}

/// The question: the arguments, with a lone `-` (or nothing at all)
/// standing for standard input.
fn ask_text(args: &[String], stdin: &mut dyn std::io::Read) -> anyhow::Result<String> {
    let mut read_stdin = || -> anyhow::Result<String> {
        let mut text = String::new();
        stdin
            .read_to_string(&mut text)
            .context("cannot read the question from standard input")?;
        Ok(text)
    };
    let text = if args.is_empty() {
        read_stdin()?
    } else {
        let mut parts = Vec::new();
        for a in args {
            parts.push(if a == "-" { read_stdin()? } else { a.clone() });
        }
        parts.join(" ")
    };
    if text.trim().is_empty() {
        bail!("no question: give it as arguments or on standard input");
    }
    Ok(text)
}

/// What the project tells the agent, as far as the user said yes to it:
/// nobody is there to ask, so it says what is left out.
fn rules_for_ask(paths: &Paths, workspace: &Path) -> termos_core::rules::ForAgents {
    use termos_core::rules::{ForAgents, Source as _};
    use termos_devkit::trust::{Projects, why_not};
    let data_dir = paths.data_dir.clone();
    let (found, answer) = Projects { data_dir }.look(workspace);
    if found.is_empty() || answer == Some(true) {
        return found;
    }
    eprintln!(
        "termos: without the project's {}: {}",
        found.what(),
        why_not(answer)
    );
    ForAgents::default()
}

/// `termos agent ask` (D-098): TermOS's agent, once, read-only.
fn ask_command(
    ask: &Ask,
    args: &[String],
    config: &Config,
    paths: &Paths,
    config_path: &Path,
) -> anyhow::Result<ExitCode> {
    if args.is_empty() && std::io::stdin().is_terminal() {
        bail!("no question: `termos agent ask \"…\"`, or pipe it in");
    }
    let prompt = ask_text(args, &mut std::io::stdin())?;
    let workspace = match &ask.workspace {
        Some(w) => w.clone(),
        None => std::env::current_dir()?,
    };
    let workspace = workspace
        .canonicalize()
        .with_context(|| format!("cannot open {}", workspace.display()))?;
    // The provider's key: unlock the secrets file here when someone is at
    // the terminal to type its passphrase.
    // A downloaded model needs no settings.
    let agents = &crate::local_provider::with(config);
    if agents.providers.is_empty() {
        bail!(NO_PROVIDER);
    }
    let profile = agents
        .profiles
        .get(&ask.profile)
        .cloned()
        .unwrap_or_default();
    let provider = ask.provider.clone().or(profile.provider).or_else(|| {
        (agents.providers.len() == 1)
            .then(|| agents.providers.keys().next().cloned())
            .flatten()
    });
    let key = provider
        .as_ref()
        .and_then(|p| agents.providers.get(p))
        .and_then(|p| p.key.as_ref());
    let store = SecretStore::open(config.secrets.store, &paths.data_dir);
    if key.is_some_and(|k| store.needs_passphrase(k.name()))
        && (std::io::stdin().is_terminal() || std::io::stderr().is_terminal())
    {
        store.unlock(read_hidden(&format!(
            "Passphrase for {}",
            store.file().display()
        ))?)?;
    }
    let rules = rules_for_ask(paths, &workspace);
    let launch = termos_ai::agent::Launch {
        agents: agents.clone(),
        secrets: std::sync::Arc::new(termos_ai::agent::SecretSlot::with(store)),
        paths: paths.clone(),
        profile: ask.profile.clone(),
        workspace,
        resume: None,
        helper: std::env::current_exe().ok(),
        config_file: Some(config_path.to_owned()),
        home: home(),
        record_dir: config.record.folder(config_path),
        journal: Some(std::sync::Arc::new(termos_core::journal::Journal::new(
            &paths.state_dir,
            config.center.keep_days,
        ))),
        list: None,
        provider: ask.provider.clone(),
        model: ask.model.clone(),
        headless: termos_ai::tools::Headless::ReadOnly,
        turns: None,
        rules: Some(std::sync::Arc::new(rules)),
        skills: termos_ai::agent::own_skills(home().as_deref()),
    };
    let shown = std::sync::Mutex::new(std::collections::HashSet::<String>::new());
    let verbose = ask.verbose;
    let progress = move |v: &termos_ai::agent::View| {
        if !verbose {
            return;
        }
        use termos_ai::agent::{Item, ToolState};
        let Ok(mut shown) = shown.lock() else { return };
        for item in &v.items {
            let Item::Tool(t) = item else { continue };
            let line = match &t.state {
                ToolState::Done => format!("· {}", t.summary),
                ToolState::Failed => format!("· {} (failed)", t.summary),
                ToolState::Denied(why) => format!("· {} refused: {why}", t.summary),
                _ => continue,
            };
            if shown.insert(t.id.clone()) {
                eprintln!("{line}");
            }
        }
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let answer = rt
        .block_on(termos_ai::agent::ask(launch, prompt, progress))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut out = std::io::stdout().lock();
    if ask.json {
        let u = answer.usage;
        let v = serde_json::json!({
            "answer": answer.text,
            "cut_off": answer.cut_off,
            "provider": answer.provider,
            "model": answer.model,
            "tokens": {
                "input": u.input,
                "output": u.output,
                "cache_read": u.cache_read,
                "cache_write": u.cache_write,
            },
            "cost_usd": answer.cost,
            "session": answer.session,
            "notes": answer.notes,
        });
        writeln!(out, "{}", serde_json::to_string_pretty(&v)?)?;
    } else {
        writeln!(out, "{}", answer.text)?;
        if verbose {
            for n in &answer.notes {
                eprintln!("note: {n}");
            }
            eprintln!(
                "{} {} · {} in, {} out{} · session {}",
                answer.provider,
                answer.model,
                answer.usage.input + answer.usage.cache_read + answer.usage.cache_write,
                answer.usage.output,
                answer
                    .cost
                    .map(|c| format!(" · ${c:.4}"))
                    .unwrap_or_default(),
                answer.session
            );
        }
    }
    if let Some(why) = &answer.cut_off {
        eprintln!("termos: {why}");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

/// `termos agent days`: what the agents did on `day` and the days before
/// it, as text or JSON.
fn days_command(
    day: &str,
    count: Option<u16>,
    all: bool,
    json: bool,
    paths: &Paths,
    config: &Config,
) -> anyhow::Result<String> {
    use jiff::ToSpan as _;
    use std::fmt::Write as _;
    use termos_core::trust::visible;
    let today = jiff::Zoned::now().date();
    let last = match day {
        "today" => today,
        "yesterday" => today.yesterday()?,
        d => d
            .parse()
            .with_context(|| format!("`{d}` is not a day: today, yesterday or 2026-12-24"))?,
    };
    let count = count.unwrap_or(if day == "today" { 2 } else { 1 }).max(1);
    let first = last.saturating_sub((i32::from(count) - 1).days());
    let home = home();
    let tz = jiff::tz::TimeZone::system();
    let found = termos_center::days::read(
        &termos_center::days::Place {
            paths,
            config,
            get: &|k| std::env::var(k).ok(),
            home: home.as_deref(),
            tz: tz.clone(),
        },
        first,
        last,
    );
    let time = |t: i64, how: &str| {
        jiff::Timestamp::from_second(t).map_or_else(
            |_| String::new(),
            |t| t.to_zoned(tz.clone()).strftime(how).to_string(),
        )
    };
    let clock = |t: i64| time(t, "%H:%M");
    let mut hidden = 0;
    let mut rows = Vec::new();
    for d in &found.days {
        for i in &d.items {
            if i.automatic && !all {
                hidden += 1;
                continue;
            }
            rows.push((d.date, i));
        }
    }
    if json {
        let stamp = |t: i64| time(t, "%Y-%m-%dT%H:%M:%S%:z");
        let list: Vec<serde_json::Value> = rows
            .iter()
            .map(|(date, i)| {
                serde_json::json!({
                    "date": date.to_string(), "from": stamp(i.from), "to": stamp(i.to),
                    "agent": i.who, "account": i.account, "title": i.title,
                    "folder": i.folder, "automatic": i.automatic,
                })
            })
            .collect();
        // With what is not in it.
        let found = serde_json::json!({
            "first": first.to_string(), "last": last.to_string(), "entries": list,
            "automatic_left_out": hidden, "unreadable_logs": found.skipped,
            "cli_logs_read": !found.without_clis,
        });
        return Ok(serde_json::to_string_pretty(&found)? + "\n");
    }
    let mut out = String::new();
    if rows.is_empty() {
        out.push_str("nothing in these days\n");
    }
    let mut shown = None;
    for (date, i) in rows {
        if shown != Some(date) {
            writeln!(out, "{}", termos_center::days_app::day_name(date, today))?;
            shown = Some(date);
        }
        let who = match &i.account {
            Some(a) => format!("{} ({a})", i.who),
            None => i.who.clone(),
        };
        let title = if i.title.is_empty() {
            "(no title)"
        } else {
            &i.title
        };
        let (from, to) = (clock(i.from), clock(i.to));
        writeln!(out, "  {from}–{to}  {who}: {title}")?;
        if let Some(f) = &i.folder {
            writeln!(out, "               {}", visible(&f.display().to_string()))?;
        }
    }
    if hidden > 0 {
        writeln!(out, "({hidden} automatic not shown; --all shows them)")?;
    }
    if found.without_clis {
        out.push_str("(the CLIs' logs are not read: [center] cli-usage = false)\n");
    }
    if found.skipped > 0 {
        writeln!(out, "({} of the logs could not be read)", found.skipped)?;
    }
    Ok(out)
}

pub(crate) fn load_config(path: &Path) -> anyhow::Result<Config> {
    Config::load(path).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Reads a line without echoing it, from the terminal.
pub(crate) fn read_hidden(prompt: &str) -> anyhow::Result<SecretString> {
    Hidden::begins(prompt)?.line(prompt)
}

/// Lines that the user types and nobody sees, one after the other: between
/// them nothing they type is lost, and nobody else types.
struct Hidden(#[allow(dead_code)] crate::pane::Waits);

impl Drop for Hidden {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

impl Hidden {
    fn begins(prompt: &str) -> anyhow::Result<Self> {
        if !std::io::stdin().is_terminal() && !std::io::stderr().is_terminal() {
            bail!("{prompt}: run this in a terminal (the answer is not read from a pipe)");
        }
        // First, so that what is typed at once does not show either.
        crossterm::terminal::enable_raw_mode().context("cannot read from the terminal")?;
        let kind = termos_term::program_status::Kind::Auth;
        Ok(Self(crate::pane::Waits::begins(kind)))
    }

    fn line(&self, prompt: &str) -> anyhow::Result<SecretString> {
        eprint!("{prompt}: ");
        let line = typed_line();
        eprint!("\r\n");
        line
    }
}

fn typed_line() -> anyhow::Result<SecretString> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    let mut text = String::new();
    loop {
        match read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Enter => return Ok(SecretString::from(text)),
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    bail!("cancelled");
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                _ => {}
            },
            Event::Paste(p) => text.push_str(&p),
            _ => {}
        }
    }
}

/// What the secret store is opened for: whether that needs the secrets file,
/// and so its passphrase.
#[derive(Debug, Clone, Copy)]
pub(crate) enum For<'a> {
    Looking,
    /// To read this one.
    Reading(&'a str),
    Storing,
    /// The same, of the sign-in to this MCP server.
    SignIn(&'a str),
    Removing,
}

/// A new passphrase, typed twice. Who types a short one or two is asked again.
fn new_passphrase() -> anyhow::Result<SecretString> {
    let asks = Hidden::begins("New passphrase")?;
    loop {
        let a = asks.line("New passphrase")?;
        if a.expose_secret().chars().count() < 8 {
            eprint!("Use at least 8 characters.\r\n");
            continue;
        }
        let b = asks.line("The same again")?;
        if a.expose_secret() == b.expose_secret() {
            return Ok(a);
        }
        eprint!("The two are not the same: once more.\r\n");
    }
}

/// Opens the configured store, unlocking (or creating) the secrets file where
/// it is needed: the keyring may have the key, or be the place for it.
pub(crate) fn open_store(
    config: &Config,
    paths: &Paths,
    what: For<'_>,
) -> anyhow::Result<SecretStore> {
    let store = SecretStore::open(config.secrets.store, &paths.data_dir);
    let stores_in_file =
        matches!(what, For::Storing | For::SignIn(_)) && store.backend() == Backend::File;
    let needed = match what {
        For::Looking => false,
        For::Reading(name) => store.needs_passphrase(name),
        For::Storing | For::SignIn(_) => stores_in_file,
        For::Removing => store.is_locked(),
    };
    if needed {
        if let For::SignIn(server) = what {
            // Somebody who came to sign in there would type that password.
            eprintln!(
                "To keep your sign-in to {server}, TermOS needs the passphrase of its own secrets file, not {server}'s password."
            );
        }
        if store.file_exists() {
            let pass = read_hidden(&format!("Passphrase for {}", store.file().display()))?;
            store.unlock(pass)?;
        } else {
            eprintln!(
                "TermOS keeps API keys and sign-ins in {}, a file locked with a passphrase you choose now: 8 characters or more. Write it down: nobody can open the file without it.",
                store.file().display()
            );
            store.create(new_passphrase()?)?;
        }
    }
    Ok(store)
}

/// Every secret name the config refers to, with what uses it.
pub(crate) fn referenced(config: &Config) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, p) in &config.agents.providers {
        if let Some(k) = &p.key {
            out.push((k.name().to_owned(), format!("provider {name}")));
        }
    }
    for (name, m) in &config.agents.mcp {
        for k in m.secrets() {
            out.push((k.name().to_owned(), format!("MCP server {name}")));
        }
    }
    out
}

pub(crate) fn secret_command(
    action: &SecretCmd,
    paths: &Paths,
    config_path: &Path,
) -> anyhow::Result<ExitCode> {
    let config = load_config(config_path)?;
    match action {
        SecretCmd::Set { name } => {
            if !termos_core::config::agents::valid_secret_name(name) {
                bail!("invalid secret name `{name}`: use letters, digits, `.`, `-` and `_`");
            }
            let value = if std::io::stdin().is_terminal() {
                read_hidden(&format!("Value for {name}"))?
            } else {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                SecretString::from(s.trim_end_matches(['\r', '\n']).to_owned())
            };
            if value.expose_secret().is_empty() {
                bail!("the value is empty");
            }
            let store = open_store(&config, paths, For::Storing)?;
            store.set(name, value)?;
            println!("stored {name} in {}", store.stored_in());
        }
        SecretCmd::Remove { name } => {
            let store = open_store(&config, paths, For::Removing)?;
            if store.remove(name)? {
                println!("removed {name}");
            } else {
                println!("no secret named {name}");
            }
        }
        SecretCmd::List => {
            let store = open_store(&config, paths, For::Looking)?;
            let ring = store.backend() == Backend::Keyring;
            if ring {
                println!(
                    "store: the OS keyring (service `{}`)",
                    termos_ai::secrets::KEYRING_SERVICE
                );
            }
            let both = ring && store.file_exists();
            if both || !ring {
                println!("store: {} (age, passphrase)", store.file().display());
            }
            let locked = store.is_locked();
            if locked && std::io::stdin().is_terminal() {
                let pass = read_hidden("Passphrase (to check which keys are set)")?;
                store.unlock(pass)?;
            }
            for (name, used_by) in referenced(&config) {
                let state = match store.find(&name) {
                    // Which of the two, where there are two.
                    Ok((_, Backend::Keyring)) if both => "keyring",
                    Ok((_, Backend::File)) if both => "file",
                    Ok(_) => "set",
                    Err(SecretError::NotFound(_)) => "MISSING",
                    Err(SecretError::Locked) => "locked",
                    Err(e) => return Err(e.into()),
                };
                println!("  {name:<20} {state:<8} ({used_by})");
            }
            if let Ok(Some(names)) = store.names() {
                let used: Vec<String> = referenced(&config).into_iter().map(|(n, _)| n).collect();
                let state = if both { "file" } else { "set" };
                for n in names.iter().filter(|n| !used.contains(n)) {
                    let used_by = match crate::mcp_login::sign_in_of(n, paths) {
                        Some(server) => format!("the sign-in to MCP server {server}"),
                        None => "not used by the config".into(),
                    };
                    println!("  {n:<20} {state:<8} ({used_by})");
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn agent_command(
    action: &AgentCmd,
    paths: &Paths,
    config_path: &Path,
) -> anyhow::Result<ExitCode> {
    // A hook: fast, and never failing over the configuration.
    if let AgentCmd::Event { cli, json } = action {
        return Ok(crate::agent_hooks::event(cli, json.as_deref()));
    }
    let config = load_config(config_path)?;
    match action {
        AgentCmd::Ask {
            profile,
            provider,
            model,
            workspace,
            json,
            verbose,
            prompt,
        } => {
            let ask = Ask {
                profile: profile.clone(),
                provider: provider.clone(),
                model: model.clone(),
                workspace: workspace.clone(),
                json: *json,
                verbose: *verbose,
            };
            return ask_command(&ask, prompt, &config, paths, config_path);
        }
        AgentCmd::Profiles => {
            let agents = &crate::local_provider::with(&config);
            let only = (agents.providers.len() == 1)
                .then(|| agents.providers.keys().next().cloned())
                .flatten();
            let mut names: Vec<&String> = agents.profiles.keys().collect();
            let default = "default".to_owned();
            if !agents.profiles.contains_key("default") {
                names.insert(0, &default);
            }
            for name in names {
                let p = agents.profiles.get(name).cloned().unwrap_or_default();
                let provider = p
                    .provider
                    .clone()
                    .or_else(|| only.clone())
                    .unwrap_or_else(|| "(asks)".into());
                let model = p.model.clone().unwrap_or_else(|| "(asks)".into());
                println!("{name:<16} {provider:<14} {model}");
            }
            if agents.providers.is_empty() {
                println!("{NO_PROVIDER}");
            }
        }
        AgentCmd::Models { provider } => {
            let agents = crate::local_provider::with(&config);
            let Some(cfg) = agents.providers.get(provider) else {
                bail!("no provider named {provider} under [agents.providers]");
            };
            let key = match &cfg.key {
                Some(r) => {
                    let store = open_store(&config, paths, For::Reading(r.name()))?;
                    Some(store.get(r.name())?)
                }
                None => None,
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            // A `local` provider without an address uses the model router.
            let mut pcfg = cfg.clone();
            let mut key = key;
            if termos_ai::provider::uses_router(&pcfg) {
                let helper = std::env::current_exe().ok();
                let (url, token) = rt
                    .block_on(termos_ai::provider::local::router(
                        paths,
                        helper.as_deref(),
                        Some(config_path),
                    ))
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                pcfg.base_url = Some(url);
                key = Some(token);
            }
            let p = termos_ai::provider::build(provider, &pcfg, key)
                .map_err(|e| anyhow::anyhow!(e.message))?;
            let models = rt
                .block_on(p.list_models())
                .map_err(|e| anyhow::anyhow!(e.while_listing(provider, cfg)))?;
            for m in models {
                let mut extra = Vec::new();
                if let Some(n) = &m.name {
                    extra.push(n.clone());
                }
                if let Some(c) = m.context {
                    extra.push(format!("{c} tokens of context"));
                    let short = termos_core::config::models::too_short(c);
                    extra.extend(short.map(str::to_owned));
                }
                if let Some(pr) = m.price {
                    extra.push(format!("${} in / ${} out per million", pr.input, pr.output));
                }
                if extra.is_empty() {
                    println!("{}", m.id);
                } else {
                    println!("{}  ({})", m.id, extra.join(", "));
                }
            }
        }
        AgentCmd::History => {
            let all = history::list(&history::dir(&paths.state_dir));
            if all.is_empty() {
                println!("no saved conversations");
            }
            for s in all {
                let when: String = s
                    .updated
                    .chars()
                    .take(16)
                    .collect::<String>()
                    .replace('T', " ");
                println!(
                    "{}  {when}  {} {}  {}",
                    s.id,
                    s.provider,
                    s.model,
                    s.title()
                );
            }
        }
        AgentCmd::Days {
            day,
            days,
            all,
            json,
        } => {
            use std::io::Write as _;
            let list = days_command(day, *days, *all, *json, paths, &config)?;
            match std::io::stdout().write_all(list.as_bytes()) {
                // `| head` has seen enough.
                Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e.into()),
                _ => {}
            }
        }
        AgentCmd::Presets => {
            for p in external::presets(&config.agents.external).values() {
                let sandbox = how_it_runs(p);
                println!(
                    "{:<12} {:<16} `{}` ({sandbox})",
                    p.name,
                    p.description,
                    p.command.join(" ")
                );
            }
        }
        AgentCmd::Install { name, yes, wait } => {
            return pause(
                *wait,
                crate::coding_agents::install(paths, &config, name, *yes),
            );
        }
        AgentCmd::Update { name, yes, wait } => {
            return pause(
                *wait,
                crate::coding_agents::update(paths, &config, name.as_deref(), *yes),
            );
        }
        AgentCmd::Remove { name } => return crate::coding_agents::remove(paths, name),
        AgentCmd::Status => return crate::coding_agents::status(paths),
        AgentCmd::Statusline => return crate::coding_agents::statusline(paths),
        AgentCmd::Hooks { remove, name } => {
            return crate::agent_hooks::command(paths, *remove, name.as_deref());
        }
        AgentCmd::Hosts { forget } => {
            let known = window_wall::known::Known::of(paths);
            print!("{}", hosts_command(&known, &config, forget.as_deref())?);
        }
        AgentCmd::Changed { ok } => print!("{}", window_box::changed_command(paths, *ok)?),
        AgentCmd::Event { .. } => {}
        AgentCmd::External {
            account,
            resume_from,
            resume,
            conversation,
            name,
            args,
        } => {
            let resume = match (resume_from, resume) {
                (Some(from), _) => Resume::From(from.clone()),
                (None, true) => Resume::Here(conversation.clone()),
                (None, false) => Resume::No,
            };
            return external_command(
                &config,
                config_path,
                paths,
                name,
                account.as_deref(),
                &resume,
                args,
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// What `termos agent presets` says of the sandbox.
fn how_it_runs(p: &external::Preset) -> &'static str {
    let program = p.command.first().map(Path::new);
    let program = program.and_then(Path::file_stem).and_then(|f| f.to_str());
    match (p.sandbox, p.network) {
        (false, _) => "not sandboxed",
        (true, AgentNetwork::Ask | AgentNetwork::Record) if !cfg!(target_os = "linux") => {
            "does not start: TermOS can watch its addresses on Linux only"
        }
        (true, _) if program.is_some_and(external::keeps_its_own) => {
            "its own sandbox, for its commands only"
        }
        (true, AgentNetwork::Open) => "sandboxed",
        (true, AgentNetwork::Off) => "sandboxed, no network",
        (true, AgentNetwork::Ask) => "sandboxed, asks for new addresses",
        (true, AgentNetwork::Record) => "sandboxed, addresses written down",
    }
}

/// `termos agent hosts`: the text for the user.
fn hosts_command(
    known: &window_wall::known::Known,
    config: &Config,
    forget: Option<&str>,
) -> anyhow::Result<String> {
    use std::fmt::Write as _;
    use window_wall::known::{Entry, How};
    let presets = external::presets(&config.agents.external);
    let who = |cli: &str| {
        let preset = presets.get(cli);
        preset.map_or_else(|| cli.to_owned(), |p| p.description.clone())
    };
    let line = |e: &Entry| {
        let (folder, who) = (e.folder.display(), who(&e.cli));
        let inward = e.inward.map(|ip| format!(", at {ip} in your own network"));
        let inward = inward.unwrap_or_default();
        format!("  {:<28} {who} in {folder}{inward}\n", e.host)
    };
    let mut out = String::new();
    if let Some(host) = forget {
        // As it is kept, however it is typed.
        let target = termos_core::hosts::Target::of_authority(host.trim(), Some(443));
        let host = target.map_or_else(|_| host.to_owned(), |t| t.to_string());
        let gone = known
            .forget(|e| e.host == host)
            .context("cannot change TermOS's list")?;
        if gone.is_empty() {
            bail!("{host} is not in the list: `termos agent hosts` shows it");
        }
        out.push_str("Forgotten. You are asked again before these:\n");
        gone.iter().for_each(|e| out.push_str(&line(e)));
        return Ok(out);
    }
    let all = known.all().context("cannot read TermOS's list")?;
    let (reached, always): (Vec<_>, Vec<_>) = all.iter().partition(|e| e.how == How::Reached);
    if always.is_empty() {
        out.push_str("You have not said \"Always here\" to any address.\n");
    } else {
        out.push_str("You said \"Always here\" to:\n");
        always.iter().for_each(|e| out.push_str(&line(e)));
        out.push_str("Take one back: termos agent hosts --forget HOST\n");
    }
    if !reached.is_empty() {
        writeln!(
            out,
            "\nReached while `network = \"record\"` was set (nothing is allowed by this):"
        )?;
        reached.iter().for_each(|e| out.push_str(&line(e)));
    }
    Ok(out)
}

/// In a TermOS window: the outcome stays until Enter.
pub(crate) fn pause(wait: bool, result: anyhow::Result<ExitCode>) -> anyhow::Result<ExitCode> {
    if !wait {
        return result;
    }
    let code = result.unwrap_or_else(|e| {
        eprintln!("termos: {e:#}");
        ExitCode::FAILURE
    });
    println!("\n[press Enter to close]");
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    Ok(code)
}

/// Which conversation an agent window continues.
enum Resume {
    No,
    /// The folder's latest, from another account (D-097).
    From(String),
    /// The folder's latest in its own account, or this one (D-115).
    Here(Option<String>),
}

/// The plugin with the language servers for a Claude Code window in `dir`
/// (D-134): only where the user lets them run the project's build scripts.
fn claude_servers(paths: &Paths, dir: &Path) -> Option<PathBuf> {
    use termos_devkit::{claude_lsp, editor, lang, mise, trust};
    let mise = mise::find(&paths.data_dir)?;
    let program = mise.path.clone();
    let have = lang::installed(&mut lang::MiseRunner { mise }).ok()?;
    let (all, _) = editor::resolve(&program, &have);
    let servers = claude_lsp::servers_for(&all, dir);
    if servers.is_empty() {
        return None;
    }
    let names: Vec<&str> = servers.iter().map(|s| s.name.as_str()).collect();
    let check = trust::language_servers(Some(&paths.data_dir), dir);
    if !crate::trust_cmd::settle_servers(paths, &check, &names).unwrap_or(false) {
        return None;
    }
    claude_lsp::write(&paths.data_dir, &servers)
        .inspect_err(|e| eprintln!("termos: no language servers for Claude Code: {e}"))
        .ok()
}

fn external_command(
    config: &Config,
    config_path: &Path,
    paths: &Paths,
    name: &str,
    account: Option<&str>,
    resume: &Resume,
    args: &[String],
) -> anyhow::Result<ExitCode> {
    let presets = external::presets(&config.agents.external);
    let Some(preset) = presets.get(name) else {
        let names: Vec<&str> = presets.keys().map(String::as_str).collect();
        bail!(
            "no external agent named {name} (there are {})",
            names.join(", ")
        );
    };
    // Claude Code and Codex: TermOS's own install, or offered when there
    // is none (D-094).
    let mut preset = preset.clone();
    let mut chosen = None;
    let mut program = preset.command.first().cloned().unwrap_or_default();
    if preset.sandbox && window_box::shows_what_runs_outside(&program, args) {
        preset.sandbox = false;
        preset.network = AgentNetwork::Open;
        // Also in the session: the window's program covers it at once.
        window_box::tell(window_box::RUNS_OUTSIDE, true);
    }
    // Codex on a model on this computer (D-160).
    let is_here = |model: &str| {
        let all = crate::local_provider::models(config);
        all.iter().any(|m| m == model)
    };
    let local = codex_local::asked(name, &program, account, args, &is_here)?;
    let args = local.as_ref().map_or(args, |l| l.args);
    let mut model = None;
    let resolved = if let Some(asked) = &local {
        if matches!(resume, Resume::From(_)) {
            bail!(codex_local::NOT_FROM_THERE);
        }
        if preset.sandbox && preset.network == AgentNetwork::Off {
            return pause(asked.window, Err(anyhow::anyhow!(codex_local::CUT_OFF)));
        }
        let Some(ready) = codex_local::open(paths, config, config_path, asked)? else {
            return Ok(ExitCode::FAILURE);
        };
        // What the user has set for their own Codex (a model, a profile) does
        // not count here.
        "codex".clone_into(&mut program);
        preset.command = vec![program.clone()];
        preset.command.extend(ready.options);
        model = termos_core::hosts::Target::of_url(&ready.url).ok();
        Resolved::Launch(Box::new(ready.launch))
    } else {
        crate::coding_agents::resolve_external(paths, config, &program, account)?
    };
    if matches!(resolved, Resolved::NotHere) {
        return Ok(ExitCode::SUCCESS);
    }
    if let Resolved::Launch(launch) = resolved {
        let here = std::env::current_dir()?;
        match resume {
            Resume::No => {}
            Resume::From(from) => preset.command.extend(crate::coding_agents::continue_args(
                paths, &launch, from, &here,
            )?),
            Resume::Here(id) => preset
                .command
                .extend(crate::coding_agents::resume_args_here(
                    &launch,
                    id.as_deref(),
                    &here,
                )),
        }
        let mut launch = launch;
        // The user just chose this account in TermOS: Claude Code would
        // ask the same again, with ways to sign in as someone else (since
        // 2.1.339, D-132). Not for restores, where nobody has.
        if matches!(resume, Resume::From(_)) && program == Tool::Claude.name() {
            launch
                .env
                .push(("CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG".into(), "1".into()));
        }
        if let Some(tool) = Tool::from_name(&program) {
            let given: Vec<std::ffi::OsString> = preset.command[1..]
                .iter()
                .chain(args)
                .map(Into::into)
                .collect();
            if let Some(flag) = crate::shim::codex_flag(
                paths,
                tool,
                &launch.program,
                &given,
                // The shared server would have another window's address, and
                // it runs outside of the sandbox.
                config.agents.codex_daemon && local.is_none() && !preset.sandbox,
            ) {
                preset.command.insert(1, flag.to_owned());
            }
        }
        if config.agents.claude_lsp
            && program == Tool::Claude.name()
            && let Some(plugin) = claude_servers(paths, &here)
        {
            // As one word: before 2.1.76 the option took every word after
            // it, the first message too.
            preset
                .command
                .insert(1, format!("--plugin-dir={}", plugin.display()));
        }
        preset.command[0] = launch.program.display().to_string();
        // Agent windows mark when they need you (D-116), also for
        // accounts made before TermOS had hooks.
        if let Some(a) = &launch.account {
            crate::agent_hooks::ensure(config, a);
            crate::coding_agents::refresh(a);
        }
        chosen = Some(launch);
    }
    let account = chosen.as_ref().and_then(|l| l.account.as_ref());
    let own = account.and_then(|a| a.dir.clone());
    let home = home();
    // Also by its whole path, or behind another program by the preset's name:
    // its settings are run all the same.
    let file = Path::new(&program).file_stem().and_then(|f| f.to_str());
    let tool = file
        .and_then(Tool::from_name)
        .or_else(|| Tool::from_name(name));
    let get = &crate::coding_agents::env;
    let elsewhere = tool.filter(|t| {
        let named = Account::variable(*t).and_then(get);
        own.is_none() && named.is_some_and(|v| !v.is_empty())
    });
    if own.is_some() || elsewhere.is_some() {
        // The default account's folder is another one's, also where the config
        // names it for that one's windows. What else the user named counts.
        let real = |p: &PathBuf| termos_ai::policy::expand_home(p, home.as_deref());
        let default: Vec<PathBuf> = external::own_paths(&program).iter().map(real).collect();
        let before = preset.write_paths.len();
        preset.write_paths.retain(|p| !default.contains(&real(p)));
        // Or a variable of the user's puts it elsewhere.
        if let Some(t) = elsewhere.filter(|_| preset.write_paths.len() < before) {
            let there = termos_devkit::accounts::default_home(t, get, home.as_deref());
            preset.write_paths.extend(there);
        }
    }
    // Its conversations and a renewed sign-in are kept there.
    preset.write_paths.extend(own.clone());
    let claude = tool == Some(Tool::Claude);
    if claude {
        // Sign-ins of the Console, renewed there.
        let profiles = crate::harness_cmd::anthropic_profiles(home.as_deref());
        preset.write_paths.extend(profiles);
    }
    let here = std::env::current_dir()?;
    let helper = std::env::current_exe().ok();
    if preset.sandbox {
        // What goes wrong besides: the window is the program's.
        let _ = termos_core::log::init_file_logging(&paths.log_dir(), "window");
    }
    let caps = sandbox::probe_now(helper.as_deref());
    let watched = preset.network.is_watched();
    let terminal = std::io::stdin().is_terminal();
    if watched && let Some(why) = window_wall::refused(&preset, tool, args, &caps) {
        // Rather none than one that is less than it seems.
        return pause(terminal, Err(anyhow::anyhow!(why)));
    }
    if let Some(tool) = tool.filter(|t| preset.sandbox && external::keeps_its_own(t.name())) {
        window_box::tell(&window_box::holds_itself(&mut preset, tool, args), true);
    }
    let preset = &preset;
    let recordings = config.record.folder(config_path);
    let private = sandbox::private_from_clis(paths, recordings.as_deref(), own.as_deref());
    if preset.sandbox {
        // What TermOS writes there while this window is open is hidden, too.
        let mine = |d: &&PathBuf| {
            [&paths.state_dir, &paths.runtime_dir]
                .iter()
                .any(|t| d.starts_with(t))
        };
        for dir in private.iter().filter(mine) {
            if let Err(e) = termos_core::paths::ensure_private_dir(dir) {
                tracing::warn!("{} cannot be hidden: {e}", dir.display());
            }
        }
    }
    let shared = account
        .map(|a| a.shared(get, home.as_deref()))
        .unwrap_or_default();
    let dir = match (account, tool) {
        (Some(a), _) => a.home(get, home.as_deref()),
        (None, Some(t)) => termos_devkit::accounts::default_home(t, get, home.as_deref()),
        (None, None) => None,
    };
    let window = window_box::Window {
        preset,
        caps: &caps,
        paths,
        home: home.as_deref(),
        here: &here,
        tool,
        folder: match tool {
            // Its settings are in a folder of the one that it writes in.
            Some(Tool::Antigravity) => dir.as_deref().and_then(Path::parent).map(Path::to_owned),
            _ => dir.clone(),
        },
        state: match account {
            Some(a) => a.claude_settings(get, home.as_deref()),
            None => termos_devkit::cli_agents::claude_settings(get, home.as_deref()),
        },
        account: tool.and_then(|t| {
            let own = |k: &str| {
                let all = chosen.iter().flat_map(|l| &l.env);
                all.rev().find(|(n, _)| n == k).map(|(_, v)| v.clone())
            };
            crate::agent_hooks::account_of(t, &|k| own(k).or_else(|| get(k)))
        }),
    };
    // Claude Code as the harness would start it: both go by its settings.
    let program = (claude && preset.sandbox && caps.bwrap.is_some()).then(|| {
        let launch = chosen.as_deref();
        termos_harness::backends::Program {
            path: preset.command.first().map(Into::into).unwrap_or_default(),
            env: launch.map(|l| l.env.clone()).unwrap_or_default(),
            unset: launch.map(|l| l.unset.clone()).unwrap_or_default(),
            config_dir: dir.clone(),
            around: helper
                .clone()
                .map(|helper| termos_harness::claude_box::Around {
                    helper,
                    paths: paths.clone(),
                    home: home.clone(),
                    record_dir: recordings.clone(),
                    state_file: window.state.clone(),
                    shared: Vec::new(),
                    profile: None,
                }),
            ..Default::default()
        }
    });
    // From before it can change them.
    let settings = program
        .as_ref()
        .map(termos_harness::claude_box::Window::begin);
    let settings = match settings.transpose() {
        Ok(s) => s,
        Err(why) if watched => {
            let why = window_wall::cannot(preset, &why);
            return pause(terminal, Err(anyhow::anyhow!(why)));
        }
        Err(why) => {
            tracing::warn!("what the window changes in its settings is not known: {why}");
            None
        }
    };
    let around = window_box::Around::of(&window);
    let mut own_dir = None;
    let walls = if watched {
        let made = match &settings {
            Some(s) => Ok(s.dir().to_owned()),
            None => termos_harness::claude_box::own_folder(paths)
                .map(|d| own_dir.insert(d).path().to_owned()),
        };
        let made = made.and_then(|dir| {
            window_wall::Walls::of(&window_wall::Window {
                preset,
                tool,
                paths,
                home: home.as_deref(),
                here: &here,
                claude: program.as_ref(),
                model,
                gate: around.gate(),
                dir: &dir,
            })
        });
        match made {
            Ok(w) => Some(w),
            Err(why) => {
                let why = window_wall::cannot(preset, &why);
                return pause(terminal, Err(anyhow::anyhow!(why)));
            }
        }
    } else {
        None
    };
    let preset = &external::Preset {
        command: match (&walls, preset.command.split_first()) {
            (Some(w), Some((program, rest))) => {
                let options = w.options(preset, tool);
                let first = std::iter::once(program.clone());
                first.chain(options).chain(rest.iter().cloned()).collect()
            }
            _ => preset.command.clone(),
        },
        ..preset.clone()
    };
    if preset.sandbox {
        around.say(&window);
    }
    for note in walls.iter().flat_map(|w| &w.notes) {
        window_box::tell(note, true);
    }
    let read_only = around.read_only();
    let mut place = external::Place {
        workspace: &here,
        home: home.as_deref(),
        private: &private,
        shared: &shared,
        gate: around.gate(),
        kept: &read_only,
        out_of_sight: &around.hidden,
        nested: false,
        walled: None,
    };
    // Codex makes one for each command without being told to, and where it does
    // not start it runs none. (Its other windows are as they were.)
    let own_sandbox = match tool {
        Some(Tool::Claude) => dir.is_some_and(|d| termos_harness::claude_sandbox::is_on(&d)),
        Some(Tool::Codex) => watched,
        _ => false,
    };
    if own_sandbox && preset.sandbox && caps.bwrap.is_some() {
        let network = walls.as_ref().map(window_wall::Walls::start).transpose();
        let nests = network.and_then(|n| {
            let place = external::Place {
                walled: n.as_ref(),
                ..place
            };
            nests(preset, place, &caps, helper.as_deref())
        });
        let who = &preset.description;
        match nests {
            Ok(()) => place.nested = true,
            Err(why) if claude => println!(
                "termos: Claude Code's own sandbox, which its settings switch on, does not start inside TermOS's ({why}): TermOS's alone holds its commands"
            ),
            Err(why) => println!(
                "termos: {who}'s own sandbox does not start inside TermOS's ({why}): it may refuse to run commands, or ask you before each"
            ),
        }
    }
    let line = || {
        let network = walls.as_ref().map(window_wall::Walls::start).transpose();
        let network = network.map_err(anyhow::Error::msg)?;
        let place = external::Place {
            walled: network.as_ref(),
            ..place
        };
        external::command_line(preset, args, place, &caps, helper.as_deref())
            .map_err(|e| anyhow::anyhow!(e))
    };
    let set = |cmd: &mut std::process::Command| {
        if let Some(launch) = &chosen {
            launch.apply(cmd);
        }
        if let Some(w) = &walls {
            w.apply(cmd);
        }
        around.apply(cmd);
    };
    let since = Instant::now();
    // Only where sockets are hidden can one of them go meanwhile.
    let boxed = preset.sandbox && caps.bwrap.is_some() && caps.masks;
    let ended = match window_box::run(&line, &set, boxed) {
        Ok(ended) => ended,
        // Its window would be gone before anybody could read why.
        Err(e) if watched => {
            let why = window_wall::cannot(preset, &format!("{e:#}"));
            return pause(terminal, Err(anyhow::anyhow!(why)));
        }
        Err(e) => return pause(terminal, Err(e)),
    };
    around.over();
    let changed = settings.map(termos_harness::claude_box::Window::over);
    let changed = changed.filter(|c| !c.is_empty()).map(|c| c.join("` and `"));
    if let Some(names) = changed {
        let text = format!(
            "`{names}` of Claude Code changed while its window was in the sandbox: what they say of addresses, proxies and the sign-in does not count for TermOS. Name hosts that are right in `hosts` ([agents.external.{}]) and claude-hosts ([harness]).",
            preset.name
        );
        window_box::tell(&text, true);
    }
    match ended {
        Ok(s) if s.success() => Ok(ExitCode::SUCCESS),
        Ok(s) => {
            // It never ran: its window would be gone before anybody could
            // read why.
            if chosen.is_some() && since.elapsed() < AT_ONCE && std::io::stdin().is_terminal() {
                eprintln!("\ntermos: {} ended at once ({s})", preset.description);
                crate::coding_agents::show_other_ways();
            }
            Ok(ExitCode::FAILURE)
        }
        Err(e) => {
            eprintln!("termos: cannot start {}: {e}", preset.command[0]);
            if Tool::from_name(name).is_some() {
                eprintln!("termos: install it with `termos agent install {name}`");
            } else if let Some(url) = preset.install {
                eprintln!("termos: install {} first: {url}", preset.description);
            }
            eprintln!("\n[press Enter to close]");
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Whether the sandbox that Claude Code makes for its commands starts in the
/// one around its window, else why not.
fn nests(
    preset: &external::Preset,
    place: external::Place<'_>,
    caps: &sandbox::Capabilities,
    helper: Option<&Path>,
) -> Result<(), String> {
    let bwrap = caps.bwrap.as_deref().ok_or("there is no bubblewrap")?;
    let probe = external::Preset {
        command: sandbox::around::nested_probe(bwrap),
        ..preset.clone()
    };
    let place = external::Place {
        nested: true,
        ..place
    };
    let mut left = sandbox::STARTS;
    loop {
        left -= 1;
        // Each time anew: what it hides can have gone meanwhile.
        let mut argv = external::command_line(&probe, &[], place, caps, helper)?;
        sandbox::as_trial(&mut argv);
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        let limit = std::time::Duration::from_secs(10);
        let out = termos_devkit::cli_agents::output_within(cmd, limit);
        let out = out.map_err(|e| e.to_string())?;
        let said = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            return Ok(());
        }
        if left == 0 || !sandbox::did_not_start(&said) {
            let line = said.lines().map(str::trim).find(|l| !l.is_empty());
            return Err(line.map_or_else(|| out.status.to_string(), str::to_owned));
        }
    }
}

pub(crate) fn audit_command(action: &AuditCmd, paths: &Paths) -> anyhow::Result<ExitCode> {
    let dir = audit::dir(&paths.state_dir);
    let hist = history::dir(&paths.state_dir);
    let check = |p: &Path| {
        let id = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let head = history::Saved::load(&hist, &id)
            .ok()
            .and_then(|s| s.audit_head);
        (id, audit::verify_with_head(p, head.as_deref()))
    };
    let resolve = |target: &str| -> PathBuf {
        let p = PathBuf::from(target);
        if p.exists() {
            p
        } else {
            dir.join(format!("{target}.jsonl"))
        }
    };
    match action {
        AuditCmd::List | AuditCmd::Verify { target: None } => {
            let logs = audit::list(&dir);
            if logs.is_empty() {
                println!("no audit logs in {}", dir.display());
            }
            let mut bad = 0;
            for p in logs {
                match check(&p) {
                    (id, Ok(v)) => println!("{id}  ok ({} entries)", v.entries),
                    (id, Err(e)) => {
                        bad += 1;
                        println!("{id}  TAMPERED: {e}");
                    }
                }
            }
            if bad > 0 && matches!(action, AuditCmd::Verify { .. }) {
                return Ok(ExitCode::FAILURE);
            }
        }
        AuditCmd::Verify { target: Some(t) } => {
            let p = resolve(t);
            match check(&p) {
                (id, Ok(v)) => println!("{id}  ok ({} entries)", v.entries),
                (id, Err(e)) => {
                    println!("{id}  TAMPERED: {e}");
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        AuditCmd::Show { session } => {
            let p = resolve(session);
            for e in audit::read(&p).with_context(|| format!("cannot read {}", p.display()))? {
                println!("{}", serde_json::to_string(&e)?);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn sandbox_command(
    action: &SandboxCmd,
    paths: &Paths,
    config_path: &Path,
) -> anyhow::Result<ExitCode> {
    if let SandboxCmd::Reset = action {
        #[cfg(windows)]
        {
            let plugins = paths.state_dir.join("plugins");
            let n =
                sandbox::reset(&paths.state_dir, &plugins).context("cannot reset the sandbox")?;
            println!("took back {n} folders and deleted the AppContainers of agents and plugins");
        }
        #[cfg(not(windows))]
        println!("nothing to reset: the sandbox here keeps no grants");
        return Ok(ExitCode::SUCCESS);
    }
    #[cfg(windows)]
    if let SandboxCmd::Run {
        plugin: true,
        workspace: Some(data),
        net,
        hide,
        command,
        ..
    } = action
    {
        // The server starts it where it is installed.
        let folder = std::env::current_dir()?;
        let config = Config::load(config_path).unwrap_or_default();
        let recordings = config.record.folder(config_path);
        let mut hidden = sandbox::hidden(paths, home().as_deref(), recordings.as_deref());
        hidden.extend(hide.iter().cloned());
        let code = sandbox::run_plugin(&sandbox::Plugin {
            data,
            folder: &folder,
            hidden: &hidden,
            net: *net,
            argv: command,
        });
        return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)));
    }
    let helper = std::env::current_exe().ok();
    let caps = sandbox::probe_now(helper.as_deref());
    match action {
        SandboxCmd::Reset => Ok(ExitCode::SUCCESS),
        SandboxCmd::Status => {
            println!(
                "{}",
                caps.describe(termos_core::config::agents::SandboxMode::Auto)
            );
            let hint = || sandbox::hint(&|f| std::fs::read_to_string(f).ok());
            if let Some(h) = caps.refused.as_ref().and_then(|_| hint()) {
                println!("{h}");
            } else if let Some(how) = caps.advice() {
                println!("{how}");
            }
            // Only Linux has something like it. Last: scripts read the
            // beginning.
            if cfg!(target_os = "linux") {
                match sandbox::limits_calls(helper.as_deref()) {
                    Ok(()) => println!(
                        "system calls: limited (perf, rr and other sandboxes do not work in it)"
                    ),
                    Err(why) => println!("system calls: not limited ({why})"),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        SandboxCmd::Run {
            net,
            write,
            read,
            hide,
            plugin,
            keep,
            keep_env,
            git,
            workspace,
            command,
        } => {
            use termos_core::config::agents::SandboxMode;
            let whole = caps.confinement(SandboxMode::Auto);
            if !plugin && whole != termos_ai::policy::Confinement::Full {
                // Of plugins the server tells the user.
                eprintln!("termos: {}", caps.describe(SandboxMode::Auto));
            }
            let here = std::env::current_dir()?;
            let workspace = workspace.clone().unwrap_or_else(|| here.clone());
            let home = home();
            let config = Config::load(config_path).unwrap_or_default();
            let mut hidden = sandbox::hidden(
                paths,
                home.as_deref(),
                config.record.folder(config_path).as_deref(),
            );
            hidden.extend(hide.iter().cloned());
            let spec = sandbox::Spec {
                workspace,
                writable: write.clone(),
                readable: read.clone(),
                hidden,
                hide_sockets: true,
                network: sandbox::Network::full(*net),
                cwd: here,
                keep_env: *keep_env,
                git_writable: *git,
            };
            // bubblewrap gets these below.
            let kept: &[PathBuf] = if caps.seatbelt { keep } else { &[] };
            let line = || {
                sandbox::wrap_keeping(
                    &spec,
                    kept,
                    &caps,
                    termos_core::config::agents::SandboxMode::Auto,
                    helper.as_deref(),
                    command,
                )
                .map_err(|e| anyhow::anyhow!(e))
            };
            // A check is not to fail because some program ended just now. The
            // server does the same for a plugin, whose process this becomes.
            if cfg!(target_os = "linux") && caps.bwrap.is_some() && caps.masks && keep.is_empty() {
                let ended = window_box::run(&line, &|_| {}, true)?;
                let status = ended.context("cannot run bubblewrap")?;
                #[cfg(unix)]
                let signal = std::os::unix::process::ExitStatusExt::signal(&status);
                #[cfg(not(unix))]
                let signal = None;
                let code = status.code().or(signal.map(|s: i32| 128 + s));
                return Ok(ExitCode::from(
                    code.and_then(|c| u8::try_from(c).ok()).unwrap_or(1),
                ));
            }
            let mut argv = line()?;
            // Paths to keep reachable inside hidden folders (a plugin's own
            // endpoint): bound again after the hiding.
            if caps.bwrap.is_some() && !keep.is_empty() {
                let at = argv
                    .iter()
                    .position(|a| a == "--chdir")
                    .unwrap_or(argv.len());
                let mut binds = Vec::new();
                for k in keep {
                    binds.extend([
                        "--bind".to_owned(),
                        k.display().to_string(),
                        k.display().to_string(),
                    ]);
                }
                argv.splice(at..at, binds);
            }
            let mut cmd = std::process::Command::new(&argv[0]);
            cmd.args(&argv[1..]);
            // Become the sandbox: whoever stops us (the server stopping a
            // plugin) stops what runs inside.
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                let err = cmd.exec();
                Err(anyhow::anyhow!("cannot run {}: {err}", argv[0]))
            }
            #[cfg(not(unix))]
            {
                let status = cmd
                    .status()
                    .with_context(|| format!("cannot run {}", argv[0]))?;
                Ok(ExitCode::from(
                    u8::try_from(status.code().unwrap_or(1)).unwrap_or(1),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `termos agent presets` promises no more than a window then does.
    #[test]
    fn a_preset_is_called_what_it_is() {
        let text = |claude: &str| {
            format!(
                "[agents.external.claude]\n{claude}\n[agents.external.gemini]\nsandbox = true\n"
            )
        };
        let of = |claude: &str, name: &str| {
            let c = Config::parse(&text(claude), Path::new("config.toml")).expect("valid");
            how_it_runs(&external::presets(&c.agents.external)[name])
        };
        assert_eq!(of("sandbox = false", "claude"), "not sandboxed");
        assert_eq!(of("", "gemini"), "sandboxed");
        let own = of("sandbox = true", "claude");
        assert_eq!(own.starts_with("its own"), cfg!(target_os = "macos"));
        let asks = of("sandbox = true\nnetwork = \"ask\"", "claude");
        let linux = cfg!(target_os = "linux");
        assert_eq!(asks == "sandboxed, asks for new addresses", linux);
        assert_eq!(asks.starts_with("does not start"), !linux);
    }
}
