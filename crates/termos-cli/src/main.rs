// SPDX-License-Identifier: GPL-3.0-or-later
//! `termos`: the TermOS command-line entry point.
//!
//! Like tmux, TermOS is a server and clients (DECISIONS.md D-029 to D-031).
//! The server is a daemon that owns the sessions and their programs; it is
//! started on demand by the first client and stops when its last session
//! ends. `termos` with no subcommand attaches to the session `main`,
//! creating it (and the server) if needed. Inside a TermOS pane, commands
//! such as `termos msg` and `termos detach` talk to the server and session
//! the pane belongs to (`$TERMOS`).

mod accounts_cmd;
mod agent_hooks;
mod agents;
mod answers;
mod antigravity;
mod background;
mod check_cmd;
mod client;
mod codex_local;
mod coding_agents;
mod devroot_cmd;
mod gallery_cmd;
mod harness_cmd;
mod images;
mod install;
#[cfg(all(target_os = "linux", feature = "kms"))]
mod kms;
mod launcher;
mod layout_cmd;
mod local_provider;
mod machine;
mod mcp_login;
mod models;
mod opener;
mod pane;
mod password;
mod permission;
mod pkg_cmd;
mod pr_cmd;
mod probe;
mod remote;
mod remote_desk;
mod review_cmd;
#[cfg(any(windows, test))]
mod shadow;
mod shim;
mod skills_cmd;
mod start_page;
mod status_cmd;
mod term_input;
mod tos;
mod trust_cmd;
mod tryboot;
mod undo_cmd;
mod update;
mod waiting;
mod wifi;
mod window_box;
mod window_wall;
mod worktree_cmd;

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use termos_core::config::{Config, DEFAULT_CONFIG};
use termos_core::paths::{Paths, server_name};
use termos_core::transport::{ConnectError, connect_frontend, control_call};
use termos_core::watch::ConfigWatcher;
use termos_core::wire::{ConnKind, Hello};
use termos_render::caps::Caps;
use termos_shell::keys::KeyTables;
use termos_shell::notify::Level;
use termos_shell::plugins::{Holds, PluginSandbox};
use termos_shell::server::{Server, ServerOptions};
use termos_shell::snapshot::describe_time;
use tokio::sync::mpsc;

/// Long version string, e.g. `0.0.0 (x86_64-unknown-linux-gnu)`.
const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("TERMOS_BUILD_TARGET"),
    ")"
);

/// The server name when neither `-L` nor `-S` is given.
const DEFAULT_SERVER: &str = "default";

/// TermOS: a terminal-first desktop environment.
///
/// Run without a subcommand to attach to the session "main" in this
/// terminal, starting it if needed. The prefix key is Ctrl+B (like tmux);
/// Ctrl+B d detaches, Ctrl+Space opens the command palette.
#[derive(Debug, Parser)]
#[command(name = "termos", version, long_version = LONG_VERSION)]
struct Cli {
    /// Use this config file instead of ~/.config/termos/config.toml.
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<PathBuf>,
    /// Server name: servers with different names are independent.
    #[arg(short = 'L', value_name = "NAME", global = true)]
    socket_name: Option<String>,
    /// Server socket path (overrides -L).
    #[arg(short = 'S', value_name = "PATH", global = true)]
    socket_path: Option<PathBuf>,
    /// Attach even inside another TermOS pane (nesting).
    #[arg(long, global = true)]
    force: bool,
    /// Draw on the screen directly (DRM/KMS) instead of in a terminal: the
    /// bare-metal console. Needs a build with the `kms` feature (Linux).
    #[arg(long)]
    kms: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Create a session and attach to it.
    #[command(alias = "new-session")]
    New {
        /// Session name (default: the first free number).
        #[arg(short = 's', value_name = "NAME")]
        name: Option<String>,
        /// Create it without attaching.
        #[arg(short = 'd')]
        detached: bool,
    },
    /// Attach to a session (default: the most recently used one).
    #[command(alias = "a", alias = "attach-session")]
    Attach {
        /// Session name or id ($N).
        #[arg(short = 't', value_name = "SESSION")]
        target: Option<String>,
    },
    /// Use the TermOS on another computer from here, over your own ssh: drawn
    /// by this terminal, and connected again by itself when the connection is
    /// lost.
    Remote {
        /// As ssh takes it: a name from ~/.ssh/config, or user@host.
        host: String,
        /// Session name there (default: the most recently used one, or a new one).
        #[arg(short = 't', value_name = "SESSION")]
        target: Option<String>,
        /// Put this program there first (`~/.local/bin/termos`), when that
        /// computer has the same system as this one.
        #[arg(long)]
        install: bool,
    },
    /// The other end of `termos remote`: joins its input and output to the
    /// server.
    #[command(hide = true)]
    Stream,
    /// Detach the clients of a session (default: this one, inside TermOS).
    #[command(alias = "detach-client")]
    Detach {
        #[arg(short = 's', value_name = "SESSION")]
        session: Option<String>,
    },
    /// List sessions, and saved sessions that can be restored.
    #[command(alias = "list-sessions")]
    Ls,
    /// End a session and every program in it (default: this one).
    KillSession {
        #[arg(short = 't', value_name = "SESSION")]
        target: Option<String>,
    },
    /// Stop the server. Its sessions are saved and can be restored.
    KillServer,
    /// Call a control-API method, e.g. `termos msg pane.split-right` or
    /// `termos msg notify.send '{"text": "hi"}'`. Prints the result as JSON.
    Msg {
        method: String,
        /// Parameters as a JSON object.
        params: Option<String>,
    },
    /// Restore saved sessions (all, or those named).
    Restore { names: Vec<String> },
    /// Run the server in the foreground (clients start it as a daemon).
    Server,
    /// Inspect the configuration.
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// Start a project from a template (`termos create --list` shows them).
    Create {
        /// e.g. go-cli, rust-cli, python-cli.
        template: Option<String>,
        /// The new (or empty) folder; default: the current one.
        dir: Option<PathBuf>,
        /// List the templates.
        #[arg(long)]
        list: bool,
    },
    /// Run one of the project's tasks (from termos.toml, mise, just, make,
    /// package.json or its language); without a name, list them.
    Task {
        name: Option<String>,
        /// Wait for Enter when it ends (TermOS's task panels).
        #[arg(long)]
        wait: bool,
    },
    /// The Git UI (lazygit), installed with mise when missing.
    Git,
    /// The dev rootfs: Debian 13, where apt installs compilers and system
    /// packages without the host's root.
    Devroot {
        #[command(subcommand)]
        action: devroot_cmd::DevrootCmd,
    },
    /// Packages from mise, the dev rootfs, the system's package manager
    /// and Podman: list, search, install, remove, upgrade.
    Pkg {
        #[command(subcommand)]
        action: pkg_cmd::PkgCmd,
    },
    /// Edit files with the editor `[dev] editor` names (TermOS's Neovim by
    /// default, set up with the installed language servers).
    Edit { files: Vec<String> },
    /// Programming languages, through mise: runtimes, language servers,
    /// debuggers.
    Lang {
        #[command(subcommand)]
        action: LangCmd,
    },
    /// API keys for agents, in the OS keyring or the secrets file.
    Secret {
        #[command(subcommand)]
        action: agents::SecretCmd,
    },
    /// AI agents: providers' models, saved conversations, external agents.
    Agent {
        #[command(subcommand)]
        action: agents::AgentCmd,
    },
    /// Several accounts of Claude Code and Codex CLI, and which is in use.
    Account {
        /// Wait for Enter when it ends (TermOS's windows).
        #[arg(long)]
        wait: bool,
        #[command(subcommand)]
        action: accounts_cmd::AccountCmd,
    },
    /// Layout files: a project's workspaces, splits, folders and
    /// commands in one file (D-120).
    Layout {
        #[command(subcommand)]
        action: layout_cmd::LayoutCmd,
    },
    /// Saved commands (`[[snippets]]`): list them, or type one.
    Snippet {
        #[command(subcommand)]
        action: layout_cmd::SnippetCmd,
    },
    /// Play a pane recording (`.cast`, prefix R) back in this terminal.
    Play {
        file: PathBuf,
        /// Faster (2) or slower (0.5) than recorded.
        #[arg(long, default_value_t = 1.0)]
        speed: f64,
        /// Pauses longer than this many seconds are cut to it.
        #[arg(long, value_name = "SECS")]
        idle_limit: Option<f64>,
    },
    /// A git worktree per task: its own branch, folder, ports and
    /// workspace; reviewed, then merged, opened as a pull request or
    /// discarded.
    Worktree {
        /// Wait for Enter when it ends (TermOS's windows).
        #[arg(long)]
        wait: bool,
        #[command(subcommand)]
        action: worktree_cmd::WorktreeCmd,
    },
    /// The pull request of a checkout: how its checks stand and what was
    /// written to it, once or for a while.
    Pr {
        #[command(subcommand)]
        action: pr_cmd::PrCmd,
    },
    /// Commit in your own checkout: shows what changed and asks, then runs
    /// git's commit with your hooks and editor.
    Commit(review_cmd::CommitArgs),
    /// Take back an agent's turn, or one of its files: shows what would
    /// change and asks.
    Undo(undo_cmd::UndoArgs),
    /// Run the project's checks (its tests, linter and type check) in the
    /// sandbox, also on code an agent has just written.
    ///
    /// Exits with 0 when they passed, 1 when one failed, and 3 when nothing
    /// or not all of it could be checked.
    Check(check_cmd::CheckArgs),
    /// Whether a repository may run its own hooks, MCP servers, setup
    /// commands and tasks when agents work there, and whether TermOS's agent
    /// works by its rules.
    Trust(trust_cmd::TrustArgs),
    /// MCP servers: TermOS's own for Claude Code and Codex CLI (serve,
    /// register, unregister), and those of TermOS's agent (login, logout,
    /// list).
    Mcp {
        #[command(subcommand)]
        action: agents::McpCmd,
    },
    /// The coding harness: one plan over Claude Code, Codex and API
    /// models, each task routed to the model that suits it.
    Harness {
        #[command(subcommand)]
        action: harness_cmd::HarnessCmd,
    },
    /// TermOS's skills, which teach Claude Code, Codex and the other
    /// coding CLIs to use TermOS.
    Skills {
        #[command(subcommand)]
        action: skills_cmd::SkillsCmd,
    },
    /// The agents' tamper-evident audit logs.
    Audit {
        #[command(subcommand)]
        action: agents::AuditCmd,
    },
    /// The sandbox for agents' commands, checks and plugins (docs/sandbox.md).
    Sandbox {
        #[command(subcommand)]
        action: agents::SandboxCmd,
    },
    /// Local models: search Hugging Face, check what fits this machine,
    /// download, list, remove.
    Model {
        #[command(subcommand)]
        action: models::ModelCmd,
    },
    /// The local model server: an OpenAI-compatible endpoint that starts
    /// models on demand.
    Models {
        #[command(subcommand)]
        action: models::ModelsCmd,
    },
    /// From the live ISO: install TermOS onto a whole disk (D-080).
    Install(install::InstallArgs),
    /// Updates on a TermOS image: check GitHub Releases, install into the
    /// other root slot, restart (D-078).
    Update {
        #[command(subcommand)]
        action: update::UpdateCmd,
    },
    /// Themes, layouts and widgets from the signed gallery (D-126).
    Gallery {
        #[command(subcommand)]
        action: gallery_cmd::GalleryCmd,
    },
    /// Move TermOS's settings to another machine: export them to an
    /// archive, import one (D-126).
    Settings {
        #[command(subcommand)]
        action: gallery_cmd::SettingsCmd,
    },
    /// Shell completions, printed for the packages (bash, zsh, fish,
    /// powershell, elvish).
    #[command(hide = true)]
    Completions { shell: clap_complete::Shell },
    /// The man page (roff), printed for the packages.
    #[command(hide = true)]
    Man,
    /// On a TermOS image: the lock screen's password (the user's system
    /// password, D-124).
    Password {
        /// Have no password: anyone at the keyboard can unlock.
        #[arg(long)]
        remove: bool,
    },
    /// The root side of updates and installs, run through sudo (D-078).
    #[command(hide = true)]
    System {
        #[command(subcommand)]
        action: update::SystemCmd,
    },
    /// Diagnostics.
    #[command(hide = true)]
    Debug {
        #[command(subcommand)]
        what: DebugCmd,
    },
}

#[derive(Debug, Subcommand)]
enum LangCmd {
    /// Show every language and what is installed.
    #[command(alias = "ls")]
    List,
    /// Install languages (`go`, `python@3.12`, …) with their language
    /// servers and debuggers; the runtime becomes your default.
    Install {
        #[arg(required = true, value_name = "LANG[@VERSION]")]
        langs: Vec<String>,
    },
    /// Pin a language version for the project in a folder (writes
    /// `mise.toml`).
    Use {
        /// The language (`termos lang list` shows them), with a version
        /// for its runtime if you want one.
        #[arg(value_name = "LANG[@VERSION]")]
        lang: String,
        /// The project folder (default: the current one).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Uninstall a version, or (without one) the language with its
    /// servers and debugger.
    #[command(alias = "rm")]
    Remove {
        /// The language (`termos lang list` shows them), with a version
        /// for its runtime if you want one.
        #[arg(value_name = "LANG[@VERSION]")]
        lang: String,
    },
    /// Check a language from start to finish: install it, create its
    /// template project, build, run and test it, then start its language
    /// servers in TermOS's Neovim and its debugger (what the language CI
    /// runs).
    Check {
        /// The language (`termos lang list` shows them), with a version
        /// for its runtime if you want one.
        #[arg(value_name = "LANG[@VERSION]")]
        lang: String,
        /// Where to create the project (new or empty). By default a
        /// scratch folder, removed when every step passed.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Seconds a language server or debugger may take to start.
        #[arg(long, default_value_t = 240)]
        timeout: u64,
    },
}

#[derive(Debug, Subcommand)]
enum DebugCmd {
    /// Ask this terminal what it can do and print what TermOS detects.
    Caps {
        /// Also print the terminal's raw replies (for test fixtures).
        #[arg(long)]
        raw: bool,
    },
    /// Print every key event as TermOS's client receives it, and what it
    /// sends on (for keys that repeat or go missing). Ctrl+C ends it.
    Keys,
    /// Print the hardware TermOS sees (what the system monitor shows).
    Hw,
    /// Try a TCP connection (can this sandbox reach the network?).
    Connect {
        /// `host:port`.
        addr: String,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCmd {
    /// Validate a config file (default: the active one) and report problems
    /// with their line and column.
    Check {
        /// File to check.
        path: Option<PathBuf>,
    },
    /// Print a commented config file with every default.
    Default,
    /// Print where the config file is read from.
    Path,
}

/// Which server a command talks to.
#[derive(Debug, Clone)]
struct Target {
    socket: PathBuf,
    /// The server's name (its snapshot directory).
    name: String,
    /// The session of the pane we run in, when it belongs to this server.
    session: Option<String>,
}

/// `$TERMOS` inside a pane: `<socket>,<server pid>,$<session id>`.
fn inside_termos() -> Option<(PathBuf, String)> {
    let value = std::env::var("TERMOS").ok()?;
    let mut parts = value.rsplitn(3, ',');
    let session = parts.next()?;
    let _pid = parts.next()?;
    let socket = parts.next()?;
    session
        .starts_with('$')
        .then(|| (PathBuf::from(socket), session.to_owned()))
}

/// The process of the server whose pane this runs in.
fn server_of_pane() -> Option<u32> {
    let value = std::env::var("TERMOS").ok()?;
    value.rsplit(',').nth(1)?.parse().ok()
}

fn resolve_target(cli: &Cli, paths: &Paths) -> anyhow::Result<Target> {
    let inside = inside_termos();
    let name_of = |p: &Path| server_name(p).unwrap_or_else(|| DEFAULT_SERVER.to_owned());
    let (socket, name) = if let Some(path) = &cli.socket_path {
        if cfg!(windows) && !path.to_string_lossy().starts_with(r"\\.\pipe\") {
            bail!(r"on Windows -S takes a pipe name, like \\.\pipe\termos-work");
        }
        (path.clone(), name_of(path))
    } else if let Some(name) = &cli.socket_name {
        if name.is_empty() || name.contains(['/', '\\']) {
            bail!("-L takes a name, not a path (use -S for a path)");
        }
        (paths.socket_path(name), name.clone())
    } else if let Some((socket, _)) = &inside {
        (socket.clone(), name_of(socket))
    } else {
        (paths.socket_path(DEFAULT_SERVER), DEFAULT_SERVER.to_owned())
    };
    let session = inside.filter(|(s, _)| *s == socket).map(|(_, id)| id);
    Ok(Target {
        socket,
        name,
        session,
    })
}

fn plan_ask(endpoint: &std::path::Path) -> ExitCode {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let served = rt.and_then(|rt| {
        let out = rt.block_on(termos_harness::asks::serve(
            endpoint,
            tokio::io::stdin(),
            tokio::io::stdout(),
        ));
        // Reading standard input cannot be given up.
        rt.shutdown_background();
        out
    });
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("termos plan-ask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    // Started through the `tos` link in a pane (D-085).
    if tos::invoked_as_tos() {
        return tos::main();
    }
    // Started as `claude` or `codex` through its link in a pane (D-097).
    if let Some(tool) = shim::invoked_as() {
        return shim::main(tool);
    }
    // The sandbox helper (D-061): Landlock, then the command in its place.
    // Its arguments are not TermOS's, so it is handled before parsing.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|a| a == "sandbox-exec") {
        let code = termos_ai::sandbox::helper_main(&args[2..]);
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    // The other end of a question of an agent in a plan (D-176): in its sandbox,
    // where TermOS's folders and settings are not.
    if let [_, word, endpoint] = args.as_slice()
        && word == termos_harness::asks::COMMAND
    {
        return plan_ask(std::path::Path::new(endpoint));
    }
    match run_cli(args) {
        Ok(code) => code,
        // The reader went away (`termos model list | head -1`).
        Err(e) if broken_pipe(&e) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("termos: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// `termos` with these arguments (the first is the program's name).
fn run_cli(args: impl IntoIterator<Item = String>) -> anyhow::Result<ExitCode> {
    let cli = Cli::parse_from(args);
    let paths = Paths::detect();
    let config_path = cli.config.clone().unwrap_or_else(|| paths.config_file());
    match &cli.command {
        Some(Cmd::Config { action }) => config_command(action, &config_path),
        Some(Cmd::Lang { action }) => lang_command(action, &paths),
        Some(Cmd::Edit { files }) => edit_command(files, &paths, &config_path),
        Some(Cmd::Create {
            template,
            dir,
            list,
        }) => create_command(template.as_deref(), dir.as_deref(), *list, &paths),
        Some(Cmd::Task { name, wait }) => task_command(name.as_deref(), *wait),
        Some(Cmd::Git) => git_command(&paths),
        Some(Cmd::Devroot { action }) => devroot_cmd::devroot_command(action, &paths),
        Some(Cmd::Pkg { action }) => pkg_cmd::pkg_command(action, &paths),
        Some(Cmd::Secret { action }) => agents::secret_command(action, &paths, &config_path),
        Some(Cmd::Agent { action }) => agents::agent_command(action, &paths, &config_path),
        Some(Cmd::Mcp { action }) => agents::mcp_command(action, &paths, &config_path),
        Some(Cmd::Skills { action }) => skills_cmd::skills_command(action, &paths, &config_path),
        Some(Cmd::Harness { action }) => harness_cmd::harness_command(action, &paths, &config_path),
        Some(Cmd::Account { wait, action }) => agents::pause(
            *wait,
            accounts_cmd::account_command(action, &paths, &config_path),
        ),
        Some(Cmd::Worktree { wait, action }) => agents::pause(
            *wait,
            worktree_cmd::worktree_command(action, &paths, &config_path),
        ),
        Some(Cmd::Pr { action }) => pr_cmd::pr_command(action, &paths, &config_path),
        Some(Cmd::Commit(args)) => {
            let done = review_cmd::commit_command(args, &paths, &config_path);
            agents::pause(args.wait && !review_cmd::closed(), done)
        }
        Some(Cmd::Undo(args)) => {
            let config = Config::load(&config_path).unwrap_or_default();
            undo_cmd::undo_command(args, &paths, &config)
        }
        Some(Cmd::Check(args)) => {
            let done = check_cmd::check_command(args, &paths, &config_path);
            agents::pause(args.wait, done)
        }
        Some(Cmd::Trust(args)) => trust_cmd::trust_command(args, &paths),
        Some(Cmd::Audit { action }) => agents::audit_command(action, &paths),
        Some(Cmd::Play {
            file,
            speed,
            idle_limit,
        }) => layout_cmd::play_command(file, *speed, *idle_limit),
        Some(Cmd::Sandbox { action }) => agents::sandbox_command(action, &paths, &config_path),
        Some(Cmd::Model { action }) => models::model_command(action, &paths, &config_path),
        Some(Cmd::Models { action }) => models::models_command(action, &paths, &config_path),
        Some(Cmd::Install(args)) => install::install_command(args),
        Some(Cmd::Update { action }) => update::update_command(action, &paths),
        Some(Cmd::System { action }) => update::system_command(action, &config_path),
        Some(Cmd::Password { remove }) => password::password_command(*remove),
        Some(Cmd::Gallery { action }) => gallery_cmd::gallery_command(action, &paths, &config_path),
        Some(Cmd::Settings { action }) => {
            gallery_cmd::settings_command(action, &paths, &config_path)
        }
        Some(Cmd::Completions { shell }) => {
            use clap::CommandFactory as _;
            use std::io::Write as _;
            // Into memory first: clap_complete panics on a closed pipe.
            let mut out = Vec::new();
            clap_complete::generate(*shell, &mut Cli::command(), "termos", &mut out);
            std::io::stdout().write_all(&out)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Man) => {
            use clap::CommandFactory as _;
            clap_mangen::Man::new(Cli::command()).render(&mut std::io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Debug {
            what: DebugCmd::Caps { raw },
        }) => debug_caps(*raw),
        Some(Cmd::Debug { what: DebugCmd::Hw }) => debug_hw(),
        Some(Cmd::Debug {
            what: DebugCmd::Keys,
        }) => debug_keys(),
        Some(Cmd::Debug {
            what: DebugCmd::Connect { addr },
        }) => debug_connect(addr),
        _ => resolve_target(&cli, &paths).and_then(|t| run(&cli, &paths, &config_path, &t)),
    }
}

/// Whether `e` is a write to a closed pipe.
fn broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

fn run(cli: &Cli, paths: &Paths, config_path: &Path, t: &Target) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir()
        .ok()
        .map(|d| d.display().to_string());
    match &cli.command {
        None if cli.kms => attach_kms(paths, config_path, t),
        None => {
            let mut hello = Hello::new(ConnKind::Frontend);
            hello.session = Some("main".into());
            hello.create = true;
            hello.cwd = cwd;
            attach(cli, paths, config_path, t, hello, true)
        }
        Some(Cmd::New { name, detached }) => {
            if !detached {
                attach_checks(cli)?;
            }
            ensure_server(paths, t, config_path)?;
            let created = call(t, "session.new", Some(json!({"name": name, "cwd": cwd})))?;
            if *detached {
                return Ok(ExitCode::SUCCESS);
            }
            let mut hello = Hello::new(ConnKind::Frontend);
            hello.session = created["name"].as_str().map(str::to_owned);
            attach(cli, paths, config_path, t, hello, false)
        }
        Some(Cmd::Attach { target }) => {
            let mut hello = Hello::new(ConnKind::Frontend);
            hello.session.clone_from(target);
            attach(cli, paths, config_path, t, hello, false)
        }
        Some(Cmd::Remote {
            host,
            target,
            install,
        }) => remote::run(cli, paths, t, host, target.as_deref(), *install),
        Some(Cmd::Stream) => {
            ensure_server(paths, t, config_path)?;
            remote::stream(t)
        }
        Some(Cmd::Detach { session }) => {
            let session = session.clone().or_else(|| t.session.clone()).context(
                "not inside TermOS: say which session to detach with -s NAME (`termos ls` lists them)",
            )?;
            call(t, "client.detach", Some(json!({"session": session})))?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Ls) => list(t),
        Some(Cmd::KillSession { target }) => {
            let session = target.clone().or_else(|| t.session.clone()).context(
                "not inside TermOS: say which session to kill with -t NAME (`termos ls` lists them)",
            )?;
            call(t, "session.kill", Some(json!({"session": session})))?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::KillServer) => {
            call(t, "server.kill", None)?;
            wait_gone(&t.socket);
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Msg { method, params }) => {
            let mut params: Option<Value> = params
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .context("the parameters must be JSON, e.g. '{\"text\": \"hi\"}'")?;
            // Inside a pane, methods act on that pane's session by default.
            if let Some(session) = &t.session {
                match &mut params {
                    None => params = Some(json!({"session": session})),
                    Some(Value::Object(m)) if !m.contains_key("session") => {
                        m.insert("session".into(), Value::from(session.as_str()));
                    }
                    _ => {}
                }
            }
            let result = call(t, method, params)?;
            if !result.is_null() {
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Restore { names }) => {
            let started = ensure_server(paths, t, config_path)?;
            let params = (!names.is_empty()).then(|| json!({"names": names}));
            match call(t, "session.restore", params) {
                Ok(r) => {
                    let restored: Vec<&str> = r["restored"]
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    println!("restored: {}", restored.join(", "));
                    for f in r["failed"].as_array().into_iter().flatten() {
                        eprintln!("termos: could not restore {}", f.as_str().unwrap_or("?"));
                    }
                    Ok(ExitCode::SUCCESS)
                }
                Err(e) => {
                    if started {
                        // Nothing to restore: do not leave an empty server.
                        let _ = call(t, "server.kill", None);
                    }
                    Err(e)
                }
            }
        }
        Some(Cmd::Server) => run_server(paths, config_path, t),
        Some(Cmd::Layout { action }) => layout_cmd::layout_command(action, paths, config_path, t),
        Some(Cmd::Snippet { action }) => layout_cmd::snippet_command(action, paths, config_path, t),
        Some(
            Cmd::Config { .. }
            | Cmd::Debug { .. }
            | Cmd::Lang { .. }
            | Cmd::Edit { .. }
            | Cmd::Create { .. }
            | Cmd::Task { .. }
            | Cmd::Git
            | Cmd::Devroot { .. }
            | Cmd::Pkg { .. }
            | Cmd::Secret { .. }
            | Cmd::Agent { .. }
            | Cmd::Mcp { .. }
            | Cmd::Skills { .. }
            | Cmd::Harness { .. }
            | Cmd::Account { .. }
            | Cmd::Worktree { .. }
            | Cmd::Pr { .. }
            | Cmd::Commit(_)
            | Cmd::Undo(_)
            | Cmd::Check(_)
            | Cmd::Trust(_)
            | Cmd::Audit { .. }
            | Cmd::Sandbox { .. }
            | Cmd::Model { .. }
            | Cmd::Models { .. }
            | Cmd::Install(_)
            | Cmd::Update { .. }
            | Cmd::System { .. }
            | Cmd::Password { .. }
            | Cmd::Gallery { .. }
            | Cmd::Settings { .. }
            | Cmd::Completions { .. }
            | Cmd::Man
            | Cmd::Play { .. },
        ) => Ok(ExitCode::SUCCESS),
    }
}

/// `termos debug caps`: what the attach-time probe finds in this terminal.
fn debug_caps(raw: bool) -> anyhow::Result<ExitCode> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("stdin and stdout must be a terminal");
    }
    let env = |k: &str| std::env::var(k).ok();
    let mut caps = Caps::from_env(env);
    let mut stdout = std::io::stdout();
    crossterm::terminal::enable_raw_mode().context("cannot set up the terminal")?;
    // A generous timeout: this is for finding out, not for speed.
    let probed = term_input::enable_vt_input()
        .and_then(|()| probe::run(&mut stdout, Duration::from_secs(2)));
    term_input::restore_console();
    let _ = crossterm::terminal::disable_raw_mode();
    let (replies, bytes) = probed.context("probing the terminal failed")?;
    caps.apply_replies(&replies);
    if let Ok((cols, rows)) = crossterm::terminal::size() {
        caps.derive_cell_px(cols, rows);
    }
    if !probe::enabled(env) {
        println!("note: the probe is off here (TERMOS_PROBE=0); environment only");
    } else if !replies.complete() {
        println!("note: no DA1 reply within 2 s; the replies below may be incomplete");
    }
    println!("image protocol: {}", caps.image_protocol());
    #[cfg(windows)]
    println!(
        "pictures from programs in panes: {}",
        if termos_term::pty::bundled_conpty() {
            "yes (the ConPTY beside termos.exe)"
        } else {
            "no: the system's ConPTY drops them; put the Windows zip's conpty.dll and OpenConsole.exe beside termos.exe"
        }
    );
    println!("{}", serde_json::to_string_pretty(&caps)?);
    if raw {
        println!("raw replies: {:?}", String::from_utf8_lossy(&bytes));
    }
    Ok(ExitCode::SUCCESS)
}

/// `PATH` for programs in panes: mise's shims and the fetched mise first
/// (D-053), so languages installed with `termos lang` run there.
fn pane_path(paths: &Paths) -> Option<(String, String)> {
    let get = |k: &str| std::env::var(k).ok();
    // Windows spells it `Path`; use the name the environment has.
    let key = std::env::vars_os()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .find(|k| k.eq_ignore_ascii_case("PATH"))
        .unwrap_or_else(|| "PATH".to_owned());
    let path = std::env::var_os(&key);
    let base = termos_devkit::mise::pane_path(&get, &paths.data_dir, path.as_ref()).or(path)?;
    // `tos` first (D-085), then mise's shims.
    let value = match tos::ensure_link(paths) {
        Some(dir) => std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&base)))
            .unwrap_or(base),
        None => base,
    };
    Some((key, value.to_string_lossy().into_owned()))
}

/// Runs `cmd`, becoming it on Unix.
fn run_as(mut cmd: std::process::Command, what: &str) -> anyhow::Result<ExitCode> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        bail!("cannot start {what}: {err}")
    }
    #[cfg(not(unix))]
    {
        let status = cmd
            .status()
            .with_context(|| format!("cannot start {what}"))?;
        Ok(if status.success() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}

/// `termos create <template> [dir]`.
fn create_command(
    template: Option<&str>,
    dir: Option<&Path>,
    list: bool,
    paths: &Paths,
) -> anyhow::Result<ExitCode> {
    use termos_devkit::templates;
    let names: Vec<&str> = templates::TEMPLATES.iter().map(|t| t.name).collect();
    if list || template.is_none() {
        for t in templates::TEMPLATES {
            println!("{:<14} {}", t.name, t.about);
        }
        return Ok(ExitCode::SUCCESS);
    }
    let name = template.unwrap_or_default();
    let t = templates::find(name)
        .with_context(|| format!("no template {name:?}; there are {}", names.join(", ")))?;
    let dir = match dir {
        Some(d) => d.to_owned(),
        None => std::env::current_dir()?,
    };
    let mut runner = if templates::needs_mise(t) {
        let mise = termos_devkit::mise::ensure(&paths.data_dir, &mut |m| println!("{m}"))?;
        Some(termos_devkit::lang::MiseRunner { mise })
    } else {
        None
    };
    let files = templates::create(
        t,
        &dir,
        runner
            .as_mut()
            .map(|r| r as &mut dyn termos_devkit::lang::Runner),
        &mut |m| println!("{m}"),
    )?;
    println!(
        "termos: created {} ({}) in {}: {}",
        templates::project_name(&dir),
        t.name,
        dir.display(),
        files
            .iter()
            .filter_map(|f| f.strip_prefix(&dir).ok())
            .map(|f| f.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!("termos: build, run and test with `termos task build|run|test` or the palette");
    Ok(ExitCode::SUCCESS)
}

/// `termos task [NAME] [--wait]`.
fn task_command(name: Option<&str>, wait: bool) -> anyhow::Result<ExitCode> {
    use termos_devkit::tasks;
    let here = std::env::current_dir()?;
    let pause = |code: ExitCode| -> anyhow::Result<ExitCode> {
        if wait {
            println!("\n[press Enter to close]");
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
        }
        Ok(code)
    };
    let project = match tasks::find(&here) {
        Ok(Some(p)) => p,
        Ok(None) => {
            eprintln!(
                "termos: no project in {} or above (no Cargo.toml, go.mod, package.json, … and no termos.toml)",
                here.display()
            );
            return pause(ExitCode::FAILURE);
        }
        Err(e) => {
            eprintln!("termos: {e}");
            return pause(ExitCode::FAILURE);
        }
    };
    let Some(name) = name else {
        println!("{} ({}):", project.root.display(), project.kind);
        let wide = |of: &dyn Fn(&str, &tasks::Task) -> usize, most: usize| {
            let all = project.tasks.iter().map(|(n, t)| of(n, t));
            all.max().unwrap_or(0).min(most)
        };
        let names = wide(&|n, _| n.chars().count(), 24);
        let commands = wide(&|_, t| t.command.chars().count(), 48);
        for (n, t) in &project.tasks {
            println!("  {n:<names$}  {:<commands$}  {}", t.command, t.from);
        }
        if project.tasks.is_empty() {
            println!("  no tasks");
        }
        for n in &project.notes {
            println!("{n}");
        }
        return Ok(ExitCode::SUCCESS);
    };
    let Some((name, task)) = project.task(name) else {
        let known: Vec<&str> = project.tasks.keys().map(String::as_str).collect();
        eprintln!(
            "termos: this {} project has no {name:?} task; it has {}",
            project.kind,
            if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            }
        );
        return pause(ExitCode::FAILURE);
    };
    let cmd = &task.command;
    // In a panel the command is a block of its own, as in a shell: copied,
    // read and marked as one (D-134). In a shell that marks its commands
    // these would end the shell's own block.
    let mark = |m: String| {
        if wait {
            print!("\x1b]{m}\x07");
        }
    };
    println!("{} ({})", project.root.display(), task.from);
    mark("133;A".into());
    print!("▶ ");
    mark("133;B".into());
    mark(format!("633;E;{}", mark_text(cmd)));
    println!("{cmd}");
    mark("133;C".into());
    std::io::stdout().flush().ok();
    let (program, args) = tasks::shell(cmd);
    let status = std::process::Command::new(program)
        .args(args)
        .current_dir(&project.root)
        .status();
    let code = status.as_ref().map_or(127, exit_code);
    mark(format!("133;D;{code}"));
    // What follows is TermOS's, not the command's output.
    mark("133;A".into());
    match status {
        Ok(s) if s.success() => println!("\n✓ {name} finished"),
        Ok(s) => println!("\n✗ {name} failed ({s})"),
        Err(e) => println!("\n✗ cannot run the shell: {e}"),
    }
    pause(ExitCode::from(code))
}

/// A command line for OSC 633 `E`.
fn mark_text(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    for c in command.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\x3b"),
            c if c.is_ascii_control() => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

/// A finished command's status as this program's own: what the command
/// said, or 128 and the signal that ended it, as shells do.
fn exit_code(s: &std::process::ExitStatus) -> u8 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(s) {
        return u8::try_from(128 + signal).unwrap_or(1);
    }
    match s.code() {
        // Windows' statuses can be larger: a failure stays one.
        Some(c) => u8::try_from(c).unwrap_or(1),
        None => 1,
    }
}

/// `termos git`: lazygit, installed with mise when missing.
fn git_command(paths: &Paths) -> anyhow::Result<ExitCode> {
    use termos_devkit::editor;
    let mise = termos_devkit::mise::ensure(&paths.data_dir, &mut |m| println!("{m}"))?;
    let path = mise.path.clone();
    let mut runner = termos_devkit::lang::MiseRunner { mise };
    let (_, version) =
        editor::ensure_tool(&editor::LAZYGIT, &mut runner, &mut |m| println!("{m}"))?;
    let mut cmd = std::process::Command::new(&path);
    cmd.args([
        "exec",
        &format!("{}@{version}", editor::LAZYGIT.spec),
        "--",
        "lazygit",
    ]);
    run_as(cmd, "lazygit")
}

/// `$VISUAL`, else `$EDITOR`, split into a program and its arguments.
fn env_editor() -> Option<(String, Vec<String>)> {
    ["VISUAL", "EDITOR"].into_iter().find_map(|k| {
        let v = std::env::var(k).ok()?;
        let mut words = v.split_whitespace().map(str::to_owned);
        let program = words.next()?;
        Some((program, words.collect()))
    })
}

/// `termos edit [FILE]…`: the editor `[dev] editor` names.
fn edit_command(files: &[String], paths: &Paths, config_path: &Path) -> anyhow::Result<ExitCode> {
    use termos_core::config::EditorChoice;
    use termos_devkit::editor;
    let choice = Config::load(config_path)
        .map(|c| c.dev.editor)
        .unwrap_or_default();
    let launch = match (choice, env_editor()) {
        (EditorChoice::Env | EditorChoice::Auto, Some((program, mut args))) => {
            args.extend(files.iter().cloned());
            editor::Launch {
                program: program.into(),
                args,
                env: Vec::new(),
            }
        }
        (EditorChoice::Env, None) => {
            bail!("[dev] editor = \"env\", but neither VISUAL nor EDITOR is set")
        }
        (choice, _) => {
            let mise = termos_devkit::mise::ensure(&paths.data_dir, &mut |m| println!("{m}"))?;
            let path = mise.path.clone();
            let mut runner = termos_devkit::lang::MiseRunner { mise };
            let get = |k: &str| std::env::var(k).ok();
            let mut say = |m: &str| println!("{m}");
            if choice == EditorChoice::Helix {
                editor::prepare_helix(&path, &mut runner, &get, files, &mut say)?
            } else {
                editor::prepare_nvim(&path, &mut runner, &get, files, &mut say)?
            }
        }
    };
    let mut cmd = std::process::Command::new(&launch.program);
    cmd.args(&launch.args)
        .envs(launch.env.iter().map(|(k, v)| (k, v)));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Become the editor: the terminal and signals are its.
        let err = cmd.exec();
        bail!("cannot start {}: {err}", launch.program.display())
    }
    #[cfg(not(unix))]
    {
        let status = cmd
            .status()
            .with_context(|| format!("cannot start {}", launch.program.display()))?;
        Ok(if status.success() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}

/// `termos lang …`.
fn lang_command(action: &LangCmd, paths: &Paths) -> anyhow::Result<ExitCode> {
    use termos_devkit::lang::{self, MiseRunner};
    use termos_devkit::langs;
    let find = |arg: &str| {
        let (name, version) = langs::split_version(arg);
        let names: Vec<&str> = langs::LANGUAGES.iter().map(|l| l.name).collect();
        langs::find(name)
            .map(|l| (l, version.map(str::to_owned)))
            .with_context(|| format!("no language {name:?}; TermOS knows {}", names.join(", ")))
    };
    let mise = termos_devkit::mise::ensure(&paths.data_dir, &mut |m| println!("{m}"))?;
    if mise.fetched {
        println!(
            "termos: using mise {} ({})",
            mise.version,
            mise.path.display()
        );
    }
    let mut runner = MiseRunner { mise };
    match action {
        LangCmd::List => {
            let installed = lang::installed(&mut runner)?;
            for row in lang::rows(&installed, &langs::platform()) {
                let versions = if row.versions.is_empty() {
                    "-".to_owned()
                } else {
                    row.versions.join(" ")
                };
                let tools: Vec<String> = row
                    .tools
                    .iter()
                    .map(|(n, ok)| format!("{n}{}", if *ok { "" } else { " (not installed)" }))
                    .collect();
                println!(
                    "{:<8} {:<34} {:<18} {}",
                    row.name,
                    row.title,
                    versions,
                    tools.join(", ")
                );
                if let Some(limit) = row.limit {
                    println!("{:<8} note: {limit}", "");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        LangCmd::Install { langs: wanted } => {
            let mut ok = true;
            for arg in wanted {
                let (l, version) = find(arg)?;
                println!("termos: installing {}", l.title);
                let report = lang::install(l, version.as_deref(), &langs::platform(), &mut runner)?;
                println!("termos: {}: installed {}", l.name, report.done.join(", "));
                for (spec, why) in &report.skipped {
                    println!("termos: {}: left out {spec}: {why}", l.name);
                }
                for (spec, what) in &report.failed {
                    ok = false;
                    eprintln!("termos: {}: {what} ({spec}) did not install", l.name);
                }
            }
            // Editors TermOS set up learn about the new servers.
            let path = runner.mise.path.clone();
            let get = |k: &str| std::env::var(k).ok();
            termos_devkit::editor::refresh(&path, &mut runner, &get)?;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        LangCmd::Use { lang: arg, dir } => {
            let (l, version) = find(arg)?;
            let dir = match dir {
                Some(d) => d.clone(),
                None => std::env::current_dir()?,
            };
            let at = lang::use_in(l, version.as_deref(), &dir, &mut runner)?;
            println!("termos: {} uses {at}", dir.display());
            Ok(ExitCode::SUCCESS)
        }
        LangCmd::Remove { lang: arg } => {
            let (l, version) = find(arg)?;
            let removed = lang::remove(l, version.as_deref(), &mut runner)?;
            println!("termos: removed {}", removed.join(", "));
            Ok(ExitCode::SUCCESS)
        }
        LangCmd::Check {
            lang: arg,
            dir,
            timeout,
        } => {
            use termos_devkit::check;
            let (l, version) = find(arg)?;
            let scratch = dir.is_none();
            let dir = dir.clone().unwrap_or_else(check::scratch_dir);
            let mise_path = runner.mise.path.clone();
            let platform = langs::platform();
            let get = |k: &str| std::env::var(k).ok();
            let mut say = |m: &str| println!("{m}");
            let steps = check::run(
                l,
                version.as_deref(),
                &mut check::Check {
                    mise_path: &mise_path,
                    mise: &mut runner,
                    get: &get,
                    platform: &platform,
                    dir: &dir,
                    timeout: Duration::from_secs(*timeout),
                    say: &mut say,
                },
            );
            let failed: Vec<&str> = steps
                .iter()
                .filter(|s| s.failed())
                .map(|s| s.name)
                .collect();
            if failed.is_empty() {
                println!("termos check: {} works on {platform}", l.title);
                if scratch && let Some(root) = dir.parent() {
                    let _ = std::fs::remove_dir_all(root);
                }
                Ok(ExitCode::SUCCESS)
            } else {
                eprintln!(
                    "termos check: {} failed on {platform} ({}); the project is in {}",
                    l.title,
                    failed.join(", "),
                    dir.display()
                );
                Ok(ExitCode::FAILURE)
            }
        }
    }
}

/// `termos debug hw`: the machine as `termos-hw` reads it, and one sample
/// taken a second later (CPU load needs two readings).
fn debug_connect(addr: &str) -> anyhow::Result<ExitCode> {
    use std::net::ToSocketAddrs as _;
    let target = addr
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve {addr}"))?
        .next()
        .with_context(|| format!("{addr} has no address"))?;
    match std::net::TcpStream::connect_timeout(&target, Duration::from_secs(3)) {
        Ok(_) => {
            println!("connected to {target}");
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            println!("cannot connect to {target}: {e}");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// `termos debug keys`: the bytes the terminal sends and what the client
/// decodes them into, in the same terminal modes and through the same
/// reader as when attached, so a key the terminal loses or repeats shows
/// here.
fn debug_keys() -> anyhow::Result<ExitCode> {
    use term_input::Incoming;
    use termos_core::input::decode::Input;

    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("stdin and stdout must be a terminal");
    }
    println!("Type; each key event is printed as it arrives. Ctrl+C ends.");
    crossterm::terminal::enable_raw_mode().context("cannot set up the terminal")?;
    let mut stdout = std::io::stdout();
    let result = term_input::enable_vt_input()
        .context("cannot set up the terminal")
        .and_then(|()| {
            // Buttons and drags but not every motion, which would flood
            // the screen; bracketed paste and focus reports.
            let _ = stdout.write_all(b"\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?1004h");
            let _ = stdout.flush();
            runtime()
        })
        .and_then(|rt| {
            rt.block_on(async {
                let mut reader = term_input::Reader::start(true)?;
                let mut n = 0u64;
                while let Some(incoming) = reader.next().await {
                    match incoming {
                        Incoming::Raw(bytes) => {
                            // Long pastes are cut short here.
                            let shown = &bytes[..bytes.len().min(160)];
                            let more = bytes.len() - shown.len();
                            let more = if more > 0 {
                                format!(" … ({more} more bytes)")
                            } else {
                                String::new()
                            };
                            print!("      bytes: {}{more}\r\n", shown.escape_ascii());
                        }
                        Incoming::Input(input) => {
                            if let Input::Key { key, .. } = &input
                                && *key == termos_core::input::KeyEvent::ctrl('c')
                            {
                                return Ok(());
                            }
                            n += 1;
                            let sent = if term_input::to_msg(input.clone()).is_some() {
                                ""
                            } else {
                                "  (not sent)"
                            };
                            print!("{n:>4}  {}{sent}\r\n", term_input::describe(&input));
                        }
                        Incoming::Resized => {
                            let size = crossterm::terminal::size()?;
                            print!("      resized: {size:?}\r\n");
                        }
                        Incoming::Closed => return Ok(()),
                        Incoming::Failed(e) => return Err(e).context("reading the terminal"),
                    }
                    let _ = std::io::stdout().flush();
                }
                Ok(())
            })
        });
    let _ = stdout.write_all(b"\x1b[?1004l\x1b[?2004l\x1b[?1006l\x1b[?1002l\x1b[?1000l");
    let _ = stdout.flush();
    term_input::restore_console();
    let _ = crossterm::terminal::disable_raw_mode();
    result?;
    Ok(ExitCode::SUCCESS)
}

fn debug_hw() -> anyhow::Result<ExitCode> {
    use termos_hw::Source;
    let mut sampler = termos_hw::Sampler::new().context("cannot read this machine")?;
    println!("{:#?}", sampler.inventory());
    for line in termos_hw::accel::detect().describe() {
        println!("{line}");
    }
    std::thread::sleep(Duration::from_secs(1));
    let mut sample = sampler.sample();
    sample.processes.truncate(5);
    println!("{sample:#?}");
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")
}

fn explain(t: &Target, e: ConnectError) -> anyhow::Error {
    match e {
        ConnectError::NoServer(_) => {
            anyhow::anyhow!("no server running on {}", t.socket.display())
        }
        other => anyhow::anyhow!("{other}"),
    }
}

/// One control call to the server.
fn call(t: &Target, method: &str, params: Option<Value>) -> anyhow::Result<Value> {
    runtime()?
        .block_on(control_call(&t.socket, method, params))
        .map_err(|e| explain(t, e))
}

/// The same, for who cannot wait longer than `limit`.
fn call_within(
    t: &Target,
    method: &str,
    params: Option<Value>,
    limit: Duration,
) -> anyhow::Result<Value> {
    let call = control_call(&t.socket, method, params);
    runtime()?
        .block_on(async { tokio::time::timeout(limit, call).await })
        .map_err(|_| anyhow::anyhow!("TermOS did not answer in {} s", limit.as_secs_f32()))?
        .map_err(|e| explain(t, e))
}

/// Starts the server daemon unless one is running. Returns whether it
/// started one.
fn ensure_server(paths: &Paths, t: &Target, config_path: &Path) -> anyhow::Result<bool> {
    if termos_core::local::probe(&t.socket) {
        return Ok(false);
    }
    let exe = std::env::current_exe().context("cannot find the termos executable")?;
    // Windows: from a copy, so the installed termos.exe can be replaced
    // while the server runs (D-086).
    #[cfg(windows)]
    let exe =
        shadow::server_exe(&paths.data_dir.join("bin").join("server"), &exe).unwrap_or_else(|e| {
            tracing::warn!("running the server from {} itself: {e}", exe.display());
            exe.clone()
        });
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("server")
        .arg("-S")
        .arg(&t.socket)
        .arg("--config")
        .arg(config_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = spawn_daemon(&mut cmd).context("cannot start the server")?;
    // Startup takes milliseconds; this loop only runs until then.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if termos_core::local::probe(&t.socket) {
            // Reap it if it exits before we do.
            std::thread::spawn(move || child.wait());
            return Ok(true);
        }
        if let Some(status) = child.try_wait()? {
            // Another client may have started a server at the same moment.
            if termos_core::local::probe(&t.socket) {
                return Ok(false);
            }
            bail!(
                "the server did not start ({status}); see the server log in {}",
                paths.log_dir().display()
            );
        }
        if Instant::now() > deadline {
            bail!("the server did not start within 10 seconds");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Starts a program so it outlives this one and its terminal. On Unix the
/// server calls `setsid` itself.
#[cfg(not(windows))]
fn spawn_daemon(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    cmd.spawn()
}

/// Starts the server so it outlives this terminal: with a hidden console
/// of its own (no window pops up, nor for what it starts), in its own process group (Ctrl+C here never reaches it), and
/// outside our job object if allowed (SSH and some IDE terminals kill
/// their job's processes when the session ends).
#[cfg(windows)]
fn spawn_daemon(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    keep_std_handles_to_ourselves();
    match cmd
        .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
    {
        // The job does not allow breaking away: start inside it.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            cmd.creation_flags(flags).spawn()
        }
        other => other,
    }
}

/// Stops the daemon from inheriting our standard handles. A Windows child
/// inherits every inheritable handle, whatever its own stdio is; a server
/// holding the write end of a pipe our caller reads (`$out = termos
/// restore`) would keep that caller waiting for end of file for as long as
/// the server runs. We start no other children, so nothing else needs them
/// to be inheritable.
#[cfg(windows)]
#[allow(unsafe_code)]
fn keep_std_handles_to_ourselves() {
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle has no preconditions; it returns null or
        // INVALID_HANDLE_VALUE when there is no such handle (checked below).
        let handle = unsafe { GetStdHandle(which) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: `handle` is one of our own standard handles, valid for
        // the life of the process; this only clears its inherit flag. A
        // failure leaves the flag as it was, which is no worse than before.
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// How well the sandbox holds plugins here.
fn holds(termos: &Path) -> Holds {
    holds_with(termos_ai::sandbox::probe(Some(termos)))
}

fn holds_with(caps: &termos_ai::sandbox::Capabilities) -> Holds {
    use termos_ai::policy::Confinement;
    let why = caps.missing().unwrap_or_default();
    match caps.confinement(termos_core::config::agents::SandboxMode::Auto) {
        Confinement::Full if caps.masks || caps.seatbelt => Holds::Full,
        Confinement::Full => Holds::Partly("bubblewrap is older than 0.5.0".into()),
        Confinement::Partial => Holds::Partly(why),
        Confinement::None => Holds::No(why),
    }
}

/// Waits briefly for a stopping server to remove its socket.
fn wait_gone(socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while termos_core::local::exists(socket) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Refuses to attach where a client cannot work.
fn attach_checks(cli: &Cli) -> anyhow::Result<()> {
    if let Ok(value) = std::env::var("TERMOS")
        && !cli.force
    {
        let pid = value.split(',').nth(1).unwrap_or(&value).to_owned();
        bail!(
            "already running inside TermOS (server pid {pid}); nesting is usually a mistake, use --force to do it anyway"
        );
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("stdin and stdout must be a terminal (run `termos --help` for other commands)");
    }
    // The client writes escape sequences directly; this also turns on VT
    // processing for the console.
    #[cfg(windows)]
    if !crossterm::ansi_support::supports_ansi() {
        bail!(
            "this console does not understand terminal escape sequences; use Windows Terminal (Windows 10 1809 or later)"
        );
    }
    Ok(())
}

/// Connects this terminal to a session and runs the client until it is
/// detached or the session ends.
fn attach(
    cli: &Cli,
    paths: &Paths,
    config_path: &Path,
    t: &Target,
    hello: Hello,
    start_server: bool,
) -> anyhow::Result<ExitCode> {
    attach_checks(cli)?;
    if start_server {
        ensure_server(paths, t, config_path)?;
    }
    if let Err(e) = termos_core::log::init_file_logging(&paths.log_dir(), "termos") {
        eprintln!("termos: logging disabled: {e}");
    }
    let runtime = runtime()?;
    let (_, end) = runtime
        .block_on(connect_frontend(&t.socket, &hello))
        .map_err(|e| explain(t, e))?;
    let caps = Caps::from_env(|k: &str| std::env::var(k).ok());
    show(&runtime, t, end, caps, None)
}

/// Runs the client in this terminal on a connection that is there.
fn show(
    runtime: &tokio::runtime::Runtime,
    t: &Target,
    end: termos_core::transport::ClientEnd,
    mut caps: Caps,
    again: Option<&dyn client::Again>,
) -> anyhow::Result<ExitCode> {
    let env = |k: &str| std::env::var(k).ok();
    let probe = probe::enabled(env).then(|| probe::timeout(caps.remote));

    let mut stdout = std::io::stdout();
    let (guard, replies) =
        client::TerminalGuard::enter(&mut stdout, probe).context("cannot set up the terminal")?;
    caps.apply_replies(&replies);
    // In a pane of the same server, which knows its agents: what this said of
    // them would be a state of that pane too, and hold itself up for ever.
    caps.program_status &= t.session.is_none();
    if let Ok((cols, rows)) = crossterm::terminal::size() {
        caps.derive_cell_px(cols, rows);
    }
    tracing::info!(
        "terminal: {:?}, images: {}, {:?}",
        caps.terminal,
        caps.image_protocol(),
        caps
    );
    let typeahead = probe::typeahead(&replies);
    let (kitty, status) = (guard.kitty_keyboard(), guard.program_status());
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        client::restore_terminal(kitty, status);
        default_hook(info);
    }));
    let ended = {
        let mut out = stdout.lock();
        runtime.block_on(client::run(end, caps, kitty, typeahead, again, &mut out))
    };
    drop(guard);
    let mut stdout = std::io::stdout();
    match ended.context("terminal I/O failed")? {
        client::Ended::Detached(session) => {
            let _ = writeln!(
                stdout,
                "[detached (from session {})]",
                remote::plain(&session)
            );
        }
        client::Ended::Exited(reason) => {
            let _ = writeln!(stdout, "[exited: {}]", remote::plain(&reason));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `termos --kms`: the bare-metal console on the session "main".
#[cfg(all(target_os = "linux", feature = "kms"))]
fn attach_kms(paths: &Paths, config_path: &Path, t: &Target) -> anyhow::Result<ExitCode> {
    ensure_server(paths, t, config_path)?;
    if let Err(e) = termos_core::log::init_file_logging(&paths.log_dir(), "kms") {
        eprintln!("termos: logging disabled: {e}");
    }
    let config = match Config::load(config_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("using the default console settings: {e}");
            Config::default()
        }
    };
    let mut hello = Hello::new(ConnKind::Frontend);
    hello.session = Some("main".into());
    hello.create = true;
    hello.cwd = std::env::var_os("HOME").map(|h| PathBuf::from(h).display().to_string());
    let runtime = runtime()?;
    let (reply, end) = runtime
        .block_on(connect_frontend(&t.socket, &hello))
        .map_err(|e| explain(t, e))?;
    // Further displays connect to the same session (D-128).
    let connect = kms::Connect {
        socket: t.socket.clone(),
        session: reply.session.unwrap_or_else(|| "main".into()),
        config_path: config_path.to_owned(),
    };
    let ended = runtime
        .block_on(kms::run(end, connect, &config, &paths.state_dir))
        .inspect_err(|e| tracing::error!("the console stopped: {e:#}"))?;
    match ended {
        client::Ended::Detached(session) => println!("[detached (from session {session})]"),
        client::Ended::Exited(reason) => println!("[exited: {reason}]"),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(all(target_os = "linux", feature = "kms")))]
fn attach_kms(_: &Paths, _: &Path, _: &Target) -> anyhow::Result<ExitCode> {
    bail!(
        "this build of TermOS has no console of its own: `--kms` is for the bare-metal images \
         (Linux, built with the `kms` feature)"
    )
}

/// `termos ls`.
fn list(t: &Target) -> anyhow::Result<ExitCode> {
    let rt = runtime()?;
    let sessions = match rt.block_on(control_call(&t.socket, "session.list", None)) {
        Ok(v) => v,
        Err(ConnectError::NoServer(_)) => {
            println!("no server running on {}", t.socket.display());
            return Ok(ExitCode::FAILURE);
        }
        Err(e) => return Err(explain(t, e)),
    };
    for s in sessions.as_array().into_iter().flatten() {
        let n = |k: &str| s[k].as_u64().unwrap_or(0);
        let attached = match n("clients") {
            0 => String::new(),
            1 => " (attached)".into(),
            c => format!(" ({c} clients)"),
        };
        println!(
            "{}: {} workspaces, {} panes (created {}){attached}",
            s["name"].as_str().unwrap_or("?"),
            n("workspaces"),
            n("panes"),
            describe_time(n("created")),
        );
    }
    let saved = rt
        .block_on(control_call(&t.socket, "session.saved", None))
        .map_err(|e| explain(t, e))?;
    for s in saved.as_array().into_iter().flatten() {
        println!(
            "{}: saved at {}, not running (`termos restore`)",
            s["name"].as_str().unwrap_or("?"),
            describe_time(s["saved_at"].as_u64().unwrap_or(0)),
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `termos server`: the daemon (or a foreground server for debugging).
fn run_server(paths: &Paths, config_path: &Path, t: &Target) -> anyhow::Result<ExitCode> {
    // No controlling terminal: closing the terminal that started us must
    // not stop the sessions. Fails only if we already lead a session. (On
    // Windows the client starts us without a console window instead.)
    #[cfg(unix)]
    let _ = rustix::process::setsid();
    if let Err(e) = termos_core::log::init_file_logging(&paths.log_dir(), "server") {
        eprintln!("termos: logging disabled: {e}");
    }
    let (config, config_error) = match Config::load(config_path) {
        Ok(c) => (c, None),
        Err(e) => (Config::default(), Some(e.to_string())),
    };
    let runtime = runtime()?;
    let _enter = runtime.enter();
    let mut opts = ServerOptions::new(&t.name, paths.clone(), config_path.to_owned());
    opts.socket_path.clone_from(&t.socket);
    opts.handle_signals = true;
    opts.browser = opener::is_there();
    opts.pane_env.extend(pane_path(paths));
    shim::ensure(paths);
    skills_cmd::ensure(paths, &config);
    if config_error.is_none() {
        agent_hooks::refresh(paths, &config);
    }
    // Agent windows and audit logs (termos-ai), which the shell opens
    // without depending on it (ARCHITECTURE.md §4).
    let home = termos_core::paths::home();
    // The command center's history (D-093), shared with the agent sessions;
    // the machine's load goes into it every minute (D-092). The list of
    // agents is the server's, for its panes, and these windows'.
    let journal = std::sync::Arc::new(termos_core::journal::Journal::new(
        &paths.state_dir,
        config.center.keep_days,
    ));
    termos_center::sampler::start(std::sync::Arc::clone(&journal), config.center.sample);
    let web = termos_web::Web::new(paths.state_dir.join("web"), &t.name, opts.agents.clone());
    let follows = web.clone();
    opts.on_config = Some(termos_shell::server::OnConfig(std::sync::Arc::new(
        move |c: &Config| follows.apply(&c.web),
    )));
    let windows = std::sync::Arc::new(launcher::Windows {
        agents: termos_ai::ui::AgentLauncher::new(
            std::env::current_exe().ok(),
            Some(config_path.to_owned()),
            home,
        )
        .with_center(std::sync::Arc::clone(&journal), opts.agents.clone())
        .with_project(std::sync::Arc::new(termos_devkit::trust::Projects {
            data_dir: paths.data_dir.clone(),
        }))
        .with_turns(undo_cmd::hook(
            paths.state_dir.clone(),
            config_path.to_owned(),
            &config,
            &t.socket,
        )),
        answers: answers::Answers::new(paths.state_dir.clone(), std::sync::Arc::clone(&journal)),
        journal,
        paths: paths.clone(),
        list: opts.agents.clone(),
        plans: termos_harness::queue::Plans::new(&paths.state_dir),
        config_file: config_path.to_owned(),
        web: web.clone(),
        downloads: termos_center::downloads::Downloads::default(),
    });
    opts.launcher = Some(windows.clone());
    // Where no agent works any more, nobody else does it. Not with settings
    // that cannot be read: they may say longer.
    if config_error.is_none() {
        undo_cmd::clean_soon(&paths.state_dir, config.agents.undo_days);
    }
    // Plugins run in the same sandbox, through `termos sandbox run` (D-064),
    // on Windows each in a container of its own (D-170).
    if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        #[cfg(windows)]
        let take_back: Option<termos_shell::plugins::TakeBack> =
            Some(termos_ai::sandbox::take_back_from_plugins);
        #[cfg(not(windows))]
        let take_back = None;
        opts.plugin_sandbox = std::env::current_exe().ok().map(|termos| PluginSandbox {
            termos,
            // On Windows it can differ from one plugin to the next.
            holds: (!cfg!(windows)).then_some(holds),
            take_back,
        });
    }
    let page = config.web.clone();
    let mut server = Server::new(opts, config);
    if let Some(e) = config_error {
        server.notice(Level::Error, format!("using default settings: {e}"));
    }
    // Our stderr goes nowhere when a client started us: say it in the log
    // the client points at, too.
    let listener = server
        .bind()
        .context("cannot listen on the session socket")
        .inspect_err(|e| tracing::error!("{e:#}"))?;
    // Once it can be told of them.
    windows.serve_plans(&t.socket);
    let desk = std::sync::Arc::new(remote_desk::ServerDesk(server.connector()));
    web.join(desk, runtime.handle().clone());
    web.apply(&page);
    let (reload_tx, reload_rx) = mpsc::unbounded_channel();
    let watcher = match ConfigWatcher::spawn(config_path, reload_tx) {
        Ok(w) => {
            server.set_reload(reload_rx);
            Some(w)
        }
        Err(e) => {
            server.notice(
                Level::Warn,
                format!("config changes will not be picked up automatically: {e}"),
            );
            None
        }
    };
    tracing::info!(
        "server {} listening on {} (pid {})",
        t.name,
        t.socket.display(),
        std::process::id()
    );
    let reason = runtime.block_on(server.run(Some(listener)));
    tracing::info!("server stopped: {reason}");
    drop(watcher);
    Ok(ExitCode::SUCCESS)
}

fn config_command(action: &ConfigCmd, active: &Path) -> anyhow::Result<ExitCode> {
    match action {
        ConfigCmd::Default => {
            print!("{DEFAULT_CONFIG}");
            Ok(ExitCode::SUCCESS)
        }
        ConfigCmd::Path => {
            println!("{}", active.display());
            Ok(ExitCode::SUCCESS)
        }
        ConfigCmd::Check { path } => {
            let path = path.as_deref().unwrap_or(active);
            if !path.exists() {
                println!("{}: not found; the defaults apply", path.display());
                return Ok(ExitCode::SUCCESS);
            }
            match Config::load(path) {
                Err(e) => {
                    println!("{e}");
                    Ok(ExitCode::FAILURE)
                }
                Ok(config) => {
                    let (_, errors) = KeyTables::from_config(&config);
                    let mut errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
                    for (name, server) in &config.agents.mcp {
                        let why = termos_ai::mcp::oauth::problem(server);
                        errors.extend(why.map(|w| format!("MCP server {name}: {w}")));
                    }
                    if errors.is_empty() {
                        println!("{}: ok", path.display());
                        Ok(ExitCode::SUCCESS)
                    } else {
                        for e in errors {
                            println!("{}: {e}", path.display());
                        }
                        Ok(ExitCode::FAILURE)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn how_well_plugins_are_held() {
        use termos_ai::sandbox::Capabilities;
        let seatbelt = Capabilities {
            seatbelt: true,
            ..Capabilities::none()
        };
        assert_eq!(holds_with(&seatbelt), Holds::Full);
        let old = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            ..Capabilities::none()
        };
        assert!(matches!(holds_with(&old), Holds::Partly(_)));
        assert!(matches!(holds_with(&Capabilities::none()), Holds::No(_)));
    }

    #[test]
    fn the_command_line_parses() {
        <Cli as clap::CommandFactory>::command().debug_assert();
        let cli = Cli::parse_from(["termos", "-L", "work", "new", "-s", "web", "-d"]);
        assert_eq!(cli.socket_name.as_deref(), Some("work"));
        assert!(matches!(
            cli.command,
            Some(Cmd::New { ref name, detached: true }) if name.as_deref() == Some("web")
        ));
        let cli = Cli::parse_from(["termos", "a", "-t", "main"]);
        assert!(
            matches!(cli.command, Some(Cmd::Attach { ref target }) if target.as_deref() == Some("main"))
        );
        let cli = Cli::parse_from(["termos", "msg", "notify.send", "{\"text\":\"hi\"}"]);
        assert!(matches!(cli.command, Some(Cmd::Msg { ref params, .. }) if params.is_some()));
    }

    #[test]
    fn targets() {
        let paths = Paths {
            config_dir: "/c".into(),
            state_dir: "/s".into(),
            runtime_dir: "/r".into(),
            data_dir: "/d".into(),
        };
        let t =
            resolve_target(&Cli::parse_from(["termos", "-L", "x", "ls"]), &paths).expect("target");
        assert_eq!(t.socket, paths.socket_path("x"));
        assert_eq!(t.name, "x");
        let explicit = if cfg!(windows) {
            r"\\.\pipe\termos-0123456789abcdef-a"
        } else {
            "/tmp/a.sock"
        };
        let t = resolve_target(&Cli::parse_from(["termos", "-S", explicit, "ls"]), &paths)
            .expect("target");
        assert_eq!((t.socket.to_str(), t.name.as_str()), (Some(explicit), "a"));
        for bad in ["a/b", r"a\b"] {
            assert!(resolve_target(&Cli::parse_from(["termos", "-L", bad, "ls"]), &paths).is_err());
        }
        if cfg!(windows) {
            // -S must name a pipe there.
            let cli = Cli::parse_from(["termos", "-S", "/tmp/a.sock", "ls"]);
            assert!(resolve_target(&cli, &paths).is_err());
        }
    }
}
