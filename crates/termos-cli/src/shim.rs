// SPDX-License-Identifier: GPL-3.0-or-later
//! `claude` and `codex` in TermOS's windows (M11a, D-097).
//!
//! `<data>/bin/claude`, `<data>/bin/codex` and those of the other CLIs that
//! TermOS installs (first on every pane's `PATH`) are links to `termos`,
//! which answers to the name it was started by: it picks the account (one
//! pinned for the window with `TERMOS_ACCOUNT_CLAUDE`, else the one in use),
//! points the CLI at that account's folder, and runs the real program
//! (TermOS's install, else the next on `PATH`) with the same arguments. A
//! folder the user set themselves (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`) is left
//! alone.
//!
//! For TermOS's accounts, credential variables inherited from the
//! environment that would override the account's own sign-in are dropped,
//! and an account that uses an API key gets it from TermOS's secret store
//! (D-112).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use secrecy::SecretString;
use termos_core::paths::Paths;
use termos_core::secret_env::SecretEnv;
use termos_devkit::accounts::{self, Account};
use termos_devkit::antigravity;
use termos_devkit::cli_agents::{self as ca, Tool};

/// The CLI this process was started as, by its link's name.
pub(crate) fn invoked_as() -> Option<Tool> {
    let first = std::env::args_os().next()?;
    let stem = Path::new(&first)
        .file_stem()?
        .to_string_lossy()
        .to_ascii_lowercase();
    Tool::from_name(&stem)
}

/// The variable that pins a window to an account (`TERMOS_ACCOUNT_CLAUDE`).
pub(crate) fn pin_variable(tool: Tool) -> String {
    format!("TERMOS_ACCOUNT_{}", tool.name().to_ascii_uppercase())
}

/// How to run a CLI.
#[derive(Debug, Clone)]
pub(crate) struct Launch {
    pub program: PathBuf,
    pub env: Vec<(String, String)>,
    /// Inherited variables to drop: credentials that would override the
    /// account's own sign-in.
    pub unset: Vec<String>,
    /// The account's API key, when it uses one.
    pub secrets: SecretEnv,
    /// The account, unless the user's own folder variable chose.
    pub account: Option<Account>,
}

/// The programs on `path` that are `tool`: not TermOS itself (a link like
/// this one), and not Antigravity's editor, which has an `agy` too.
pub(crate) fn others<'a>(
    data_dir: &Path,
    tool: Tool,
    path: &'a OsStr,
) -> impl Iterator<Item = PathBuf> + 'a {
    let me = std::env::current_exe()
        .ok()
        .and_then(|e| e.canonicalize().ok());
    let ours = ca::bin_dir(data_dir);
    std::env::split_paths(path)
        .filter(move |d| *d != ours)
        .map(move |d| d.join(crate::tos::file_name(tool.command())))
        .filter(|p| p.is_file())
        .filter(move |p| me.is_none() || p.canonicalize().ok() != me)
        .filter(move |p| tool != Tool::Antigravity || !antigravity::is_the_editors(p))
}

/// The real program: TermOS's install, else the first on `path`.
fn real_program(paths: &Paths, tool: Tool, path: Option<&OsString>) -> Option<(PathBuf, bool)> {
    if let Some(i) = ca::installed(&paths.data_dir, tool) {
        return Some((i.path, true));
    }
    let found = others(&paths.data_dir, tool, path?).next();
    found.map(|p| (p, false))
}

/// Whether a `tool` that is not TermOS's is on `PATH`.
pub(crate) fn another_on_path(data_dir: &Path, tool: Tool) -> bool {
    std::env::var_os("PATH").is_some_and(|path| others(data_dir, tool, &path).next().is_some())
}

/// The first Codex with `--no-daemon`, and with a shared background server
/// for its window.
const CODEX_DAEMON: (u32, u32, u32) = (0, 156, 0);

/// `--no-daemon` for an interactive start of Codex (D-132): in the shared
/// server, hooks and MCP servers have the environment of the pane that
/// started it, so what they report lands on the wrong pane. `None` for its
/// other commands, a Codex without the flag, or when `args` choose.
pub(crate) fn codex_flag(
    paths: &Paths,
    tool: Tool,
    program: &Path,
    args: &[OsString],
    daemon: bool,
) -> Option<&'static str> {
    if tool != Tool::Codex || daemon {
        return None;
    }
    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if !interactive_codex(&args) {
        return None;
    }
    codex_version(&paths.data_dir, program)
        .is_some_and(|v| ca::at_least(&v, CODEX_DAEMON))
        .then_some("--no-daemon")
}

/// Whether these arguments open Codex's window: none but options and a
/// prompt, or `resume` or `fork`.
fn interactive_codex(args: &[String]) -> bool {
    const CHOOSES: &[&str] = &[
        "--no-daemon",
        "--remote",
        "--cloud",
        "--help",
        "-h",
        "--version",
        "-V",
    ];
    // Every other command of Codex 0.180, its aliases included.
    const COMMANDS: &[&str] = &[
        "agents",
        "app",
        "app-server",
        "archive",
        "cloud",
        "completion",
        "debug",
        "delete",
        "doctor",
        "e",
        "exec",
        "exec-server",
        "execpolicy",
        "features",
        "git-credential",
        "help",
        "login",
        "logout",
        "mcp",
        "mcp-server",
        "migrate-nfs-db",
        "migrate-rollouts",
        "plugin",
        "queue",
        "remote-control",
        "responses-api-proxy",
        "review",
        "sandbox",
        "tcp-tunnel",
        "unarchive",
        "update",
    ];
    // The options that take a value, before a command.
    const VALUES: &[&str] = &[
        "-m",
        "--model",
        "-p",
        "--profile",
        "-s",
        "--sandbox",
        "-C",
        "--cd",
        "-a",
        "--ask-for-approval",
        "-c",
        "--config",
        "-i",
        "--image",
        "--add-dir",
        "--local-provider",
        "--enable",
        "--disable",
        "--remote-auth-token-env",
    ];
    let mut args = args.iter().take_while(|a| *a != "--");
    // The first word that is neither an option nor the value of one: a
    // command, or the prompt.
    let mut word = None;
    while let Some(a) = args.next() {
        let name = a.split('=').next().unwrap_or(a);
        if CHOOSES.contains(&name) {
            return false;
        }
        if VALUES.contains(&a.as_str()) {
            args.next();
        } else if !a.starts_with('-') && word.is_none() {
            word = Some(a.as_str());
        }
    }
    word.is_none_or(|w| !COMMANDS.contains(&w))
}

/// The version of the Codex at `program`: TermOS knows its own; another
/// one is asked.
pub(crate) fn codex_version(data_dir: &Path, program: &Path) -> Option<String> {
    if let Some(i) = ca::installed(data_dir, Tool::Codex).filter(|i| i.path == program) {
        return Some(i.version);
    }
    let mut cmd = std::process::Command::new(program);
    cmd.arg("--version");
    let out = ca::output_within(cmd, std::time::Duration::from_secs(5)).ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .last()
        .map(str::to_owned)
}

/// How to run `tool` as `account` (`None`: the pinned one, else the one
/// in use).
pub(crate) fn plan(paths: &Paths, tool: Tool, account: Option<&str>) -> anyhow::Result<Launch> {
    plan_with(paths, tool, account, &|k| std::env::var_os(k), &|name| {
        read_key(paths, name)
    })
}

/// An account's API key from the secret store (asking for the secrets
/// file's passphrase in a terminal).
fn read_key(paths: &Paths, name: &str) -> anyhow::Result<SecretString> {
    let config = crate::agents::load_config(&paths.config_file())?;
    let store = crate::agents::open_store(&config, paths, crate::agents::For::Reading(name))?;
    store.get(name).map_err(|e| anyhow::anyhow!("{e}"))
}

impl Launch {
    /// Sets this launch's environment on `cmd`.
    pub(crate) fn apply(&self, cmd: &mut std::process::Command) {
        for v in &self.unset {
            cmd.env_remove(v);
        }
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        self.secrets.apply(cmd);
    }
}

fn plan_with(
    paths: &Paths,
    tool: Tool,
    account: Option<&str>,
    get: &dyn Fn(&str) -> Option<OsString>,
    key: &dyn Fn(&str) -> anyhow::Result<SecretString>,
) -> anyhow::Result<Launch> {
    let Some((program, ours)) = real_program(paths, tool, get("PATH").as_ref()) else {
        anyhow::bail!(
            "{} is not installed: `termos agent install {}`",
            tool.title(),
            tool.name()
        );
    };
    let mut env = Vec::new();
    if ours && let Some((k, v)) = ca::no_updates(tool) {
        // TermOS updates its copy (`termos agent update`), not the CLI.
        env.push((k.to_owned(), v.to_owned()));
    }
    let set = |k: &str| get(k).filter(|v| !v.is_empty());
    let pinned = || {
        let pin = set(&pin_variable(tool)).filter(|_| !tool.by_hand())?;
        Some(pin.to_string_lossy().into_owned())
    };
    let chosen = account.map(str::to_owned).or_else(pinned);
    let account = if chosen.is_none() && Account::variable(tool).and_then(set).is_some() {
        // The user pointed it at a folder themselves.
        None
    } else {
        let all = crate::coding_agents::accounts(paths)?;
        Some(match chosen {
            Some(name) => all.get(tool, &name).map_err(|e| anyhow::anyhow!("{e}"))?,
            None => all.active(tool),
        })
    };
    let mut unset = Vec::new();
    let mut secrets = SecretEnv::new();
    if let Some(a) = &account {
        env.extend(a.env());
        // Children (a `claude` run from this one) stay on the account.
        if !tool.by_hand() {
            env.push((pin_variable(tool), a.name.clone()));
        }
        // The account's own sign-in, not one inherited from the
        // environment; `default` keeps the environment as it is.
        if a.isolated() {
            unset.extend(
                accounts::credential_variables(tool)
                    .iter()
                    .map(|v| (*v).to_owned()),
            );
        }
        if let (Some(name), Some(var)) = (&a.meta.api_key, accounts::key_variable(tool)) {
            let value = key(name).map_err(|e| {
                anyhow::anyhow!("{}'s API key ({name}): {e:#}", describe_account(a))
            })?;
            secrets.set(var, value);
        }
    }
    Ok(Launch {
        program,
        env,
        unset,
        secrets,
        account,
    })
}

/// Runs as the shim of `tool`.
pub(crate) fn main(tool: Tool) -> ExitCode {
    let paths = Paths::detect();
    let launch = match plan(&paths, tool, None) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("termos: {e:#}");
            return ExitCode::from(127);
        }
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut cmd = std::process::Command::new(&launch.program);
    // Outside TermOS there is no pane to keep apart.
    if crate::inside_termos().is_some() {
        let daemon =
            crate::agents::load_config(&paths.config_file()).is_ok_and(|c| c.agents.codex_daemon);
        cmd.args(codex_flag(&paths, tool, &launch.program, &args, daemon));
    }
    cmd.args(args);
    launch.apply(&mut cmd);
    run(cmd, &launch.program)
}

#[cfg(unix)]
fn run(mut cmd: std::process::Command, program: &Path) -> ExitCode {
    use std::os::unix::process::CommandExt as _;
    // Becomes the program: its signals, terminal and exit status.
    let err = cmd.exec();
    eprintln!("termos: cannot start {}: {err}", program.display());
    ExitCode::from(126)
}

#[cfg(not(unix))]
fn run(mut cmd: std::process::Command, program: &Path) -> ExitCode {
    // The console sends Ctrl-C to both; only the program should act on it.
    ignore_ctrl_c();
    match cmd.status() {
        Ok(s) => ExitCode::from(u8::try_from(s.code().unwrap_or(1) & 0xff).unwrap_or(1)),
        Err(e) => {
            eprintln!("termos: cannot start {}: {e}", program.display());
            ExitCode::from(126)
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn ignore_ctrl_c() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: a null handler with TRUE makes this process ignore Ctrl-C;
    // no pointer is passed or kept.
    unsafe {
        SetConsoleCtrlHandler(None, 1);
    }
}

#[cfg(not(any(unix, windows)))]
fn ignore_ctrl_c() {}

/// "Claude Code · work".
fn describe_account(a: &Account) -> String {
    format!("{} · {}", a.tool.title(), a.title())
}

/// Keeps `<data>/bin/claude` and `codex` pointing at TermOS while the CLI
/// is there to run (installed by TermOS or on `PATH`), and removes them
/// otherwise, so a missing CLI is not shadowed by TermOS.
pub(crate) fn ensure(paths: &Paths) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let dir = ca::bin_dir(&paths.data_dir);
    for tool in Tool::ALL {
        let available = real_program(paths, tool, std::env::var_os("PATH").as_ref()).is_some();
        let link = dir.join(crate::tos::file_name(tool.command()));
        if available {
            if let Err(e) = crate::tos::make_link(&exe, &dir, tool.command()) {
                tracing::warn!("cannot make {}: {e}", link.display());
            }
        } else if link.exists() {
            let _ = std::fs::remove_file(&link);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_in(dir: &Path) -> Paths {
        let d = dir.to_owned();
        Paths::from_env(move |k| match k {
            "XDG_DATA_HOME" => Some(d.join("data").display().to_string()),
            "XDG_STATE_HOME" => Some(d.join("state").display().to_string()),
            "XDG_CONFIG_HOME" => Some(d.join("config").display().to_string()),
            "XDG_RUNTIME_DIR" => Some(d.join("run").display().to_string()),
            "HOME" | "USERPROFILE" => Some(d.join("home").display().to_string()),
            _ => None,
        })
    }

    fn no_key(name: &str) -> anyhow::Result<SecretString> {
        anyhow::bail!("no secret named {name}")
    }

    #[test]
    fn codex_windows_start_without_the_shared_server() {
        let i = |args: &str| {
            let args: Vec<String> = args.split_whitespace().map(str::to_owned).collect();
            interactive_codex(&args)
        };
        for yes in [
            "",
            "fix-it",
            "--model x",
            "resume --last",
            "fork abc",
            "-m x resume",
            "-- exec",
            // A folder, a profile or a session named like a command.
            "-C app fix-it",
            "--profile review",
            "resume agents",
        ] {
            assert!(i(yes), "{yes}");
        }
        for no in [
            "exec hello",
            "e hello",
            "-m x exec hello",
            "-c a=b -m x exec hello",
            "mcp list",
            "login status",
            "--version",
            "--no-daemon",
            "resume --remote ws://x",
            "--remote=ws://x",
            "agents",
        ] {
            assert!(!i(no), "{no}");
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(dir.path());
        let install = |version: &str| {
            let root = ca::dir(&paths.data_dir, Tool::Codex);
            let at = root.join(version);
            std::fs::create_dir_all(&at).expect("mkdir");
            std::fs::write(at.join(Tool::Codex.program()), b"x").expect("write");
            std::fs::write(root.join("current"), version).expect("write");
            ca::installed(&paths.data_dir, Tool::Codex)
                .expect("installed")
                .path
        };
        let new = install("0.180.0");
        let flag = |program: &Path, daemon| codex_flag(&paths, Tool::Codex, program, &[], daemon);
        assert_eq!(flag(&new, false), Some("--no-daemon"));
        assert_eq!(flag(&new, true), None, "[agents] codex-daemon");
        assert_eq!(codex_flag(&paths, Tool::Claude, &new, &[], false), None);
        let old = install("0.155.0");
        assert_eq!(flag(&old, false), None, "it does not know the flag");
    }

    #[test]
    fn an_accounts_own_sign_in_wins_and_its_key_is_handed_over() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(dir.path());
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        std::fs::write(bin.join(crate::tos::file_name("claude")), b"x").expect("write");
        let path = OsString::from(bin.as_os_str());
        let get = move |k: &str| (k == "PATH").then(|| path.clone());
        let mut all = crate::coding_agents::accounts(&paths).expect("accounts");
        all.add(Tool::Claude, "work", None, None).expect("add");
        all.add(Tool::Claude, "api", None, None).expect("add");
        let mut meta = all.get(Tool::Claude, "api").expect("get").meta;
        meta.api_key = Some(accounts::key_secret(Tool::Claude, "api"));
        all.set_meta(Tool::Claude, "api", meta).expect("meta");

        // `default` keeps the environment as it is.
        let l = plan_with(&paths, Tool::Claude, None, &get, &no_key).expect("plan");
        assert!(l.unset.is_empty() && l.secrets.is_empty());
        // Another account: inherited credentials are dropped.
        let l = plan_with(&paths, Tool::Claude, Some("work"), &get, &no_key).expect("plan");
        assert!(l.unset.iter().any(|v| v == "ANTHROPIC_API_KEY"));
        assert!(l.unset.iter().any(|v| v == "CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(l.secrets.is_empty());
        // An account with a key: from the store, as ANTHROPIC_API_KEY.
        let key = |name: &str| {
            assert_eq!(name, "account.claude.api");
            Ok(SecretString::from("sk-ant-fixture"))
        };
        let l = plan_with(&paths, Tool::Claude, Some("api"), &get, &key).expect("plan");
        assert_eq!(
            l.secrets.exposed().collect::<Vec<_>>(),
            [("ANTHROPIC_API_KEY", "sk-ant-fixture")]
        );
        assert!(!format!("{l:?}").contains("sk-ant-fixture"));
        let mut cmd = std::process::Command::new("x");
        l.apply(&mut cmd);
        let set: Vec<_> = cmd.get_envs().collect();
        assert!(set.iter().any(|(k, v)| *k == "ANTHROPIC_API_KEY"
            && v.is_some_and(|v| v == "sk-ant-fixture")));
        assert!(
            set.iter()
                .any(|(k, v)| *k == "CLAUDE_CODE_OAUTH_TOKEN" && v.is_none())
        );
        // A key that cannot be read says whose it is.
        let err = plan_with(&paths, Tool::Claude, Some("api"), &get, &no_key).expect_err("no key");
        assert!(err.to_string().contains("Claude Code · api"), "{err}");
    }

    #[test]
    fn the_account_comes_from_the_pin_then_the_one_in_use() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(dir.path());
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("mkdir");
        std::fs::write(elsewhere.join(crate::tos::file_name("claude")), b"x").expect("write");
        let path = OsString::from(elsewhere.as_os_str());
        let mut all = crate::coding_agents::accounts(&paths).expect("accounts");
        all.add(Tool::Claude, "work", None, None).expect("add");
        all.add(Tool::Claude, "play", None, None).expect("add");

        let env = |vars: Vec<(&'static str, String)>| {
            let path = path.clone();
            move |k: &str| {
                if k == "PATH" {
                    return Some(path.clone());
                }
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let var = |l: &Launch, k: &str| l.env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());

        // The default: nothing to point at; the program on PATH.
        let l = plan_with(&paths, Tool::Claude, None, &env(vec![]), &no_key).expect("plan");
        assert_eq!(l.program, elsewhere.join(crate::tos::file_name("claude")));
        assert_eq!(var(&l, "CLAUDE_CONFIG_DIR"), None);
        assert_eq!(var(&l, "DISABLE_AUTOUPDATER"), None, "not TermOS's copy");

        // The one in use.
        all.use_account(Tool::Claude, "work").expect("use");
        let l = plan_with(&paths, Tool::Claude, None, &env(vec![]), &no_key).expect("plan");
        let folder = |l: &Launch| PathBuf::from(var(l, "CLAUDE_CONFIG_DIR").expect("set"));
        assert!(folder(&l).ends_with(Path::new("claude").join("work")));
        assert_eq!(var(&l, "TERMOS_ACCOUNT_CLAUDE").as_deref(), Some("work"));

        // Pinned for this window.
        let l = plan_with(
            &paths,
            Tool::Claude,
            None,
            &env(vec![("TERMOS_ACCOUNT_CLAUDE", "play".into())]),
            &no_key,
        )
        .expect("plan");
        assert!(folder(&l).ends_with(Path::new("claude").join("play")));

        // The user's own folder wins over the one in use.
        let l = plan_with(
            &paths,
            Tool::Claude,
            None,
            &env(vec![("CLAUDE_CONFIG_DIR", "/mine".into())]),
            &no_key,
        )
        .expect("plan");
        assert!(l.account.is_none() && var(&l, "CLAUDE_CONFIG_DIR").is_none());

        // An unknown account, a missing program: errors that say so.
        let err = plan_with(&paths, Tool::Claude, Some("nope"), &env(vec![]), &no_key)
            .expect_err("unknown");
        assert!(
            err.to_string()
                .contains("no Claude Code account named nope"),
            "{err}"
        );
        let err = plan_with(&paths, Tool::Codex, None, &env(vec![]), &no_key).expect_err("missing");
        assert!(
            err.to_string().contains("termos agent install codex"),
            "{err}"
        );
    }
}
