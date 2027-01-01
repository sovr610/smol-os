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
//! variables that look like secrets, and last it limits which system calls
//! are left ([`filter`], D-167). The helper is the same `termos` binary, so
//! no code runs between `fork` and `exec` (D-061).
//!
//! Without bubblewrap the helper's Landlock layer still confines writes,
//! but reads are not hidden and the network is only partly closed: every
//! command then asks.
//!
//! On Windows the helper runs the command in an **AppContainer**
//! ([`appcontainer`], D-108): the workspace writable, toolchains readable,
//! the rest of the user's profile out of reach, no network unless asked. Each
//! plugin has a container of its own ([`plugin`], D-170).
//!
//! On macOS a command runs under **Seatbelt** ([`seatbelt`], D-169): writes
//! only in its folders and a temporary one, keys and credentials out of
//! reach, no network unless asked.
//!
//! Without any of these (old kernels), commands run as they are and every one
//! asks, with a warning.
//!
//! An agent CLI as a whole, which makes sandboxes of its own, is wrapped by
//! [`around`].
//!
//! [`build`] decides what is hidden, writable and read-only, and hands over to
//! the file of the sandbox that is there: [`bwrap`], [`seatbelt`] or
//! [`appcontainer`].

// Only Windows makes and grants a container; the line for the helper is made,
// and tested, anywhere.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
mod appcontainer;
pub mod around;
mod bwrap;
// Only Linux has it; made, and tested, anywhere.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
mod filter;
#[cfg(target_os = "linux")]
mod init;
// Only Windows starts one so; what it is given is decided, and tested, anywhere.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
mod plugin;
mod seatbelt;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use termos_core::config::agents::SandboxMode;
use termos_core::programs;
pub use termos_core::secret_env::{is_secret_env, secret_env_names};

pub use plugin::Plugin;
#[cfg(windows)]
pub use plugin::run as run_plugin;

use crate::policy::{Confinement, canonical};

/// What this system offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// A working bubblewrap.
    pub bwrap: Option<PathBuf>,
    /// There is a bubblewrap, but it does not start here: what it said. On
    /// macOS why Seatbelt is not used.
    pub refused: Option<String>,
    /// bubblewrap can put `/dev/null` in front of a socket: before 0.5.0 it
    /// could not, and did not start at all when asked to.
    pub masks: bool,
    pub landlock: Landlock,
    /// Windows: the helper can run commands in an AppContainer.
    pub appcontainer: bool,
    /// macOS: `sandbox-exec` starts commands, and what must be refused in it
    /// is.
    pub seatbelt: bool,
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
            seatbelt: false,
        }
    }

    /// How confined commands are under `mode`.
    pub fn confinement(&self, mode: SandboxMode) -> Confinement {
        match (mode, &self.bwrap, self.landlock) {
            (SandboxMode::Off, _, _) => Confinement::None,
            (_, Some(_), _) => Confinement::Full,
            _ if self.appcontainer || self.seatbelt => Confinement::Full,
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
        if self.seatbelt {
            return "sandbox: Seatbelt".into();
        }
        let old = if self.masks {
            ""
        } else {
            "; bubblewrap older than 0.5.0 cannot hide sockets, such as Docker's"
        };
        let missing = match &self.refused {
            Some(why) if cfg!(target_os = "macos") => {
                format!("Seatbelt does not work here: {why}")
            }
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
                    "sandbox: Landlock only ({missing}): commands cannot change your other files, but can read them; every command asks"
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

    /// What the user can do for a whole sandbox where bubblewrap is missing.
    /// (Why one that is there does not start, [`hint`] may know.)
    pub fn advice(&self) -> Option<&'static str> {
        let missing = cfg!(target_os = "linux") && self.bwrap.is_none() && self.refused.is_none();
        missing.then_some(
            "For a whole one install bubblewrap: `sudo apt install bubblewrap`, `sudo dnf install \
             bubblewrap` or as your system does it (docs/sandbox.md)",
        )
    }

    /// Why commands cannot be fully confined here, for the question whether
    /// a project's checks may run without a sandbox; `None` when they can.
    pub fn missing(&self) -> Option<String> {
        if self.confinement(SandboxMode::Auto) == Confinement::Full {
            return None;
        }
        Some(match &self.refused {
            Some(why) if cfg!(target_os = "macos") => {
                format!("Seatbelt, macOS's sandbox, does not work here: {why}")
            }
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
        let appcontainer = says(helper, "--probe").is_some_and(|said| appcontainer_in(&said));
        tracing::info!("sandbox probe: AppContainer {appcontainer}");
        return Capabilities {
            appcontainer,
            ..Capabilities::none()
        };
    }
    // macOS: the helper tries the rules out.
    if cfg!(target_os = "macos") {
        let tried = match helper {
            Some(_) => seatbelt_in(&says(helper, "--probe").unwrap_or_default()),
            None => Err("its helper, the `termos` program, is missing".into()),
        };
        tracing::info!("sandbox probe: Seatbelt {tried:?}");
        return Capabilities {
            seatbelt: tried.is_ok(),
            refused: tried.err(),
            ..Capabilities::none()
        };
    }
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
    let landlock = says(helper, "--probe").map_or(Landlock::None, |said| landlock_in(&said));
    tracing::info!(
        "sandbox probe: bwrap {bwrap:?} (refused: {refused:?}, masks: {masks}), landlock {landlock:?}"
    );
    Capabilities {
        bwrap,
        refused,
        masks,
        landlock,
        ..Capabilities::none()
    }
}

/// What `helper` says to one of its questions (`--probe…`).
fn says(helper: Option<&Path>, question: &str) -> Option<String> {
    let out = Command::new(helper?)
        .args(["sandbox-exec", question])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The first line of a probe that `known` makes something of. The helper can
/// say more than this TermOS knows: after an update, the server that still
/// runs asks the new binary. A server from before this reader takes only one
/// line, and would find no Landlock: `--probe` itself keeps to one, and what
/// is new gets an option of its own.
fn first_known<T>(said: &str, known: impl Fn(&str) -> Option<T>) -> Option<T> {
    said.lines().find_map(|l| known(l.trim()))
}

fn landlock_in(said: &str) -> Landlock {
    let known = |l: &str| match l {
        "landlock: full" => Some(Landlock::Full),
        "landlock: partial" => Some(Landlock::Partial),
        "landlock: none" => Some(Landlock::None),
        _ => None,
    };
    first_known(said, known).unwrap_or(Landlock::None)
}

/// Whether the sandbox limits system calls here ([`filter`]); else why not.
/// Only for telling the user: it is no condition for anything, so no
/// [`Capabilities`] has it.
pub fn limits_calls(helper: Option<&Path>) -> Result<(), String> {
    let said = says(helper, "--probe-calls").unwrap_or_default();
    let known = |l: &str| match l.strip_prefix("calls: ")? {
        "limited" => Some(Ok(())),
        open => {
            let why = open.strip_prefix("open (")?.strip_suffix(')')?;
            Some(Err(why.to_owned()))
        }
    };
    first_known(&said, known).unwrap_or_else(|| Err("the helper does not say".into()))
}

fn appcontainer_in(said: &str) -> bool {
    // `yes`, or `no` with the reason.
    let known = |l: &str| l.strip_prefix("appcontainer: ").map(|w| w == "yes");
    first_known(said, known).unwrap_or(false)
}

fn seatbelt_in(said: &str) -> Result<(), String> {
    // `yes`, or `no` with the reason in brackets.
    let known = |l: &str| match l.strip_prefix("seatbelt: ")? {
        "yes" => Some(Ok(())),
        no => {
            let why = no.strip_prefix("no (")?.strip_suffix(')')?;
            Some(Err(why.to_owned()))
        }
    };
    first_known(said, known).unwrap_or_else(|| Err("the helper does not say".into()))
}

/// Whether `bwrap` can make its namespaces here, and with `mask` also
/// whether it can put a file in front of something that is no regular one
/// (a device stands in for a socket); else what it says.
fn starts(bwrap: &Path, mask: bool) -> Result<(), String> {
    let mut args = vec!["--ro-bind", "/", "/", "--unshare-all"];
    args.extend(bwrap::NO_CAPABILITIES);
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

/// What network a command in the sandbox has.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Network {
    /// None: no TCP at all.
    #[default]
    None,
    /// One of its own, with only itself in it: its servers and clients find
    /// each other on 127.0.0.1, and nothing else is there, neither the
    /// internet nor the servers of this computer. Only bubblewrap can give
    /// it. On macOS it is the computer's own `localhost`, without the servers
    /// that listen there as the command starts; elsewhere it is as
    /// [`Network::None`].
    Local,
    /// As [`Network::Local`], with one way out: the helper listens at
    /// `listen` in there and hands the listeners out through the doorway `at`
    /// ([`crate::wall::Endpoint`]). Only bubblewrap can give it, and nothing
    /// starts without.
    Only {
        listen: Vec<SocketAddr>,
        at: PathBuf,
    },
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
    /// Made empty inside the sandbox (folders) or `/dev/null` (files); on
    /// macOS an error to look at, and in the AppContainer not granted with the
    /// toolchain it lies in.
    pub hidden: Vec<PathBuf>,
    /// Hide also the Unix sockets that other programs listen on when the
    /// command starts: they are reachable whatever its network is. (macOS
    /// refuses all but those that `writable` names.)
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

/// [`wrap`], with the sockets `keep` in reach, though in a hidden folder. An
/// error when one is not there.
pub fn wrap_keeping(
    spec: &Spec,
    keep: &[PathBuf],
    caps: &Capabilities,
    mode: SandboxMode,
    helper: Option<&Path>,
    argv: &[String],
) -> Result<Vec<String>, SandboxError> {
    let bind = |p: &PathBuf| around::Bind {
        from: p.clone(),
        to: p.clone(),
        write: true,
    };
    let binds: Vec<around::Bind> = keep.iter().map(bind).collect();
    build(spec, &binds, None, caps, mode, helper, argv)
}

/// [`wrap`], with `binds` in it. `cli`: `argv` is an agent CLI that makes
/// sandboxes of its own ([`around::wrap_cli`]).
///
/// This decides what the command may touch and which sandbox holds it. The
/// command line is made in that sandbox's own file.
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
    let there = caps.bwrap.is_some() || caps.appcontainer || caps.seatbelt;
    if mode == SandboxMode::Required && !there {
        return Err(SandboxError(if cfg!(windows) {
            "the profile requires the sandbox, and the AppContainer is not available here".into()
        } else if cfg!(target_os = "macos") {
            "the profile requires the sandbox, and Seatbelt is not available here".into()
        } else {
            "the profile requires the sandbox, and bubblewrap is not available here".into()
        }));
    }
    let limited = matches!(spec.network, Network::Only { .. });
    if limited && (caps.bwrap.is_none() || helper.is_none() || mode == SandboxMode::Off) {
        return Err(SandboxError(
            "only bubblewrap can limit the network to some addresses".into(),
        ));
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
        return Ok(appcontainer::helper_line(
            helper, spec, binds, &writable, &protected, argv,
        ));
    }
    let outside = repositories(spec, cli.is_some(), &protected);
    if spec.git_writable {
        writable.extend(outside.iter().cloned());
    }
    #[cfg(target_os = "linux")]
    let first = helper.is_some() && init::needed(cli.is_some(), caps.landlock);
    #[cfg(not(target_os = "linux"))]
    let first = false;
    let job = Job {
        spec,
        binds,
        cli,
        first,
        writable,
        protected,
        outside,
        helper,
        argv,
    };
    if caps.seatbelt {
        return seatbelt::command_line(&job);
    }
    let inner = helper_line(&job, caps.bwrap.is_some())?;
    match &caps.bwrap {
        Some(bwrap) => bwrap::command_line(bwrap, caps.masks, &job, inner),
        None => Ok(inner),
    }
}

/// What [`build`] hands to a sandbox.
struct Job<'a> {
    spec: &'a Spec,
    binds: &'a [around::Bind],
    cli: Option<around::Cli>,
    /// The helper is process 1, not bubblewrap (`init.rs` says when).
    first: bool,
    /// The workspace, and what else the command may change.
    writable: Vec<PathBuf>,
    /// What stays read-only in there ([`protected`]).
    protected: Vec<PathBuf>,
    /// The git folders that are elsewhere ([`repositories`]).
    outside: Vec<PathBuf>,
    /// The `termos` binary: it starts the command inside.
    helper: Option<&'a Path>,
    argv: &'a [String],
}

/// A worktree's git folders, in the main checkout: writable for a git
/// command that needs it, else only read (they may be under `/tmp`, which is
/// private inside). The `.git` file names them, so only real git folders, and
/// never what is hidden.
fn repositories(spec: &Spec, cli: bool, protected: &[PathBuf]) -> Vec<PathBuf> {
    let mut all = git_folders(&spec.workspace.join(".git"));
    if cli && !spec.cwd.starts_with(&spec.workspace) {
        // It only reads there.
        all.extend(git_folders(&spec.cwd.join(".git")));
    }
    all.into_iter()
        .filter(|p| p.join("HEAD").is_file())
        .filter(|p| {
            !spec
                .hidden
                .iter()
                .any(|h| p.starts_with(h) || h.starts_with(p))
        })
        .filter(|p| !protected.contains(p))
        .collect()
}

/// The command behind TermOS's helper, which adds Landlock; outside Linux the
/// command as it is. `boxed`: bubblewrap comes around it.
fn helper_line(job: &Job<'_>, boxed: bool) -> Result<Vec<String>, SandboxError> {
    let Job { spec, argv, .. } = *job;
    let helper = match job.helper {
        Some(helper) if cfg!(target_os = "linux") => helper,
        _ => return Ok(argv.to_vec()),
    };
    let mut v = vec![helper.display().to_string(), "sandbox-exec".into()];
    if let Network::Only { listen, at } = &spec.network {
        v.extend([WALL.into(), around::target(at).display().to_string()]);
        for a in listen {
            v.extend(["--listen".into(), a.to_string()]);
        }
    }
    if let Some(cli) = job.cli {
        v.push("--scopes-only".into());
        if cli.headless {
            v.push("--tell".into());
        }
        v.push("--".into());
        v.extend(argv.iter().cloned());
        return Ok(v);
    }
    for w in &job.writable {
        v.push("--write".into());
        v.push(w.display().to_string());
    }
    if boxed {
        // bubblewrap gives the command a /tmp of its own.
        v.extend(["--write".into(), "/tmp".into()]);
    } else {
        // The system's /tmp is shared: a private folder instead.
        let tmp = temporary(&std::env::temp_dir(), &job.spec.workspace);
        let tmp = tmp
            .or_else(|_| private_tmp())
            .map_err(|e| SandboxError(format!("no temporary folder: {e}")))?;
        v.extend(["--tmp".into(), tmp.display().to_string()]);
    }
    // Landlock knows no difference between this computer and the rest: a
    // network of its own is bubblewrap's to give.
    let alone = matches!(spec.network, Network::Local | Network::Only { .. }) && boxed;
    if spec.network == Network::Full || alone {
        v.push("--net".into());
    }
    if spec.keep_env {
        v.push("--keep-env".into());
    }
    v.push("--".into());
    v.extend(argv.iter().cloned());
    Ok(v)
}

/// The helper's options for a [`Network::Only`]: hand the listeners out, or
/// only see whether that would work.
const WALL: &str = "--wall";
const TRY_WALL: &str = "--wall-try";

/// Makes `line`, the command line of a sandbox, one for a trial start: all of
/// it is as it will be, but the wall's one handover stays for later.
pub fn as_trial(line: &mut [String]) {
    let helper = line.iter().position(|w| w == "sandbox-exec");
    if let Some(w) = helper.and_then(|h| line.get_mut(h + 1))
        && w == WALL
    {
        *w = TRY_WALL.into();
    }
}

/// The folder in `all` for the temporary files of commands in `workspace`,
/// where they cannot have a `/tmp` of their own (macOS, and Landlock alone). It
/// is the same one each time: a new one for each command would stay behind, and
/// clang keeps what it has made of macOS's headers there, seconds for each
/// command else. The system takes away what nobody used for some days.
fn temporary(all: &Path, workspace: &Path) -> std::io::Result<PathBuf> {
    use sha2::Digest as _;
    let at = canonical(workspace);
    let digest = sha2::Sha256::digest(at.as_os_str().as_encoded_bytes());
    let name: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let dir = canonical(all).join(format!("termos-sandbox-{name}"));
    // An error where somebody else made it, or put a link there.
    termos_core::paths::ensure_private_dir(&dir)?;
    Ok(dir)
}

/// A fresh folder, readable only by us, for what must not find anything of
/// another one.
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
    let mut out = sign_ins(home);
    out.extend(runtime_dir());
    out.push(paths.runtime_dir.clone());
    out.extend(private_folders(paths, record_dir));
    out.push(crate::secrets::file_path(&paths.data_dir));
    out.extend(container_sockets_here());
    out
}

/// What holds sign-ins and keys: in the home folder, and where the programs'
/// own variables put it.
pub fn sign_ins(home: Option<&Path>) -> Vec<PathBuf> {
    let of_home = |h: &Path| {
        crate::policy::sensitive_in_home()
            .map(|s| h.join(s))
            .collect()
    };
    let mut out: Vec<PathBuf> = home.map(of_home).unwrap_or_default();
    // Whoever starts TermOS with another home folder has keys in their own.
    let own = termos_core::paths::users_home().filter(|h| Some(h.as_path()) != home);
    out.extend(own.as_deref().map(of_home).unwrap_or_default());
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
        ("XDG_CONFIG_HOME", "colima"),
        ("GLAB_CONFIG_DIR", ""),
        ("COLIMA_HOME", ""),
        ("LIMA_HOME", ""),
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
    out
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

pub(crate) fn runtime_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty());
    dir.map(PathBuf::from)
}

/// How often a command is started in all, where [`did_not_start`] says so.
pub const STARTS: usize = 5;

/// Whether this is all that bubblewrap says when a socket that it was to hide
/// has gone, with its folder, since it was listed ([`listening_sockets`]).
/// Then nothing has run, and a new command line knows better. (A command that
/// prints just this runs again, and that is its own doing.)
pub fn did_not_start(output: &str) -> bool {
    output.starts_with("bwrap: Can't ") && output.trim_end().lines().count() == 1
}

/// The most sockets that are hidden: each is one mount more, and bubblewrap
/// takes 9000 arguments. With more there is no sandbox: a program in another one
/// could listen on so many that others stay in sight.
const MOST_SOCKETS: usize = 2000;

/// How it is said that there are more.
pub const TOO_MANY_SOCKETS: &str = "more sockets are open on this computer than it can hide";

/// The Unix sockets that programs on this computer listen on and the user
/// may write to, so connect to; but for those a program with `network` may
/// ask for names ([`answers_names`]). For a wall's doorway the folder of all of
/// them: each is there for a moment only, and bubblewrap does not start when
/// what it is to hide has gone.
pub fn listening_sockets(network: &Network) -> Vec<PathBuf> {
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
        // Root has not its rights in there: another user's private folder is
        // closed to it, and nothing can be put over what is in one.
        let closed =
            |d: &Path| std::fs::metadata(d).is_ok_and(|m| m.uid() != me && m.mode() & 0o011 == 0);
        all.retain(|p| !p.ancestors().skip(1).any(closed));
        all.retain(|p| !answers_names(p, network));
        let mut all: Vec<PathBuf> = all.into_iter().map(or_all_doorways).collect();
        all.sort();
        all.dedup();
        all
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = network;
        Vec::new()
    }
}

/// The folder of the doorways where `socket` is one of them
/// (`…/claude-box/RUN/wall`, of a window `…/claude-box/RUN/N/wall`), else
/// itself.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn or_all_doorways(socket: PathBuf) -> PathBuf {
    let is = socket.ends_with(crate::wall::DOORWAY);
    let mut above = socket.ancestors().skip(2).take(2);
    match above.find(|d| is && d.ends_with(COPIES)) {
        Some(all) => all.to_owned(),
        None => socket,
    }
}

/// Whether a system service that tells names listens at `socket`. Without
/// those that know the users, a user of a company's directory (SSSD) has no
/// name and no home folder. Those that look up hosts are only for a program
/// with the network: without it, a question for a name can carry data out.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn answers_names(socket: &Path, network: &Network) -> bool {
    let users = ["/var/lib/sss/pipes", "/run/systemd/userdb"];
    let hosts = ["/run/nscd", "/var/run/nscd", "/run/systemd/resolve"];
    let at = |all: &[&str]| all.iter().any(|d| socket.starts_with(d));
    at(&users) || *network == Network::Full && at(&hosts)
}

/// The paths of the listening sockets in the text of `/proc/net/unix`: `Num:
/// RefCount Protocol Flags Type St Inode Path`. Not those without a file
/// (`@name`), which a network namespace hides.
pub fn parse_listening(text: &str) -> Vec<PathBuf> {
    /// `__SO_ACCEPTCON`
    const LISTENS: u32 = 0x1_0000;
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
/// Claude Codes work with, as there can be keys in them, and the doorways of
/// their networks.
pub fn state_copies(paths: &termos_core::paths::Paths) -> PathBuf {
    paths.runtime_dir.join(COPIES)
}

const COPIES: &str = "claude-box";

/// Where the user's answers about addresses are kept (D-171).
pub fn answers_about_hosts(paths: &termos_core::paths::Paths) -> PathBuf {
    paths.state_dir.join("reach")
}

/// Where TermOS knows what changed in an account's settings while an agent was
/// at work (D-168).
pub fn changed_settings(paths: &termos_core::paths::Paths) -> PathBuf {
    paths.state_dir.join("claude-left")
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
        // Goals, prompts and answers of every project's plans.
        paths.state_dir.join("plans"),
        // Comments and logs of other projects' pull requests, and who is
        // signed in where.
        paths.state_dir.join("follows"),
        // The keys of the page for browsers, and where its notices go
        // (D-184).
        paths.state_dir.join("web"),
        // What plugins keep, their keys too.
        paths.state_dir.join("plugins"),
        crate::mcp::tokens::folder(&paths.state_dir),
        state_copies(paths),
        // Who can write there says where it goes on the network, and which
        // changes to its settings count.
        answers_about_hosts(paths),
        changed_settings(paths),
        crate::secrets::file_path(&paths.data_dir),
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
/// restricts itself with Landlock, drops secret-looking variables, limits its
/// system calls and runs the program in its place. Returns the exit code to
/// use: on failure, or as the sandbox's process 1 (`init.rs`) when the program
/// is over (`--probe` returns 0 after printing what is enforced;
/// `--probe-calls` the same for the system calls).
///
/// `--scopes-only` is for a program that makes sandboxes of its own
/// ([`around`]): of Landlock only the scopes, the calls such a program needs,
/// and the environment as it is.
/// `--tell`: say so on stderr just before it begins.
///
/// `--wall PATH --listen ADDRESS…` comes first of all: it hands listeners out
/// ([`Network::Only`]), and any failure ends the helper.
pub fn helper_main(args: &[String]) -> i32 {
    let mut writable = Vec::new();
    let mut readable = Vec::new();
    let mut hidden = Vec::new();
    let mut protect: Vec<(PathBuf, bool)> = Vec::new();
    let mut net = false;
    let mut probe = false;
    let mut keep_env = false;
    let (mut scopes_only, mut tell) = (false, false);
    let mut tmp: Option<PathBuf> = None;
    let (mut wall, mut listen) = (None, Vec::new());
    let mut rest: &[String] = &[];
    // Only what `--probe` starts asks this.
    #[cfg(target_os = "macos")]
    if args.first().is_some_and(|a| a == seatbelt::TRIES) {
        return seatbelt::inside(&args[1..]);
    }
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--probe" => probe = true,
            // Not a second line of `--probe`: see `first_known`.
            "--probe-calls" => {
                match filter::limit(filter::Form::Command) {
                    Ok(()) => println!("calls: limited"),
                    Err(why) => println!("calls: open ({why})"),
                }
                return 0;
            }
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
            // Windows only: elsewhere bubblewrap puts something over them.
            "--hide" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    hidden.push(PathBuf::from(p));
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
            WALL | TRY_WALL => {
                let give = args[i] == WALL;
                i += 1;
                wall = Some((args.get(i).map(PathBuf::from), give));
            }
            "--listen" => {
                i += 1;
                listen.push(args.get(i).and_then(|a| a.parse::<SocketAddr>().ok()));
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
    // Before Landlock and the filter, which could forbid it, and before the
    // program, which must not reach the doorway.
    if let Some((at, give)) = wall
        && let Err(e) = hand_out(at, listen, give)
    {
        eprintln!("termos sandbox-exec: the way out through TermOS cannot be made: {e}");
        return 126;
    }
    #[cfg(windows)]
    {
        // Windows has no /tmp to replace: the container has its own.
        let _ = (tmp, scopes_only, tell);
        let readable = (&readable[..], &hidden[..]);
        windows_main(probe, &writable, readable, &protect, net, keep_env, rest)
    }
    #[cfg(not(windows))]
    {
        // Everything not hidden is readable outside Windows.
        let _ = (readable, hidden, protect);
        if scopes_only && !probe {
            return scoped_main(tell, rest);
        }
        unix_main(probe, &writable, net, keep_env, tmp.as_deref(), rest)
    }
}

/// The helper's part of a [`Network::Only`].
fn hand_out(
    at: Option<PathBuf>,
    listen: Vec<Option<SocketAddr>>,
    give: bool,
) -> std::io::Result<()> {
    let listen: Option<Vec<SocketAddr>> = listen.into_iter().collect();
    let (Some(at), Some(listen)) = (at, listen.filter(|l| !l.is_empty())) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    #[cfg(target_os = "linux")]
    {
        use termos_core::local::handover;
        let how = if give {
            handover::give
        } else {
            handover::knock
        };
        how(&at, &listen)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (at, listen, give);
        Err(std::io::ErrorKind::Unsupported.into())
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
    #[cfg(target_os = "macos")]
    if probe {
        match seatbelt::probe() {
            Ok(()) => println!("seatbelt: yes"),
            Err(why) => println!("seatbelt: no ({why})"),
        }
        return 0;
    }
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
    limit_calls(filter::Form::Command);
    exec(rest, &drop, tmp)
}

/// The last thing before the program starts: the helper needs some of these
/// calls itself. Where the kernel has no such filter, the program runs all the
/// same, as before there was one: the files and the network are Landlock's and
/// bubblewrap's, and a notice for each command would tell nobody anything.
/// `termos sandbox status` says it.
#[cfg(not(windows))]
fn limit_calls(form: filter::Form) {
    let _ = filter::limit(form);
}

/// The helper in the sandbox around an agent CLI ([`around`]).
#[cfg(not(windows))]
fn scoped_main(tell: bool, rest: &[String]) -> i32 {
    if let Err(e) = landlock::scopes() {
        eprintln!("termos sandbox-exec: Landlock failed: {e}");
        return 126;
    }
    limit_calls(filter::Form::Cli);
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
    (readable, hidden): (&[PathBuf], &[PathBuf]),
    protect: &[(PathBuf, bool)],
    net: bool,
    keep_env: bool,
    argv: &[String],
) -> i32 {
    use appcontainer::{Access, Container, Grant, Place, Run};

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
        .map(|home| appcontainer::toolchain_folders(&path, home, hidden))
        .unwrap_or_default();
    // The program itself, when named by its path (only the file).
    let program = Path::new(&argv[0]);
    let own = (program.is_absolute() && program.is_file()).then(|| program.to_path_buf());
    let hidden = appcontainer::Hidden::new(hidden);
    for p in readable.iter().chain(&toolchains).chain(&own) {
        appcontainer::read_around(p, &hidden, &mut wanted);
    }
    let ran = Container::make(Place::agents(&state)).and_then(|c| {
        let mut all = appcontainer::given_too_much(&c.granted(), &hidden);
        all.append(&mut wanted);
        c.grant(&all, false, &|_| {})?;
        let env = c.variables(&|k| keep_env || !is_secret_env(k));
        c.run(&Run {
            argv,
            folder: &std::env::current_dir()?,
            unprotect: &unprotect,
            net,
            env: &env,
            begins: &|| {},
        })
    });
    match ran {
        // Exit codes are 32-bit on Windows; the helper passes them on.
        Ok(code) => code as i32,
        Err(e) => {
            eprintln!("termos sandbox-exec: cannot run {}: {e}", argv[0]);
            126
        }
    }
}

/// `termos sandbox reset` (Windows): takes back every folder TermOS gave
/// its AppContainers and deletes them (D-108, D-170). Returns how many
/// grants were taken back. `plugins`: the folder with the plugins' own.
#[cfg(windows)]
pub fn reset(state_dir: &Path, plugins: &Path) -> std::io::Result<usize> {
    let agents = appcontainer::Place::agents(state_dir);
    // Both, whatever comes of the first.
    let agents = appcontainer::take_back(&agents, &|| false);
    let plugins = from_plugins(plugins, &|_, _| false);
    Ok(agents? + plugins?)
}

/// The same for the containers of plugins that are not needed any more: not
/// where `still` says so of the name, nor what a plugin of another server runs
/// with.
#[cfg(windows)]
pub fn take_back_from_plugins(
    plugins: &Path,
    still: &dyn Fn(&str) -> bool,
) -> std::io::Result<usize> {
    from_plugins(plugins, &|name, place| {
        still(name) || appcontainer::is_in_use(place)
    })
}

/// `still` is asked while nobody else can grant anything.
#[cfg(windows)]
fn from_plugins(
    plugins: &Path,
    still: &dyn Fn(&str, &appcontainer::Place) -> bool,
) -> std::io::Result<usize> {
    let (mut all, mut failed) = (0, None);
    for data in appcontainer::plugins_with_grants(plugins) {
        let name = data.file_name().unwrap_or_default().to_string_lossy();
        let Some(place) = appcontainer::Place::plugin(&data) else {
            continue;
        };
        match appcontainer::take_back(&place, &|| still(&name, &place)) {
            Ok(n) => all += n,
            Err(e) => failed = Some(e),
        }
    }
    failed.map_or(Ok(all), Err)
}

#[cfg(not(windows))]
fn command(argv: &[String], drop_env: &[String], tmp: Option<&Path>) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    for k in drop_env {
        cmd.env_remove(k);
    }
    match tmp {
        Some(t) if cfg!(target_os = "macos") => {
            cmd.envs(seatbelt::variables(t));
        }
        Some(t) => {
            cmd.env("TMPDIR", t);
        }
        None => {}
    }
    cmd
}

#[cfg(unix)]
fn exec(argv: &[String], drop_env: &[String], tmp: Option<&Path>) -> i32 {
    use std::os::unix::process::CommandExt as _;
    let mut cmd = command(argv, drop_env, tmp);
    #[cfg(target_os = "linux")]
    if std::process::id() == 1 {
        return init::run(cmd).unwrap_or_else(|e| cannot_run(&argv[0], &e));
    }
    cannot_run(&argv[0], &cmd.exec())
}

/// Says so; the exit code is the one a shell has for it.
#[cfg(unix)]
fn cannot_run(program: &str, err: &std::io::Error) -> i32 {
    eprintln!("{}{}: {err}", around::CANNOT_RUN, program);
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

    /// Who has half a sandbox reads how to have a whole one, and nobody else.
    #[test]
    fn what_is_missing_comes_with_advice() {
        let half = Capabilities {
            landlock: Landlock::Full,
            ..Capabilities::none()
        };
        let on_linux = cfg!(target_os = "linux");
        assert_eq!(half.advice().is_some(), on_linux);
        assert_eq!(Capabilities::none().advice().is_some(), on_linux);
        let refused = Capabilities {
            refused: Some("no".into()),
            ..half.clone()
        };
        assert_eq!(refused.advice(), None);
        let whole = Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            ..half
        };
        assert_eq!(whole.advice(), None);
    }

    pub(super) fn spec(dir: &Path) -> Spec {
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

    /// Also where TermOS was started with another home folder, or none.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_users_own_keys_are_hidden_whatever_the_variable_says() {
        let Some(own) = termos_core::paths::users_home() else {
            return;
        };
        for home in [None, Some(Path::new("/elsewhere")), Some(own.as_path())] {
            let all = sign_ins(home);
            let ssh = all.iter().filter(|p| **p == own.join(".ssh"));
            assert_eq!(ssh.count(), 1, "{home:?}");
        }
        assert!(sign_ins(Some(Path::new("/elsewhere"))).contains(&"/elsewhere/.ssh".into()));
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
            "/s/web/default.keys.json",
            "/s/mcp/a",
            "/s/plugins/clock/key",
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

    /// A checkout `ws`, and `wt`, a worktree of `main`, in `d`. The worktree's
    /// own git folder.
    pub(super) fn checkouts(d: &Path) -> PathBuf {
        for p in ["ws/.git", "main/.git/worktrees/wt", "wt", "cache", "link"] {
            std::fs::create_dir_all(d.join(p)).expect("dir");
        }
        let own = d.join("main/.git/worktrees/wt");
        std::fs::write(d.join("wt/.git"), format!("gitdir: {}\n", own.display())).expect("file");
        std::fs::write(own.join("commondir"), "../..\n").expect("file");
        for g in [&own, &d.join("main/.git")] {
            std::fs::write(g.join("HEAD"), "ref: refs/heads/x\n").expect("file");
        }
        own
    }

    #[test]
    fn a_repositorys_git_folder_stays_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let d = canonical(dir.path());
        let own = checkouts(&d);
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
            ..Capabilities::none()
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
            ..Capabilities::none()
        };
        assert_eq!(ll.confinement(SandboxMode::Auto), Confinement::Partial);
    }

    /// A newer helper than this TermOS: it runs with the server of before the
    /// update.
    #[test]
    fn a_probe_may_say_more_than_is_known() {
        for (said, landlock) in [
            ("landlock: full\n", Landlock::Full),
            ("landlock: partial", Landlock::Partial),
            ("landlock: none\nlandlock: full\n", Landlock::None),
            ("landlock: full\nsyscalls: strict\n", Landlock::Full),
            ("news: 1\r\nlandlock: full\r\n", Landlock::Full),
            ("landlock: fuller\n", Landlock::None),
            ("", Landlock::None),
        ] {
            assert_eq!(landlock_in(said), landlock, "{said:?}");
        }
        for (said, there) in [
            ("appcontainer: yes\r\n", true),
            ("appcontainer: yes\nplugins: yes\n", true),
            ("news: 1\nappcontainer: yes\n", true),
            ("appcontainer: no (access denied)\n", false),
            ("landlock: full\n", false),
            ("", false),
        ] {
            assert_eq!(appcontainer_in(said), there, "{said:?}");
        }
        for (said, tried) in [
            ("seatbelt: yes\n", Ok(())),
            ("news: 1\nseatbelt: yes\nplugins: yes\n", Ok(())),
            ("seatbelt: no (a (b))\n", Err("a (b)")),
            ("seatbelt: perhaps\n", Err("the helper does not say")),
            ("landlock: full\n", Err("the helper does not say")),
            ("", Err("the helper does not say")),
        ] {
            assert_eq!(seatbelt_in(said), tried.map_err(str::to_owned), "{said:?}");
        }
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
    pub(super) fn bubblewrap() -> Capabilities {
        Capabilities {
            bwrap: Some("/usr/bin/bwrap".into()),
            refused: None,
            masks: true,
            landlock: Landlock::Full,
            ..Capabilities::none()
        }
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

        // With a way out it is no less than that, or nothing.
        let only = Network::Only {
            listen: vec!["127.0.0.1:61080".parse().expect("an address")],
            at: canonical(dir.path()).join("wall"),
        };
        std::fs::write(dir.path().join("wall"), "").expect("write");
        let s = Spec {
            network: only,
            ..spec(dir.path())
        };
        let argv = |caps: &Capabilities, mode, helper| wrap(&s, caps, mode, helper, &["x".into()]);
        let at = canonical(dir.path()).join("wall").display().to_string();
        let mut made = argv(&bubblewrap(), SandboxMode::Auto, Some(&*helper)).expect("wrapped");
        let text = made.join(" ");
        assert!(!text.contains("--share-net"), "{text}");
        assert!(text.contains(&format!("--bind {at} {at}")), "{text}");
        let wall = format!("sandbox-exec --wall {at} --listen 127.0.0.1:61080 --write ");
        assert!(text.contains(&wall), "{text}");
        assert!(text.contains(" --net "), "{text}");
        as_trial(&mut made);
        assert!(made.join(" ").contains("sandbox-exec --wall-try "));
        for (caps, mode, helper) in [
            (&none, SandboxMode::Auto, Some(&*helper)),
            (&bubblewrap(), SandboxMode::Off, Some(&*helper)),
            (&bubblewrap(), SandboxMode::Auto, None),
            (&Capabilities::none(), SandboxMode::Auto, Some(&*helper)),
        ] {
            assert!(argv(caps, mode, helper).is_err(), "{mode:?}");
        }
    }

    /// What the program would do without it goes somewhere else.
    #[test]
    fn a_helper_without_its_doorway_starts_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let made = dir.path().join("made");
        let door = dir.path().join("wall").display().to_string();
        let run = |options: &[&str]| {
            let made = made.display().to_string();
            let mut args: Vec<String> = options.iter().map(|o| (*o).to_owned()).collect();
            args.extend(["--".into(), "touch".into(), made]);
            helper_main(&args)
        };
        for options in [
            &["--wall", &door, "--listen", "127.0.0.1:0"][..],
            &["--wall", &door],
            &["--wall", &door, "--listen", "here"],
            &["--wall"],
            &["--wall-try", &door, "--listen", "127.0.0.1:0"],
        ] {
            assert_ne!(run(options), 0, "{options:?}");
        }
        assert!(!made.exists());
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

    /// It has gone by the time that bubblewrap comes to it.
    #[test]
    fn a_doorway_is_hidden_with_its_folder() {
        for (socket, hidden) in [
            (
                "/run/user/1/termos/claude-box/7-x/wall",
                "/run/user/1/termos/claude-box",
            ),
            (
                "/run/user/1/termos/claude-box/wall",
                "/run/user/1/termos/claude-box/wall",
            ),
            (
                "/run/user/1/termos/claude-box/7-a/0/wall",
                "/run/user/1/termos/claude-box",
            ),
            ("/home/me/x/y/wall", "/home/me/x/y/wall"),
            ("/run/user/1/bus", "/run/user/1/bus"),
        ] {
            assert_eq!(or_all_doorways(socket.into()), Path::new(hidden));
        }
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

    /// The helper can be another TermOS than this one: after an update the
    /// server that still runs asks the new one.
    #[cfg(unix)]
    #[test]
    fn the_probe_for_calls_has_its_own_option() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Each says one thing, and only when asked with this option.
        let helper = |name: &str, says: &str| {
            let file = dir.path().join(name);
            let script = "printf '#!/bin/sh\\n[ \"$*\" = \"sandbox-exec --probe-calls\" ] || exit 3\\n%s\\n' \"$2\" > \"$1\"; chmod 755 \"$1\"";
            let made = Command::new("/bin/sh")
                .args(["-c", script, "sh"])
                .arg(&file)
                .arg(says)
                .status();
            assert!(made.expect("sh").success());
            limits_calls(Some(&file))
        };
        assert_eq!(helper("yes", "echo 'calls: limited'"), Ok(()));
        assert_eq!(
            helper("no", "echo 'calls: open (this kernel has none (yet))'"),
            Err("this kernel has none (yet)".into())
        );
        assert_eq!(
            helper("newer", "echo 'more: x'; echo 'calls: limited'"),
            Ok(())
        );
        let silent = Err("the helper does not say".to_owned());
        let old = "echo 'termos sandbox-exec: unknown option --probe-calls' >&2; exit 2";
        assert_eq!(helper("old", old), silent);
        assert_eq!(limits_calls(None), silent);
    }
}
