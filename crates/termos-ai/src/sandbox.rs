// SPDX-License-Identifier: GPL-3.0-or-later
//! Where agent commands run (ARCHITECTURE.md §11, D-061).
//!
//! On Linux a command runs under **bubblewrap**: new mount, PID, IPC, UTS
//! and network namespaces; the whole system bound read-only; the
//! workspace (and a profile's `write-paths`) bound read-write; a private
//! `/tmp`; keys and credentials (`~/.ssh`, keyrings, the runtime folder
//! with its D-Bus and TermOS sockets…) hidden behind empty folders; and
//! no network unless the call asked for it and the user agreed.
//!
//! Inside it, TermOS's own helper (`termos sandbox-exec`) adds a
//! **Landlock** ruleset before running the command: writes only beneath
//! the writable folders, no TCP without the network, no signals or
//! abstract sockets beyond the sandbox. It also drops environment
//! variables that look like secrets. The helper is the same `termos`
//! binary, so no code runs between `fork` and `exec` (D-061).
//!
//! Without bubblewrap the helper's Landlock layer still confines writes,
//! but reads are not hidden and the network is only partly closed: every
//! command then asks.
//!
//! On Windows the helper runs the command in an **AppContainer**
//! ([`appcontainer`], D-108): the workspace writable, toolchains readable,
//! the rest of the user's profile out of reach, no network unless asked.
//!
//! Without any of these (macOS, old kernels), commands run as they are
//! and every one asks, with a warning.

#[cfg(any(windows, test))]
mod appcontainer;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use termos_core::config::agents::SandboxMode;
pub use termos_core::secret_env::{is_secret_env, secret_env_names};

use crate::policy::Confinement;

/// What this system offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// A working bubblewrap.
    pub bwrap: Option<PathBuf>,
    pub landlock: Landlock,
    /// Windows: the helper can run commands in an AppContainer.
    pub appcontainer: bool,
}

/// How much Landlock the kernel enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landlock {
    /// Every restriction TermOS asks for (writes, TCP, scopes).
    Full,
    /// Some (an older kernel: writes, perhaps not the network).
    Partial,
    None,
}

impl Capabilities {
    pub fn none() -> Self {
        Self {
            bwrap: None,
            landlock: Landlock::None,
            appcontainer: false,
        }
    }

    /// How confined commands are under `mode`.
    pub fn confinement(&self, mode: SandboxMode) -> Confinement {
        match (mode, &self.bwrap, self.landlock) {
            (SandboxMode::Off, _, _) => Confinement::None,
            (_, Some(_), _) => Confinement::Full,
            _ if self.appcontainer => Confinement::Full,
            (_, None, Landlock::Full | Landlock::Partial) => Confinement::Partial,
            (_, None, Landlock::None) => Confinement::None,
        }
    }

    /// One line for the agent window.
    pub fn describe(&self, mode: SandboxMode) -> String {
        if mode == SandboxMode::Off {
            return "sandbox off (profile): every command asks".into();
        }
        if self.appcontainer {
            return "sandbox: AppContainer".into();
        }
        match (&self.bwrap, self.landlock) {
            (Some(_), Landlock::Full) => "sandbox: bubblewrap + Landlock".into(),
            (Some(_), Landlock::Partial) => "sandbox: bubblewrap + partial Landlock (older kernel)".into(),
            (Some(_), Landlock::None) => "sandbox: bubblewrap (no Landlock in this kernel)".into(),
            (None, Landlock::Full | Landlock::Partial) => {
                "sandbox: Landlock only (no bubblewrap): writes confined, reads not hidden; every command asks".into()
            }
            (None, Landlock::None) if cfg!(target_os = "linux") => {
                "no sandbox (install bubblewrap): every command asks".into()
            }
            (None, Landlock::None) => "no sandbox on this system: every command asks".into(),
        }
    }
}

/// Probes once per process: is there a bubblewrap that can make
/// namespaces, and how much Landlock does `helper` (the `termos` binary)
/// manage to enforce?
pub fn probe(helper: Option<&Path>) -> &'static Capabilities {
    static CAPS: OnceLock<Capabilities> = OnceLock::new();
    CAPS.get_or_init(|| probe_now(helper))
}

/// Probes without caching.
pub fn probe_now(helper: Option<&Path>) -> Capabilities {
    // Windows: the helper says whether it can make its AppContainer.
    if cfg!(windows) {
        let appcontainer = helper
            .and_then(|h| {
                Command::new(h)
                    .args(["sandbox-exec", "--probe"])
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .output()
                    .ok()
            })
            .is_some_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "appcontainer: yes");
        tracing::info!("sandbox probe: AppContainer {appcontainer}");
        return Capabilities {
            appcontainer,
            ..Capabilities::none()
        };
    }
    // macOS runs agent commands confirm-only by design (ARCHITECTURE.md §11).
    if !cfg!(target_os = "linux") {
        return Capabilities::none();
    }
    let bwrap = find_program("bwrap").filter(|bwrap| {
        Command::new(bwrap)
            .args([
                "--ro-bind",
                "/",
                "/",
                "--unshare-all",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--",
                "true",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    let landlock = helper
        .and_then(|h| {
            Command::new(h)
                .args(["sandbox-exec", "--probe"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
        })
        .map_or(Landlock::None, |out| {
            match String::from_utf8_lossy(&out.stdout).trim() {
                "landlock: full" => Landlock::Full,
                "landlock: partial" => Landlock::Partial,
                _ => Landlock::None,
            }
        });
    tracing::info!("sandbox probe: bwrap {:?}, landlock {landlock:?}", bwrap);
    Capabilities {
        bwrap,
        landlock,
        appcontainer: false,
    }
}

fn find_program(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// What a sandboxed command may touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub workspace: PathBuf,
    /// Writable besides the workspace.
    pub writable: Vec<PathBuf>,
    /// Readable besides what every program may read. Only Windows's
    /// AppContainer needs saying so; elsewhere everything not hidden is
    /// readable.
    pub readable: Vec<PathBuf>,
    /// Made empty inside the sandbox (folders) or `/dev/null` (files).
    pub hidden: Vec<PathBuf>,
    pub network: bool,
    /// Where the command starts.
    pub cwd: PathBuf,
    /// Pass the environment on unchanged (external agents need their own
    /// keys); otherwise secret-looking variables are dropped.
    pub keep_env: bool,
    /// Let the command change the repository: `.git` is read-only
    /// otherwise (D-131). Git runs programs its settings name, and TermOS
    /// and the user run git there without the sandbox.
    pub git_writable: bool,
}

/// What stays read-only inside the writable folders: each one's `.git`
/// (a folder, or a worktree's file) and the git folder it names, unless
/// it was asked for by name.
fn protected(writable: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for w in writable {
        let git = w.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&git) else {
            continue;
        };
        // Of a link only its target: the link can be replaced whatever is
        // mounted there.
        let itself = (!meta.is_symlink()).then(|| git.clone());
        for p in itself.into_iter().chain(git_folders(&git)) {
            let inside = writable.iter().any(|w| p.starts_with(w));
            let asked = writable.iter().any(|w| w.starts_with(&p));
            if inside && !asked && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// The git folders a `.git` file or link leads to: the worktree's own and
/// the one it shares with the main checkout. None for a `.git` folder.
pub(crate) fn git_folders(git: &Path) -> Vec<PathBuf> {
    // As the policy and the workspace spell paths: Windows' own canonical
    // form (`\\?\C:`) would match neither.
    let real = |p: PathBuf| p.exists().then(|| crate::policy::canonical(&p));
    let named = |file: &Path, prefix: &str| -> Option<PathBuf> {
        let text = std::fs::read_to_string(file).ok()?;
        let to = text.strip_prefix(prefix)?.trim();
        real(file.parent()?.join(to))
    };
    if git.is_dir() && git.is_symlink() {
        return real(git.to_owned()).into_iter().collect();
    }
    if !git.is_file() {
        return Vec::new();
    }
    let Some(own) = named(git, "gitdir:") else {
        return Vec::new();
    };
    let shared = named(&own.join("commondir"), "");
    std::iter::once(own).chain(shared).collect()
}

/// The sandbox cannot be used as the profile requires.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SandboxError(pub String);

/// The command line that runs `argv` under `spec`: bubblewrap around
/// the helper around `argv`, or less where less is available.
pub fn wrap(
    spec: &Spec,
    caps: &Capabilities,
    mode: SandboxMode,
    helper: Option<&Path>,
    argv: &[String],
) -> Result<Vec<String>, SandboxError> {
    if argv.is_empty() {
        return Err(SandboxError("nothing to run".into()));
    }
    if mode == SandboxMode::Required && caps.bwrap.is_none() && !caps.appcontainer {
        return Err(SandboxError(if cfg!(windows) {
            "the profile requires the sandbox, and the AppContainer is not available here".into()
        } else {
            "the profile requires the sandbox, and bubblewrap is not available here".into()
        }));
    }
    if mode == SandboxMode::Off {
        return Ok(argv.to_vec());
    }
    let mut writable = vec![spec.workspace.clone()];
    writable.extend(spec.writable.iter().cloned());
    let protected = protected(&writable);
    if caps.appcontainer
        && let Some(helper) = helper
    {
        let mut v = vec![helper.display().to_string(), "sandbox-exec".into()];
        for w in &writable {
            v.push("--write".into());
            v.push(w.display().to_string());
        }
        for r in &spec.readable {
            v.push("--read".into());
            v.push(r.display().to_string());
        }
        for p in &protected {
            v.push(
                if spec.git_writable {
                    "--unprotect"
                } else {
                    "--protect"
                }
                .into(),
            );
            v.push(p.display().to_string());
        }
        if spec.network {
            v.push("--net".into());
        }
        if spec.keep_env {
            v.push("--keep-env".into());
        }
        v.push("--".into());
        v.extend(argv.iter().cloned());
        return Ok(v);
    }
    // A worktree's git folders, in the main checkout: writable for a git
    // command that needs it, else only read (they may be under `/tmp`,
    // which is private inside). The `.git` file names them, so only real
    // git folders, and never what is hidden.
    let outside: Vec<PathBuf> = git_folders(&spec.workspace.join(".git"))
        .into_iter()
        .filter(|p| p.join("HEAD").is_file())
        .filter(|p| {
            !spec
                .hidden
                .iter()
                .any(|h| p.starts_with(h) || h.starts_with(p))
        })
        .filter(|p| !protected.contains(p))
        .collect();
    if spec.git_writable {
        writable.extend(outside.iter().cloned());
    }
    let inner: Vec<String> = match (helper, cfg!(target_os = "linux")) {
        (Some(helper), true) => {
            let mut v = vec![helper.display().to_string(), "sandbox-exec".into()];
            for w in &writable {
                v.push("--write".into());
                v.push(w.display().to_string());
            }
            if caps.bwrap.is_some() {
                // bubblewrap gives the command a /tmp of its own.
                v.extend(["--write".into(), "/tmp".into()]);
            } else {
                // The system's /tmp is shared: a private folder instead.
                let tmp =
                    private_tmp().map_err(|e| SandboxError(format!("no temporary folder: {e}")))?;
                v.extend(["--tmp".into(), tmp.display().to_string()]);
            }
            if spec.network {
                v.push("--net".into());
            }
            if spec.keep_env {
                v.push("--keep-env".into());
            }
            v.push("--".into());
            v.extend(argv.iter().cloned());
            v
        }
        _ => argv.to_vec(),
    };
    let Some(bwrap) = &caps.bwrap else {
        return Ok(inner);
    };
    let mut v = vec![
        bwrap.display().to_string(),
        "--die-with-parent".into(),
        "--unshare-all".into(),
    ];
    if spec.network {
        v.push("--share-net".into());
    }
    for a in [
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ] {
        v.push(a.into());
    }
    let home = std::env::var_os("HOME").map(|h| crate::policy::canonical(Path::new(&h)));
    for h in &spec.hidden {
        if !h.is_absolute() {
            continue;
        }
        // A link would be hidden, not what it leads to.
        let Ok(h) = std::fs::canonicalize(h) else {
            continue;
        };
        let h = &h;
        // Never the workspace itself. What it lives in is hidden around it
        // (a plugin's folder is in TermOS's state folder), but for the home
        // folder, which has the programs too.
        let around = writable.iter().any(|w| w.starts_with(h));
        let everything = home.as_ref().is_some_and(|d| d.starts_with(h));
        if writable.contains(h) || (around && everything) {
            continue;
        }
        match std::fs::metadata(h) {
            Ok(m) if m.is_dir() => v.extend(["--tmpfs".into(), h.display().to_string()]),
            Ok(_) => v.extend([
                "--ro-bind".into(),
                "/dev/null".into(),
                h.display().to_string(),
            ]),
            Err(_) => {}
        }
    }
    for w in &writable {
        if w.exists() {
            v.extend([
                "--bind".into(),
                w.display().to_string(),
                w.display().to_string(),
            ]);
        }
    }
    if !spec.git_writable {
        for p in outside.iter().chain(&protected) {
            let p = p.display().to_string();
            v.extend(["--ro-bind".into(), p.clone(), p]);
        }
    }
    // Where the command starts must exist inside, even under the private
    // /tmp or a hidden folder: read-only unless it is writable anyway.
    if !writable.iter().any(|w| spec.cwd.starts_with(w)) && spec.cwd.exists() {
        v.extend([
            "--ro-bind".into(),
            spec.cwd.display().to_string(),
            spec.cwd.display().to_string(),
        ]);
    }
    v.extend([
        "--chdir".into(),
        spec.cwd.display().to_string(),
        "--".into(),
    ]);
    v.extend(inner);
    Ok(v)
}

/// A fresh folder, readable only by us, for a sandboxed command's
/// temporary files when the system's `/tmp` is shared.
fn private_tmp() -> std::io::Result<PathBuf> {
    let mut rnd = [0u8; 6];
    getrandom::fill(&mut rnd).map_err(|e| std::io::Error::other(e.to_string()))?;
    let name: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("termos-sandbox-{name}"));
    crate::secrets::create_private_dir(&dir)?;
    Ok(dir)
}

/// What TermOS keeps about the user, which is no business of agents' commands
/// (D-135): its whole state folder (conversations, audit logs, recordings of
/// panes, its log, outputs of other runs, saved sessions), where recordings
/// go instead (`record_dir`), and the accounts' sign-ins.
pub fn private_folders(
    paths: &termos_core::paths::Paths,
    record_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = vec![paths.state_dir.clone(), paths.data_dir.join("accounts")];
    out.extend(record_dir.map(Path::to_owned));
    out
}

/// The same for an agent CLI in the sandbox, whose own sign-in is among them
/// (`account`: its folder), and whose TermOS MCP server reads runs. (It
/// cannot write its audit log there, so it only reads.)
pub fn private_from_clis(
    paths: &termos_core::paths::Paths,
    record_dir: Option<&Path>,
    account: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = vec![
        paths.recordings_dir(),
        paths.log_dir(),
        paths.state_dir.join("sessions"),
        crate::history::dir(&paths.state_dir),
    ];
    out.extend(record_dir.map(Path::to_owned));
    // `accounts/CLI/NAME`
    let folders = |d: &Path| {
        let entries = std::fs::read_dir(d).into_iter().flatten().flatten();
        entries.map(|e| e.path()).filter(|p| p.is_dir())
    };
    let all =
        folders(&paths.data_dir.join("accounts")).flat_map(|cli| folders(&cli).collect::<Vec<_>>());
    out.extend(all.filter(|a| Some(a.as_path()) != account));
    out
}

/// `termos sandbox-exec [--probe] [--write PATH]… [--net] [--keep-env] -- PROGRAM ARGS…`:
/// restricts itself with Landlock, drops secret-looking variables and
/// runs the program in its place. Returns only on failure, with the exit
/// code to use (`--probe` returns 0 after printing what is enforced).
pub fn helper_main(args: &[String]) -> i32 {
    let mut writable = Vec::new();
    let mut readable = Vec::new();
    let mut protect: Vec<(PathBuf, bool)> = Vec::new();
    let mut net = false;
    let mut probe = false;
    let mut keep_env = false;
    let mut tmp: Option<PathBuf> = None;
    let mut rest: &[String] = &[];
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--probe" => probe = true,
            "--net" => net = true,
            "--keep-env" => keep_env = true,
            "--write" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    writable.push(PathBuf::from(p));
                }
            }
            "--read" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    readable.push(PathBuf::from(p));
                }
            }
            // Windows only: elsewhere bubblewrap mounts them read-only.
            "--protect" | "--unprotect" => {
                let on = args[i] == "--protect";
                i += 1;
                if let Some(p) = args.get(i) {
                    protect.push((PathBuf::from(p), on));
                }
            }
            "--tmp" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    writable.push(PathBuf::from(p));
                    tmp = Some(PathBuf::from(p));
                }
            }
            "--" => {
                rest = &args[i + 1..];
                break;
            }
            other => {
                eprintln!("termos sandbox-exec: unknown option {other}");
                return 2;
            }
        }
        i += 1;
    }
    if !probe && rest.is_empty() {
        eprintln!("termos sandbox-exec: nothing to run");
        return 2;
    }
    #[cfg(windows)]
    {
        // Windows has no /tmp to replace: the container has its own.
        let _ = tmp;
        windows_main(probe, &writable, &readable, &protect, net, keep_env, rest)
    }
    #[cfg(not(windows))]
    {
        // Everything not hidden is readable outside Windows.
        let _ = (readable, protect);
        unix_main(probe, &writable, net, keep_env, tmp.as_deref(), rest)
    }
}

/// The helper elsewhere: Landlock, then the command in its place.
#[cfg(not(windows))]
fn unix_main(
    probe: bool,
    writable: &[PathBuf],
    net: bool,
    keep_env: bool,
    tmp: Option<&Path>,
    rest: &[String],
) -> i32 {
    let status = landlock::restrict(writable, net);
    if probe {
        println!(
            "landlock: {}",
            match status {
                Ok(landlock::Enforced::Full) => "full",
                Ok(landlock::Enforced::Partial) => "partial",
                Ok(landlock::Enforced::None) | Err(_) => "none",
            }
        );
        return 0;
    }
    if let Err(e) = &status {
        eprintln!("termos sandbox-exec: Landlock failed: {e}");
        return 126;
    }
    let drop: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| !keep_env && is_secret_env(k))
        .collect();
    exec(rest, &drop, tmp)
}

/// The helper on Windows: the command in the AppContainer (D-108).
#[cfg(windows)]
fn windows_main(
    probe: bool,
    writable: &[PathBuf],
    readable: &[PathBuf],
    protect: &[(PathBuf, bool)],
    net: bool,
    keep_env: bool,
    argv: &[String],
) -> i32 {
    use appcontainer::{Access, Grant};

    let state = termos_core::paths::Paths::detect().state_dir;
    if probe {
        match appcontainer::probe(&state) {
            Ok(()) => println!("appcontainer: yes"),
            Err(e) => println!("appcontainer: no ({e})"),
        }
        return 0;
    }
    let mut wanted: Vec<Grant> = writable
        .iter()
        .map(|p| Grant {
            access: Access::Write,
            path: p.clone(),
        })
        .chain(protect.iter().filter(|(_, on)| *on).map(|(p, _)| Grant {
            access: Access::Protect,
            path: p.clone(),
        }))
        .collect();
    let unprotect: Vec<PathBuf> = protect
        .iter()
        .filter(|(_, on)| !*on)
        .map(|(p, _)| p.clone())
        .collect();
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let path: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let toolchains = profile
        .as_deref()
        .map(|home| appcontainer::toolchain_folders(&path, home))
        .unwrap_or_default();
    // The program itself, when named by its path (only the file).
    let program = Path::new(&argv[0]);
    let own = (program.is_absolute() && program.is_file()).then(|| program.to_path_buf());
    for p in readable.iter().cloned().chain(toolchains).chain(own) {
        wanted.push(Grant {
            access: Access::Read,
            path: p,
        });
    }
    let temp = appcontainer::temp(&state);
    let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(k, _)| keep_env || !k.to_str().is_some_and(is_secret_env))
        .filter(|(k, _)| {
            !temp.is_some()
                || !k.to_str().is_some_and(|k| {
                    k.eq_ignore_ascii_case("TEMP") || k.eq_ignore_ascii_case("TMP")
                })
        })
        .collect();
    if let Some(t) = &temp {
        env.push(("TEMP".into(), t.clone().into_os_string()));
        env.push(("TMP".into(), t.clone().into_os_string()));
    }
    match appcontainer::run(&state, argv, &wanted, &unprotect, net, &env) {
        // Exit codes are 32-bit on Windows; the helper passes them on.
        Ok(code) => code as i32,
        Err(e) => {
            eprintln!("termos sandbox-exec: cannot run {}: {e}", argv[0]);
            126
        }
    }
}

/// `termos sandbox reset` (Windows): takes back every folder TermOS gave
/// its AppContainer and deletes the container (D-108). Returns how many
/// grants were taken back.
#[cfg(windows)]
pub fn reset(state_dir: &Path) -> std::io::Result<usize> {
    appcontainer::reset(state_dir)
}

#[cfg(not(windows))]
fn command(argv: &[String], drop_env: &[String], tmp: Option<&Path>) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    for k in drop_env {
        cmd.env_remove(k);
    }
    if let Some(t) = tmp {
        cmd.env("TMPDIR", t);
    }
    cmd
}

#[cfg(unix)]
fn exec(argv: &[String], drop_env: &[String], tmp: Option<&Path>) -> i32 {
    use std::os::unix::process::CommandExt as _;
    let err = command(argv, drop_env, tmp).exec();
    eprintln!("termos sandbox-exec: cannot run {}: {err}", argv[0]);
    if err.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

#[cfg(not(any(unix, windows)))]
fn exec(argv: &[String], drop_env: &[String], tmp: Option<&Path>) -> i32 {
    match command(argv, drop_env, tmp).status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("termos sandbox-exec: cannot run {}: {e}", argv[0]);
            127
        }
    }
}

#[cfg(target_os = "linux")]
mod landlock {
    use std::path::PathBuf;

    use landlock::{
        ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        Scope, path_beneath_rules,
    };

    pub(super) enum Enforced {
        Full,
        Partial,
        None,
    }

    /// Device files every program may write.
    const DEVICES: &[&str] = &[
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
        "/dev/ptmx",
        "/dev/pts",
        "/dev/shm",
    ];

    pub(super) fn restrict(writable: &[PathBuf], net: bool) -> Result<Enforced, String> {
        let abi = ABI::V6;
        let write = AccessFs::from_write(abi);
        let s = |e: landlock::RulesetError| e.to_string();
        let mut rs = Ruleset::default().handle_access(write).map_err(s)?;
        if !net {
            rs = rs.handle_access(AccessNet::from_all(abi)).map_err(s)?;
        }
        rs = rs.scope(Scope::from_all(abi)).map_err(s)?;
        let status = rs
            .create()
            .map_err(s)?
            .add_rules(path_beneath_rules(writable, write))
            .map_err(s)?
            .add_rules(path_beneath_rules(DEVICES, write))
            .map_err(s)?
            .restrict_self()
            .map_err(s)?;
        Ok(match status.ruleset {
            RulesetStatus::FullyEnforced => Enforced::Full,
            RulesetStatus::PartiallyEnforced => Enforced::Partial,
            RulesetStatus::NotEnforced => Enforced::None,
        })
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod landlock {
    use std::path::PathBuf;

    pub(super) enum Enforced {
        #[allow(dead_code)]
        Full,
        #[allow(dead_code)]
        Partial,
        None,
    }

    pub(super) fn restrict(_writable: &[PathBuf], _net: bool) -> Result<Enforced, String> {
        Ok(Enforced::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(dir: &Path) -> Spec {
        Spec {
            workspace: dir.join("ws"),
            writable: vec![dir.join("cache")],
            readable: vec![dir.join("tools")],
            hidden: vec![
                dir.join("home/.ssh"),
                dir.join("home/.netrc"),
                dir.join("missing"),
            ],
            network: false,
            cwd: dir.join("ws"),
            keep_env: false,
            git_writable: false,
        }
    }

    /// What TermOS keeps about the user (D-135).
    #[test]
    fn agents_do_not_see_what_termos_keeps() {
        let data = tempfile::tempdir().expect("tempdir");
        let accounts = data.path().join("accounts");
        for a in ["claude/work", "claude/home", "codex/work"] {
            std::fs::create_dir_all(accounts.join(a)).expect("mkdir");
        }
        let paths = termos_core::paths::Paths {
            config_dir: "/c".into(),
            state_dir: "/s".into(),
            runtime_dir: "/r".into(),
            data_dir: data.path().to_owned(),
        };
        let record = Some(Path::new("/h/rec"));
        let all = private_folders(&paths, record);
        for p in ["/s".into(), accounts.clone(), "/h/rec".into()] {
            assert!(all.contains(&p), "{p:?}: {all:?}");
        }
        // An agent CLI needs its own account, its server the runs and the
        // audit log.
        let own = accounts.join("claude/work");
        let cli = private_from_clis(&paths, record, Some(&own));
        let hidden = |p: &Path| cli.iter().any(|h| p.starts_with(h));
        for p in ["/s/recordings/a", "/s/log/a", "/h/rec/a"] {
            assert!(hidden(Path::new(p)), "{p}: {cli:?}");
        }
        for p in ["claude/home/x", "codex/work/x"] {
            assert!(hidden(&accounts.join(p)), "{p}: {cli:?}");
        }
        for p in ["/s/runs/x.log", "/s/audit/x"] {
            assert!(!hidden(Path::new(p)), "{p}");
        }
        assert!(!hidden(&own.join("x")) && !hidden(&accounts.join("accounts.toml")));
    }

    /// A plugin's folder is in the state folder: that is hidden around it
    /// (D-135). Nor does a path that is not whole stop the sandbox.
    // bubblewrap, which Windows does not have.
    #[cfg(unix)]
    #[test]
    fn what_the_workspace_lives_in_is_hidden_around_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::policy::canonical(dir.path()).join("state");
        let own = state.join("plugins/clock");
        std::fs::create_dir_all(&own).expect("mkdir");
        let caps = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            landlock: Landlock::None,
            appcontainer: false,
        };
        let argv = |workspace: &Path| {
            let spec = Spec {
                workspace: workspace.to_owned(),
                writable: Vec::new(),
                readable: Vec::new(),
                hidden: vec![state.clone(), "src".into()],
                network: false,
                cwd: workspace.to_owned(),
                keep_env: false,
                git_writable: false,
            };
            let argv = wrap(&spec, &caps, SandboxMode::Auto, None, &["true".into()]);
            argv.expect("wrapped").join(" ")
        };
        let text = argv(&own);
        let hide = text.find(&format!("--tmpfs {}", state.display()));
        let bind = text.find(&format!("--bind {}", own.display()));
        assert!(hide.is_some() && hide < bind, "{text}");
        assert!(!text.contains("--tmpfs src"), "{text}");
        assert!(!argv(&state).contains(&format!("--tmpfs {}", state.display())));
        // Reached through a link: what it leads to is hidden.
        {
            let (big, link) = (state.join("../big"), state.join("../recordings"));
            std::fs::create_dir(&big).expect("mkdir");
            std::os::unix::fs::symlink(&big, &link).expect("link");
            let spec = Spec {
                workspace: own.clone(),
                writable: Vec::new(),
                readable: Vec::new(),
                hidden: vec![link.clone(), state.join("gone")],
                network: false,
                cwd: own.clone(),
                keep_env: false,
                git_writable: false,
            };
            let argv = wrap(&spec, &caps, SandboxMode::Auto, None, &["true".into()]);
            let text = argv.expect("wrapped").join(" ");
            let big = crate::policy::canonical(&big);
            assert!(
                text.contains(&format!("--tmpfs {}", big.display())),
                "{text}"
            );
            assert!(
                !text.contains("recordings") && !text.contains("gone"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_repositorys_git_folder_stays_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let d = crate::policy::canonical(dir.path());
        for p in ["ws/.git", "main/.git/worktrees/wt", "wt", "cache", "link"] {
            std::fs::create_dir_all(d.join(p)).expect("dir");
        }
        let own = d.join("main/.git/worktrees/wt");
        std::fs::write(d.join("wt/.git"), format!("gitdir: {}\n", own.display())).expect("file");
        std::fs::write(own.join("commondir"), "../..\n").expect("file");
        for g in [&own, &d.join("main/.git")] {
            std::fs::write(g.join("HEAD"), "ref: refs/heads/x\n").expect("file");
        }
        // A checkout: its folder. A worktree: its file; the folder it names
        // is outside, read-only like everything else.
        assert_eq!(protected(&[d.join("ws")]), [d.join("ws/.git")]);
        assert_eq!(protected(&[d.join("wt")]), [d.join("wt/.git")]);
        assert_eq!(
            git_folders(&d.join("wt/.git")),
            [own.clone(), d.join("main/.git")]
        );
        // Both writable: the shared folder too.
        assert_eq!(
            protected(&[d.join("wt"), d.join("main")]),
            [d.join("wt/.git"), own, d.join("main/.git")]
        );
        // No repository, or asked for by name.
        assert!(protected(&[d.join("cache")]).is_empty());
        assert!(protected(&[d.join("ws"), d.join("ws/.git")]).is_empty());

        if cfg!(target_os = "linux") {
            let full = Capabilities {
                bwrap: Some(PathBuf::from("/usr/bin/bwrap")),
                landlock: Landlock::Full,
                appcontainer: false,
            };
            let argv = vec!["true".to_owned()];
            let line = |git_writable| {
                let s = Spec {
                    workspace: d.join("wt"),
                    git_writable,
                    ..spec(&d)
                };
                wrap(&s, &full, SandboxMode::Auto, None, &argv)
                    .expect("wrap")
                    .join(" ")
            };
            let (wt, main) = (d.join("wt"), d.join("main/.git"));
            let ro = format!("--bind {0} {0}", wt.display());
            let git = format!("--ro-bind {0}/.git {0}/.git", wt.display());
            let text = line(false);
            assert!(
                text.find(&ro) < text.find(&git) && text.contains(&git),
                "{text}"
            );
            assert!(!text.contains(&format!("-- --bind {0} {0}", main.display())));
            assert!(
                text.contains(&format!("--ro-bind {0} {0}", main.display())),
                "{text}"
            );
            // A `.git` file that names a hidden folder shows nothing of it.
            let ssh = d.join("home/.ssh");
            std::fs::create_dir_all(&ssh).expect("dir");
            std::fs::write(ssh.join("HEAD"), "x").expect("file");
            std::fs::write(d.join("cache/.git"), format!("gitdir: {}\n", ssh.display()))
                .expect("file");
            let s = Spec {
                workspace: d.join("cache"),
                writable: vec![],
                git_writable: true,
                ..spec(&d)
            };
            let text = wrap(&s, &full, SandboxMode::Auto, None, &argv)
                .expect("wrap")
                .join(" ");
            assert!(
                !text.contains(&format!("bind {0} {0}", ssh.display())),
                "{text}"
            );
            let text = line(true);
            assert!(!text.contains(&git), "{text}");
            assert!(
                text.contains(&format!("--bind {0} {0}", main.display())),
                "{text}"
            );
        }
    }

    #[test]
    fn the_command_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["ws", "cache", "home/.ssh"] {
            std::fs::create_dir_all(dir.path().join(d)).expect("dir");
        }
        std::fs::write(dir.path().join("home/.netrc"), "x").expect("file");
        let argv = vec!["sh".to_owned(), "-c".into(), "make".into()];
        let helper = PathBuf::from("/opt/termos");
        let full = Capabilities {
            bwrap: Some(PathBuf::from("/usr/bin/bwrap")),
            landlock: Landlock::Full,
            appcontainer: false,
        };
        let line = wrap(
            &spec(dir.path()),
            &full,
            SandboxMode::Auto,
            Some(&helper),
            &argv,
        )
        .expect("wrap");
        let text = line.join(" ");
        let d = dir.path().display();
        if cfg!(target_os = "linux") {
            assert!(text.starts_with("/usr/bin/bwrap --die-with-parent --unshare-all --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp"), "{text}");
            assert!(text.contains(&format!("--tmpfs {d}/home/.ssh --ro-bind /dev/null {d}/home/.netrc --bind {d}/ws {d}/ws --bind {d}/cache {d}/cache --chdir {d}/ws -- /opt/termos sandbox-exec --write {d}/ws --write {d}/cache --write /tmp -- sh -c make")), "{text}");
            assert!(!text.contains("--share-net"));
        }
        let mut with_net = spec(dir.path());
        with_net.network = true;
        let line = wrap(&with_net, &full, SandboxMode::Auto, Some(&helper), &argv).expect("wrap");
        assert!(line.contains(&"--share-net".to_owned()));

        let none = Capabilities::none();
        assert!(
            wrap(
                &spec(dir.path()),
                &none,
                SandboxMode::Required,
                Some(&helper),
                &argv
            )
            .is_err()
        );
        assert_eq!(
            wrap(
                &spec(dir.path()),
                &full,
                SandboxMode::Off,
                Some(&helper),
                &argv
            )
            .expect("off"),
            argv
        );
        assert_eq!(none.confinement(SandboxMode::Auto), Confinement::None);
        assert_eq!(full.confinement(SandboxMode::Auto), Confinement::Full);
        let ll = Capabilities {
            bwrap: None,
            landlock: Landlock::Full,
            appcontainer: false,
        };
        assert_eq!(ll.confinement(SandboxMode::Auto), Confinement::Partial);
    }

    #[test]
    fn secret_looking_variables() {
        for name in [
            "ANTHROPIC_API_KEY",
            "GITHUB_TOKEN",
            "AWS_PROFILE",
            "SSH_AUTH_SOCK",
            "TERMOS",
            "TERMOS_PLUGIN_TOKEN",
            "DB_PASSWORD",
            "DBUS_SESSION_BUS_ADDRESS",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
        ] {
            assert!(is_secret_env(name), "{name}");
        }
        for name in [
            "PATH",
            "HOME",
            "TERM",
            "LANG",
            "CARGO_HOME",
            "TERMOS_PANE",
            "USER",
            "GIT_CONFIG_GLOBAL",
        ] {
            assert!(!is_secret_env(name), "{name}");
        }
    }
}
