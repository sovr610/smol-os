// SPDX-License-Identifier: GPL-3.0-or-later
//! Where agent commands run (ARCHITECTURE.md §11, D-061).
//!
//! On Linux a command runs under **bubblewrap**: new mount, PID, IPC, UTS
//! and network namespaces; the whole system bound read-only; the
//! workspace (and a profile's `write-paths`) bound read-write; a private
//! `/tmp`; keys and credentials (`~/.ssh`, keyrings, the runtime folder
//! with its D-Bus and TermOS sockets…) hidden behind empty folders, and
//! sockets that other programs listen on (Docker's) behind `/dev/null`;
//! and no network unless the call asked for it and the user agreed
//! ([`Network`]).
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
//!
//! An agent CLI as a whole, which makes sandboxes of its own, is wrapped by
//! [`around`].

#[cfg(any(windows, test))]
mod appcontainer;
pub mod around;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use termos_core::config::agents::SandboxMode;
use termos_core::programs;
pub use termos_core::secret_env::{is_secret_env, secret_env_names};

use crate::policy::{Confinement, canonical};

/// What this system offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// A working bubblewrap.
    pub bwrap: Option<PathBuf>,
    /// There is a bubblewrap, but it does not start here: what it said.
    pub refused: Option<String>,
    /// bubblewrap can put `/dev/null` in front of a socket: before 0.5.0 it
    /// could not, and did not start at all when asked to.
    pub masks: bool,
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
            refused: None,
            masks: false,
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
        let old = if self.masks {
            ""
        } else {
            "; bubblewrap older than 0.5.0 cannot hide sockets, such as Docker's"
        };
        let missing = match &self.refused {
            Some(why) => format!("bubblewrap does not start here: {why}"),
            None => "no bubblewrap".into(),
        };
        match (&self.bwrap, self.landlock) {
            (Some(_), Landlock::Full) => format!("sandbox: bubblewrap + Landlock{old}"),
            (Some(_), Landlock::Partial) => {
                format!("sandbox: bubblewrap + partial Landlock (older kernel){old}")
            }
            (Some(_), Landlock::None) => {
                format!("sandbox: bubblewrap (no Landlock in this kernel){old}")
            }
            (None, Landlock::Full | Landlock::Partial) => {
                format!(
                    "sandbox: Landlock only ({missing}): writes confined, reads not hidden; every command asks"
                )
            }
            (None, Landlock::None) if self.refused.is_some() => {
                format!("no sandbox ({missing}): every command asks")
            }
            (None, Landlock::None) if cfg!(target_os = "linux") => {
                "no sandbox (install bubblewrap): every command asks".into()
            }
            (None, Landlock::None) => "no sandbox on this system: every command asks".into(),
        }
    }

    /// Why commands cannot be fully confined here, for the question whether
    /// a project's checks may run without a sandbox; `None` when they can.
    pub fn missing(&self) -> Option<String> {
        if self.confinement(SandboxMode::Auto) == Confinement::Full {
            return None;
        }
        Some(match &self.refused {
            Some(why) => {
                let hint = hint(&|f| std::fs::read_to_string(f).ok());
                let hint = hint.map(|h| format!(" ({h})")).unwrap_or_default();
                format!("bubblewrap is installed, but does not start here: {why}{hint}")
            }
            None if cfg!(target_os = "linux") => "bubblewrap is not installed".into(),
            None if cfg!(windows) => "Windows does not let TermOS make its AppContainer".into(),
            None => "TermOS has none for this system".into(),
        })
    }
}

/// What keeps bubblewrap from starting on this system, and how to allow it.
pub fn hint(read: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    let is = read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")?;
    (is.trim() == "1").then_some(
        "Ubuntu's AppArmor forbids it: `sudo sysctl -w \
         kernel.apparmor_restrict_unprivileged_userns=0` allows it to every program until the \
         next start",
    )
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
    let (mut bwrap, mut refused, mut masks) = (None, None, false);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let here = std::env::current_dir().ok();
    if let Some(found) = programs::find_in("bwrap", &path, here.as_deref()) {
        match starts(&found, true) {
            Ok(()) => (bwrap, masks) = (Some(found), true),
            Err(_) => match starts(&found, false) {
                Ok(()) => bwrap = Some(found),
                Err(why) => refused = Some(why),
            },
        }
    }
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
    tracing::info!(
        "sandbox probe: bwrap {bwrap:?} (refused: {refused:?}, masks: {masks}), landlock {landlock:?}"
    );
    Capabilities {
        bwrap,
        refused,
        masks,
        landlock,
        appcontainer: false,
    }
}

/// Whether `bwrap` can make its namespaces here, and with `mask` also
/// whether it can put a file in front of something that is no regular one
/// (a device stands in for a socket); else what it says.
fn starts(bwrap: &Path, mask: bool) -> Result<(), String> {
    let mut args = vec!["--ro-bind", "/", "/", "--unshare-all"];
    args.extend(NO_CAPABILITIES);
    if mask {
        args.extend(["--ro-bind", "/dev/null", "/dev/zero"]);
    }
    args.extend(["--dev", "/dev", "--proc", "/proc", "--", "true"]);
    let out = Command::new(bwrap)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let line = said.lines().map(str::trim).find(|l| !l.is_empty());
    let line = line.map(|l| l.strip_prefix("bwrap: ").unwrap_or(l));
    Err(match line {
        Some(l) => l.chars().filter(|c| !c.is_control()).take(300).collect(),
        None => format!("{}", out.status),
    })
}

/// Root's rights go with the sandbox: started by root, a command in it could
/// mount the system writable again and take away what hides the keys.
const NO_CAPABILITIES: [&str; 2] = ["--cap-drop", "ALL"];

/// What network a command in the sandbox has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Network {
    /// None: no TCP at all.
    #[default]
    None,
    /// One of its own, with only itself in it: its servers and clients find
    /// each other on 127.0.0.1, and nothing else is there, neither the
    /// internet nor the servers of this computer. Only bubblewrap can give
    /// it; elsewhere it is as [`Network::None`].
    Local,
    /// The computer's.
    Full,
}

impl Network {
    /// The computer's, or none.
    pub fn full(yes: bool) -> Self {
        if yes { Self::Full } else { Self::None }
    }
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
    /// Hide also the Unix sockets that other programs listen on when the
    /// command starts: they are reachable whatever its network is.
    pub hide_sockets: bool,
    pub network: Network,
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
    let real = |p: PathBuf| p.exists().then(|| canonical(&p));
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
    build(spec, &[], None, caps, mode, helper, argv)
}

/// [`wrap`], with `binds` in it. `cli`: `argv` is an agent CLI that makes
/// sandboxes of its own ([`around::wrap_cli`]).
pub(crate) fn build(
    spec: &Spec,
    binds: &[around::Bind],
    cli: Option<around::Cli>,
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
        // Nothing is mounted anywhere: each is granted where it really is.
        for b in binds {
            v.push(if b.write { "--write" } else { "--read" }.into());
            v.push(b.from.display().to_string());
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
        if spec.network == Network::Full {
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
    let mut repositories = git_folders(&spec.workspace.join(".git"));
    if cli.is_some() && !spec.cwd.starts_with(&spec.workspace) {
        // It only reads there.
        repositories.extend(git_folders(&spec.cwd.join(".git")));
    }
    let outside: Vec<PathBuf> = repositories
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
        (Some(helper), true) if cli.is_some() => {
            let mut v = vec![helper.display().to_string(), "sandbox-exec".into()];
            v.push("--scopes-only".into());
            if cli.is_some_and(|c| c.headless) {
                v.push("--tell".into());
            }
            v.push("--".into());
            v.extend(argv.iter().cloned());
            v
        }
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
            // Landlock knows no difference between this computer and the
            // rest: a network of its own is bubblewrap's to give.
            let alone = spec.network == Network::Local && caps.bwrap.is_some();
            if spec.network == Network::Full || alone {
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
    if cli.is_some_and(|c| c.headless) {
        // It could type into the terminal TermOS was started from.
        v.push("--new-session".into());
    }
    v.extend(NO_CAPABILITIES.map(str::to_owned));
    if spec.network == Network::Full {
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
    let home = std::env::var_os("HOME").map(|h| canonical(Path::new(&h)));
    // Not through a link: inside, bubblewrap can make no folder below one.
    let writable: Vec<PathBuf> = writable.iter().map(|w| canonical(w)).collect();
    // In a folder without git [`programs`] cannot tell. (With all of the
    // system to write in, this is the least of it.)
    let theirs = |w: &&PathBuf| w.parent().is_some() && bwrap.starts_with(w);
    if let Some(w) = writable.iter().find(theirs) {
        return Err(SandboxError(format!(
            "{} is in {}, which the command may change",
            bwrap.display(),
            w.display()
        )));
    }
    let sockets = if spec.hide_sockets && caps.masks {
        let mut there = listening_sockets(spec.network);
        // Not where they are out of sight already, or the command's own.
        there.retain(|s| {
            let covered = ["/tmp", "/dev", "/proc"].iter().any(|d| s.starts_with(d));
            let below = |all: &[PathBuf]| all.iter().any(|d| s.starts_with(d));
            !covered && !below(&spec.hidden) && !below(&writable)
        });
        there
    } else {
        Vec::new()
    };
    let text = |p: &Path| p.display().to_string();
    let mut mounts: Vec<(PathBuf, Vec<String>)> = Vec::new();
    let instead: Vec<PathBuf> = binds.iter().map(|b| around::target(&b.to)).collect();
    for h in spec.hidden.iter().chain(&sockets) {
        if !h.is_absolute() {
            continue;
        }
        // A link would be hidden, not what it leads to.
        let Ok(h) = std::fs::canonicalize(h) else {
            continue;
        };
        // Never the workspace itself. What it lives in is hidden around it
        // (a plugin's folder is in TermOS's state folder), but for the home
        // folder, which has the programs too.
        let around = writable.iter().any(|w| w.starts_with(&h));
        let everything = home.as_ref().is_some_and(|d| d.starts_with(&h));
        if writable.contains(&h) || (around && everything) || instead.contains(&h) {
            continue;
        }
        match std::fs::metadata(&h) {
            Ok(m) if m.is_dir() => mounts.push((h.clone(), vec!["--tmpfs".into(), text(&h)])),
            Ok(m) if !m.is_file() && !caps.masks => {}
            Ok(_) => mounts.push((
                h.clone(),
                vec!["--ro-bind".into(), "/dev/null".into(), text(&h)],
            )),
            Err(_) => {}
        }
    }
    for w in writable.iter().filter(|w| w.exists()) {
        mounts.push((w.clone(), vec!["--bind".into(), text(w), text(w)]));
    }
    let hidden: Vec<PathBuf> = spec.hidden.iter().map(|h| canonical(h)).collect();
    mounts.extend(around::mounts(binds, &hidden, &mounts)?);
    // Where the command starts must exist inside, even under the private
    // /tmp or a hidden folder: read-only unless it is writable anyway.
    let real = cli.map(|_| canonical(&spec.cwd));
    let cwd = real.as_ref().unwrap_or(&spec.cwd);
    let elsewhere = !writable.iter().any(|w| cwd.starts_with(w)) && cwd.exists();
    if cli.is_some() && elsewhere {
        // Before what is hidden in it: a CLI starts in a project that it only
        // reads, and that can be the user's `~/.config`.
        mounts.push((cwd.clone(), vec!["--ro-bind".into(), text(cwd), text(cwd)]));
    }
    // A mount covers what is mounted below it already: the outer ones first.
    // So `~/.ssh` stays hidden when the workspace is the home folder.
    mounts.sort_by_key(|(p, _)| p.components().count());
    let started = match (cli, helper) {
        (Some(_), Some(h)) => around::programs(&[h, Path::new(&argv[0])], &mounts),
        _ => Vec::new(),
    };
    // The helper starts inside: also when TermOS lies where nothing is to be
    // seen (started from `/tmp`, or from its own data folder).
    let helper = helper.filter(|_| cli.is_none()).filter(|h| {
        cfg!(target_os = "linux")
            && h.is_file()
            && (h.starts_with("/tmp") || mounts.iter().any(|(m, _)| h.starts_with(m)))
    });
    v.extend(mounts.into_iter().flat_map(|(_, args)| args));
    if !spec.git_writable {
        for p in outside.iter().chain(&protected) {
            let p = p.display().to_string();
            v.extend(["--ro-bind".into(), p.clone(), p]);
        }
    }
    if let Some(h) = helper {
        v.extend(["--ro-bind".into(), text(h), text(h)]);
    }
    v.extend(started);
    if cli.is_none() && elsewhere {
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

/// What agents' commands do not see: the credentials in the home folder and
/// where a variable says they are instead, the runtime folder (D-Bus,
/// ssh-agent, Podman's and TermOS's sockets), Docker's and Podman's other
/// sockets, what TermOS keeps about the user ([`private_folders`]) and its
/// secrets file.
pub fn hidden(
    paths: &termos_core::paths::Paths,
    home: Option<&Path>,
    record_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = credentials(home);
    // Where the programs' own variables put them.
    for (name, inside) in [
        ("CARGO_HOME", "credentials.toml"),
        ("CARGO_HOME", "credentials"),
        ("NPM_CONFIG_USERCONFIG", ""),
        ("DOCKER_CONFIG", ""),
        ("CLAUDE_CONFIG_DIR", ""),
        ("ANTHROPIC_CONFIG_DIR", ""),
        ("CODEX_HOME", ""),
        ("GEMINI_CLI_HOME", ".gemini"),
        ("XDG_CONFIG_HOME", "git/credentials"),
        ("XDG_CONFIG_HOME", "gh"),
        ("XDG_CONFIG_HOME", "glab-cli"),
        ("GRADLE_USER_HOME", "gradle.properties"),
    ] {
        if let Some(at) = std::env::var_os(name).filter(|v| !v.is_empty()) {
            let at = PathBuf::from(at);
            out.push(if inside.is_empty() {
                at
            } else {
                at.join(inside)
            });
        }
    }
    out.extend(runtime_dir());
    out.push(paths.runtime_dir.clone());
    out.extend(private_folders(paths, record_dir));
    out.push(crate::secrets::file_path(&paths.data_dir));
    out.extend(container_sockets_here());
    out
}

/// The files and folders in the home folder that hold sign-ins and keys.
pub fn credentials(home: Option<&Path>) -> Vec<PathBuf> {
    let all = crate::policy::SENSITIVE_IN_HOME.iter();
    home.iter()
        .flat_map(|h| all.clone().map(move |s| h.join(s)))
        .collect()
}

/// The sockets of Docker, Podman and containerd, by name: whoever may use
/// one can start a container that has all of this computer's files, and
/// they can appear while an agent is at work. `runtime_dir` has those that
/// run as the user. And the folder of WSL's, which start programs on Windows
/// and are made anew for each terminal.
pub fn container_sockets(docker_host: Option<&str>, runtime_dir: Option<&Path>) -> Vec<PathBuf> {
    let named = docker_host.and_then(|h| h.strip_prefix("unix://"));
    let known = [
        "/run/docker.sock",
        "/var/run/docker.sock",
        "/run/podman",
        "/run/containerd",
        "/run/WSL",
    ];
    let own = ["docker.sock", "podman", "containerd"];
    named
        .into_iter()
        .chain(known)
        .map(PathBuf::from)
        .chain(runtime_dir.into_iter().flat_map(|d| own.map(|s| d.join(s))))
        .collect()
}

/// [`container_sockets`] as the environment names them.
pub(crate) fn container_sockets_here() -> Vec<PathBuf> {
    let docker = std::env::var("DOCKER_HOST").ok();
    container_sockets(docker.as_deref(), runtime_dir().as_deref())
}

fn runtime_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty());
    dir.map(PathBuf::from)
}

/// The Unix sockets that programs on this computer listen on and the user
/// may write to, so connect to; but for those a program with `network` may
/// ask for names ([`answers_names`]).
pub fn listening_sockets(network: Network) -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let me = termos_core::paths::current_uid();
        let text = std::fs::read("/proc/net/unix").unwrap_or_default();
        let mut all = parse_listening(&String::from_utf8_lossy(&text));
        // Of a group: perhaps one of the user's. Root may use every one.
        all.retain(|p| {
            std::fs::symlink_metadata(p)
                .is_ok_and(|m| me == 0 || m.uid() == me || m.mode() & 0o022 != 0)
        });
        all.retain(|p| !answers_names(p, network));
        all
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = network;
        Vec::new()
    }
}

/// Whether a system service that tells names listens at `socket`. Without
/// those that know the users, a user of a company's directory (SSSD) has no
/// name and no home folder. Those that look up hosts are only for a program
/// with the network: without it, a question for a name can carry data out.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn answers_names(socket: &Path, network: Network) -> bool {
    let users = ["/var/lib/sss/pipes", "/run/systemd/userdb"];
    let hosts = ["/run/nscd", "/var/run/nscd", "/run/systemd/resolve"];
    let at = |all: &[&str]| all.iter().any(|d| socket.starts_with(d));
    at(&users) || network == Network::Full && at(&hosts)
}

/// The paths of the listening sockets in the text of `/proc/net/unix`: `Num:
/// RefCount Protocol Flags Type St Inode Path`. Not those without a file
/// (`@name`), which a network namespace hides.
pub fn parse_listening(text: &str) -> Vec<PathBuf> {
    /// `__SO_ACCEPTCON`
    const LISTENS: u32 = 0x1_0000;
    /// Each is one mount more.
    const MOST: usize = 500;
    let mut out: Vec<PathBuf> = Vec::new();
    for line in text.lines().skip(1) {
        let mut rest = line;
        let mut fields = [""; 7];
        for f in &mut fields {
            rest = rest.trim_start();
            let (one, after) = rest.split_once(' ').unwrap_or((rest, ""));
            (*f, rest) = (one, after);
        }
        let listens = u32::from_str_radix(fields[3], 16).is_ok_and(|f| f & LISTENS != 0);
        let path = PathBuf::from(rest);
        if listens && rest.starts_with('/') && !out.contains(&path) {
            out.push(path);
            if out.len() == MOST {
                break;
            }
        }
    }
    out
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

/// Where the harness keeps the copies of `.claude.json` that its sandboxed
/// Claude Codes work with: there can be keys in them.
pub fn state_copies(paths: &termos_core::paths::Paths) -> PathBuf {
    paths.runtime_dir.join("claude-box")
}

/// The same for an agent CLI in the sandbox, whose own sign-in is among them
/// (`account`: its folder), and whose TermOS MCP server reads runs. (It
/// cannot write its audit log there, so it only reads.) What is not there yet
/// has to be made first: nothing can be put over it.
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
        // Comments and logs of other projects' pull requests, and who is
        // signed in where.
        paths.state_dir.join("follows"),
        crate::mcp::tokens::folder(&paths.state_dir),
        state_copies(paths),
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
///
/// `--scopes-only` is for a program that makes sandboxes of its own
/// ([`around`]): of Landlock only the scopes, and the environment as it is.
/// `--tell`: say so on stderr just before it begins.
pub fn helper_main(args: &[String]) -> i32 {
    let mut writable = Vec::new();
    let mut readable = Vec::new();
    let mut protect: Vec<(PathBuf, bool)> = Vec::new();
    let mut net = false;
    let mut probe = false;
    let mut keep_env = false;
    let (mut scopes_only, mut tell) = (false, false);
    let mut tmp: Option<PathBuf> = None;
    let mut rest: &[String] = &[];
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--probe" => probe = true,
            "--net" => net = true,
            "--keep-env" => keep_env = true,
            "--scopes-only" => scopes_only = true,
            "--tell" => tell = true,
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
        let _ = (tmp, scopes_only, tell);
        windows_main(probe, &writable, &readable, &protect, net, keep_env, rest)
    }
    #[cfg(not(windows))]
    {
        // Everything not hidden is readable outside Windows.
        let _ = (readable, protect);
        if scopes_only && !probe {
            return scoped_main(tell, rest);
        }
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

/// The helper in the sandbox around an agent CLI ([`around`]).
#[cfg(not(windows))]
fn scoped_main(tell: bool, rest: &[String]) -> i32 {
    if let Err(e) = landlock::scopes() {
        eprintln!("termos sandbox-exec: Landlock failed: {e}");
        return 126;
    }
    if tell {
        eprintln!("{}", around::STARTED);
    }
    exec(rest, &[], None)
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
    eprintln!("{}{}: {err}", around::CANNOT_RUN, argv[0]);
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

    /// No signals to processes outside and no abstract sockets of theirs, as
    /// far as the kernel knows these. Files and ports stay as they are:
    /// bubblewrap holds the files, and can mount only without rules for them.
    pub(super) fn scopes() -> Result<(), String> {
        let s = |e: landlock::RulesetError| e.to_string();
        Ruleset::default()
            .scope(Scope::from_all(ABI::V6))
            .and_then(|r| r.create())
            .and_then(|r| r.restrict_self())
            .map(|_| ())
            .map_err(s)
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

    pub(super) fn scopes() -> Result<(), String> {
        Ok(())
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
            hide_sockets: false,
            network: Network::None,
            cwd: dir.join("ws"),
            keep_env: false,
            git_writable: false,
        }
    }

    #[test]
    fn apparmor_is_named_where_it_forbids_sandboxes() {
        let with = |v: Option<&'static str>| hint(&move |_| v.map(str::to_owned));
        assert!(with(Some("1\n")).is_some_and(|h| h.contains("sudo sysctl -w kernel.apparmor")));
        assert_eq!((with(Some("0\n")), with(None)), (None, None));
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
        for p in [
            "/s/recordings/a",
            "/s/log/a",
            "/h/rec/a",
            "/s/follows/a",
            "/s/mcp/a",
            "/r/claude-box/1-a/state.json",
        ] {
            assert!(hidden(Path::new(p)), "{p}: {cli:?}");
        }
        for p in ["claude/home/x", "codex/work/x"] {
            assert!(hidden(&accounts.join(p)), "{p}: {cli:?}");
        }
        for p in ["/s/runs/x.log", "/s/audit/x", "/r/default.sock"] {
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
        let state = canonical(dir.path()).join("state");
        let own = state.join("plugins/clock");
        std::fs::create_dir_all(&own).expect("mkdir");
        let caps = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            refused: None,
            masks: true,
            landlock: Landlock::None,
            appcontainer: false,
        };
        let argv = |workspace: &Path| {
            let spec = Spec {
                workspace: workspace.to_owned(),
                writable: Vec::new(),
                readable: Vec::new(),
                hidden: vec![state.clone(), "src".into()],
                hide_sockets: false,
                network: Network::None,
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
                hide_sockets: false,
                network: Network::None,
                cwd: own.clone(),
                keep_env: false,
                git_writable: false,
            };
            let argv = wrap(&spec, &caps, SandboxMode::Auto, None, &["true".into()]);
            let text = argv.expect("wrapped").join(" ");
            let big = canonical(&big);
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
        let d = canonical(dir.path());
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
                refused: None,
                masks: true,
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
            refused: None,
            masks: true,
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
            assert!(text.starts_with("/usr/bin/bwrap --die-with-parent --unshare-all --cap-drop ALL --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp"), "{text}");
            assert!(text.contains(&format!("--bind {d}/ws {d}/ws --bind {d}/cache {d}/cache --tmpfs {d}/home/.ssh --ro-bind /dev/null {d}/home/.netrc --chdir {d}/ws -- /opt/termos sandbox-exec --write {d}/ws --write {d}/cache --write /tmp -- sh -c make")), "{text}");
            assert!(!text.contains("--share-net"));
        }
        let mut with_net = spec(dir.path());
        with_net.network = Network::Full;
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
            refused: None,
            masks: false,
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

    #[cfg(unix)]
    fn bubblewrap() -> Capabilities {
        Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            refused: None,
            masks: true,
            landlock: Landlock::Full,
            appcontainer: false,
        }
    }

    /// What makes the sandbox runs outside of it. With a virtual environment
    /// or `node_modules/.bin` on the `PATH`, an agent's command could have put
    /// it there.
    #[cfg(unix)]
    #[test]
    fn a_sandbox_the_command_may_change_is_not_used() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = canonical(dir.path());
        // Without git nobody can tell; but not one the command may change.
        let caps = Capabilities {
            bwrap: Some(top.join("ws/bin/bwrap")),
            ..bubblewrap()
        };
        std::fs::create_dir(top.join("ws")).expect("mkdir");
        // Also through a link.
        std::os::unix::fs::symlink(top.join("ws"), top.join("work")).expect("link");
        for ws in ["ws", "work"] {
            let mut spec = spec(&top);
            spec.workspace = top.join(ws);
            let refused = wrap(&spec, &caps, SandboxMode::Auto, None, &["x".into()]);
            let why = refused.expect_err("refused").0;
            assert!(why.contains("the command may change"), "{why}");
        }
        // Someone may work at the top of the system.
        let mut all = spec(&top);
        all.workspace = "/".into();
        assert!(wrap(&all, &caps, SandboxMode::Auto, None, &["x".into()]).is_ok());
    }

    /// A network of its own is bubblewrap's to give: with Landlock alone it
    /// would be the computer's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_local_network_needs_bubblewrap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let helper = PathBuf::from("/usr/bin/termos");
        let none = Capabilities {
            bwrap: None,
            masks: false,
            ..bubblewrap()
        };
        let line = |caps: &Capabilities, network| {
            let s = Spec {
                network,
                ..spec(dir.path())
            };
            let argv = wrap(&s, caps, SandboxMode::Auto, Some(&helper), &["x".into()]);
            let argv = argv.expect("wrapped");
            let has = |a: &str| argv.iter().any(|x| x == a);
            (has("--share-net"), has("--net"))
        };
        assert_eq!(line(&bubblewrap(), Network::None), (false, false));
        assert_eq!(line(&bubblewrap(), Network::Local), (false, true));
        assert_eq!(line(&bubblewrap(), Network::Full), (true, true));
        assert_eq!(line(&none, Network::Local), (false, false));
        assert_eq!(line(&none, Network::Full), (false, true));
    }

    #[test]
    fn sign_ins_and_container_sockets_are_hidden() {
        let paths = termos_core::paths::Paths {
            config_dir: "/c".into(),
            state_dir: "/s".into(),
            runtime_dir: "/r".into(),
            data_dir: "/d".into(),
        };
        let all = hidden(&paths, Some(Path::new("/h")), Some(Path::new("/rec")));
        for p in [
            "/h/.ssh",
            "/h/.claude",
            "/h/.claude.json",
            "/h/.config/anthropic",
            "/h/.codex",
            "/h/.gemini",
            "/h/.cargo/credentials.toml",
            "/h/.npmrc",
            "/h/.pypirc",
            "/h/.docker",
            "/h/.config/git/credentials",
            "/h/.config/glab-cli",
            "/h/.gradle/gradle.properties",
            "/run/docker.sock",
            "/run/podman",
            "/run/WSL",
            "/s",
            "/r",
            "/rec",
            "/d/accounts",
            "/d/secrets.age",
        ] {
            assert!(all.contains(&PathBuf::from(p)), "{p}: {all:?}");
        }
        // Those that run as the user are where the rest of the runtime
        // folder stays in sight for an agent CLI.
        let run = Some(Path::new("/run/user/7"));
        let named = container_sockets(Some("unix:///x/docker.sock"), run);
        assert_eq!(named[0], Path::new("/x/docker.sock"));
        for own in ["docker.sock", "podman"] {
            assert!(named.contains(&Path::new("/run/user/7").join(own)));
        }
        let remote = container_sockets(Some("tcp://10.0.0.1:2375"), None);
        assert!(remote.iter().all(|p| p.starts_with("/")), "{remote:?}");
    }

    #[test]
    fn listening_sockets_are_read_from_the_kernels_list() {
        let text = "Num       RefCount Protocol Flags    Type St Inode Path
0000000050e138da: 00000002 00000000 00010000 0001 01 562952 /run/a b.sock
0000000050e138db: 00000002 00000000 00010000 0001 01   132 @/tmp/.X11-unix/X0
0000000050e138dc: 00000003 00000000 00000000 0001 03 40404 /run/connected
0000000050e138dd: 00000002 00000000 00010000 0001 01 7
0000000050e138de: 00000002 00000000 00010000 0001 01 562952 /run/a b.sock
0000000050e138df: 00000002 00000000 00010000 0005 01 9 /run/udev/control
nonsense
";
        assert_eq!(
            parse_listening(text),
            [Path::new("/run/a b.sock"), Path::new("/run/udev/control")]
        );
        assert!(parse_listening("").is_empty());
    }

    /// The workspace is mounted over what was hidden in it, unless that comes
    /// after it: a home folder kept in git has the keys in it.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_is_hidden_in_the_workspace_stays_hidden() {
        let dir = tempfile::tempdir().expect("tempdir");
        // As the kernel names it: the sandbox makes no folder below a link.
        let real = dir.path().canonicalize().expect("real");
        let home = real.join("home");
        let cache = home.join(".state/termos/cache");
        for d in [home.join(".ssh"), cache.clone()] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let link = real.join("link");
        std::os::unix::fs::symlink(&home, &link).expect("link");
        for home in [&home, &link] {
            let s = Spec {
                workspace: home.clone(),
                writable: vec![home.join(".state/termos/cache")],
                hidden: vec![home.join(".ssh"), home.join(".state/termos")],
                cwd: home.clone(),
                ..spec(&real)
            };
            let argv = wrap(&s, &bubblewrap(), SandboxMode::Auto, None, &["x".into()]);
            let line = argv.expect("wrapped").join(" ");
            let at = |how: &str, p: &Path| {
                let mount = format!(" {how} {} ", p.display());
                line.find(&mount)
                    .unwrap_or_else(|| panic!("{mount}: {line}"))
            };
            let real = real.join("home");
            let workspace = at("--bind", &real);
            assert!(workspace < at("--tmpfs", &real.join(".ssh")), "{line}");
            let state = at("--tmpfs", &real.join(".state/termos"));
            assert!(workspace < state && state < at("--bind", &cache), "{line}");
        }
    }

    /// An old bubblewrap does not start when told to hide a socket; without
    /// it there would be no sandbox at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_bubblewrap_that_can_is_told_to_hide_sockets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let line = |masks| {
            let s = Spec {
                // No regular file either.
                hidden: vec!["/dev/full".into()],
                ..spec(dir.path())
            };
            let caps = Capabilities {
                masks,
                ..bubblewrap()
            };
            wrap(&s, &caps, SandboxMode::Auto, None, &["x".into()])
                .expect("wrapped")
                .join(" ")
        };
        assert!(line(true).contains("--ro-bind /dev/null /dev/full"));
        assert!(!line(false).contains("/dev/full"));
        let old = Capabilities {
            masks: false,
            ..bubblewrap()
        };
        assert!(old.describe(SandboxMode::Auto).contains("older than 0.5.0"));
    }

    /// A bubblewrap that does not start here says why, and that is shown.
    #[cfg(unix)]
    #[test]
    fn what_bubblewrap_says_is_shown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bwrap = dir.path().join("bwrap");
        // Not by this process: a child another test starts meanwhile would
        // hold it open, and it could not run ("Text file busy").
        let script = "printf '#!/bin/sh\\necho \"bwrap: setting up uid map: Permission denied\" >&2\\nexit 1\\n' > \"$1\"; chmod 755 \"$1\"";
        let made = Command::new("/bin/sh")
            .args(["-c", script, "sh"])
            .arg(&bwrap)
            .status();
        assert!(made.expect("sh").success());
        let why = starts(&bwrap, true).expect_err("refused");
        assert_eq!(why, "setting up uid map: Permission denied");
        let caps = Capabilities {
            refused: Some(why.clone()),
            ..Capabilities::none()
        };
        assert!(caps.describe(SandboxMode::Auto).contains(&why));
        assert!(caps.missing().is_some_and(|m| m.contains(&why)));
        let landlock = Capabilities {
            landlock: Landlock::Full,
            ..caps
        };
        assert!(landlock.describe(SandboxMode::Auto).contains(&why));
        assert!(landlock.missing().is_some_and(|m| m.contains(&why)));
        assert_eq!(bubblewrap().missing(), None);
    }
}
