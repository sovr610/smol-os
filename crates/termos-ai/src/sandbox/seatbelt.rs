// SPDX-License-Identifier: GPL-3.0-or-later
//! Seatbelt, macOS's sandbox, by way of `/usr/bin/sandbox-exec` (D-169).
//!
//! Everything is refused that a rule does not name ([`rules`]). The command
//! reads what the user reads, but for what is hidden; it writes in its folders
//! and in a temporary one of its own ([`temporary`]); and it has no network,
//! no other program's variables, and nobody outside who would start something
//! for it (Launch Services, the keychain, sockets).
//!
//! Apple documents none of this. The rules were tried on macOS 15, 26 and 27
//! (`.github/scripts/trial-hardening`), and [`probe`] looks at each start
//! whether they still hold.
//!
//! What differs from Linux:
//!
//! - **Paths, not mounts.** A hidden file gives an error instead of being
//!   empty, and nothing can be put in the place of something else.
//! - **No network of one's own:** [`Network::Local`] is the Mac's `localhost`.
//!   The servers that listen there as a command starts are closed to it, but
//!   not those that come later.
//! - **One sandbox at a time:** another does not start inside.
//! - **Nothing ends with it:** what a command leaves running goes on, inside.

use std::ffi::OsString;
use std::io::{Error, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{Job, Network, SandboxError, around};
use crate::policy::canonical;

/// Never from the `PATH`, where an agent could have put another.
pub(super) const PROGRAM: &str = "/usr/bin/sandbox-exec";

/// Comes with each refusal in the system's log.
const TAG: &str = "termos";

/// What programs read about the system: from the rules of Codex and of
/// Anthropic's sandbox-runtime. The last three are for Swift, which asks for
/// them before anything else.
const SYSCTLS: &[&str] = &[
    "hw.activecpu",
    "hw.busfrequency_compat",
    "hw.byteorder",
    "hw.cacheconfig",
    "hw.cachelinesize_compat",
    "hw.cpufamily",
    "hw.cpufrequency",
    "hw.cpufrequency_compat",
    "hw.cputype",
    "hw.l1dcachesize_compat",
    "hw.l1icachesize_compat",
    "hw.l2cachesize_compat",
    "hw.l3cachesize_compat",
    "hw.logicalcpu",
    "hw.logicalcpu_max",
    "hw.machine",
    "hw.memsize",
    "hw.model",
    "hw.ncpu",
    "hw.nperflevels",
    "hw.packages",
    "hw.pagesize",
    "hw.pagesize_compat",
    "hw.physicalcpu",
    "hw.physicalcpu_max",
    "hw.tbfrequency_compat",
    "hw.vectorunit",
    "kern.argmax",
    "kern.hostname",
    "kern.maxfilesperproc",
    "kern.maxproc",
    "kern.ngroups",
    "kern.osproductversion",
    "kern.osrelease",
    "kern.ostype",
    "kern.osvariant_status",
    "kern.osversion",
    "kern.secure_kernel",
    "kern.sysv.semmns",
    "kern.usrstack64",
    "kern.version",
    "machdep.cpu.brand_string",
    "sysctl.proc_cputype",
    "vm.loadavg",
    "security.mac.lockdown_mode_state",
    "kern.bootargs",
    "kern.iossupportversion",
];

/// The last two are how the program `sysctl` learns to print a value.
const SYSCTL_PREFIXES: &[&str] = &[
    "hw.optional.arm",
    "hw.perflevel",
    "kern.proc.pgrp.",
    "kern.proc.pid.",
    "net.routetable.",
    "sysctl.oidfmt.",
    "sysctl.name.",
];

/// Services of the system that answer: names of users, settings.
///
/// `FSEvents` tells of files that change, by name, also in hidden folders.
/// Without it Node.js can watch no folder at all, and development servers and
/// test runners end at once.
///
/// Not `com.apple.PowerManagement.control`, nor `iokit-open` for
/// `RootDomainUserClient`, which others allow: with these a command keeps the Mac
/// awake or sends it to sleep.
///
/// Not `com.apple.system.opendirectoryd.membership` and
/// `com.apple.bsd.dirhelper`: with them programs learn of the user's own
/// folder for temporary files. `mktemp` takes that one before `$TMPDIR`, and
/// may not write there. Without them it takes ours, and so does the rest.
const MACH: &[&str] = &[
    "com.apple.system.opendirectoryd.libinfo",
    "com.apple.cfprefsd.daemon",
    "com.apple.cfprefsd.agent",
    "com.apple.FSEvents",
];

/// The network's settings.
const MACH_LOCAL: &[&str] = &[
    "com.apple.SystemConfiguration.DNSConfiguration",
    "com.apple.SystemConfiguration.configd",
];

/// Only with all of the network: these look at certificates, and fetch what a
/// certificate names, so with them a command without the network could have
/// something sent. Not `com.apple.SecurityServer`, which has the keychain too.
const MACH_NETWORK: &[&str] = &[
    "com.apple.networkd",
    "com.apple.ocspd",
    "com.apple.trustd.agent",
];

/// `_IOW('t', 114, char)`: types into the terminal.
const TIOCSTI: u32 = 0x8001_7472;

/// What a command may do. The paths are real ones, as the kernel compares
/// those: `/private/var`, not `/var`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Wanted {
    writable: Vec<PathBuf>,
    hidden: Vec<PathBuf>,
    /// Read all the same, though in something hidden.
    shown: Vec<PathBuf>,
    /// Not written all the same, though in something writable.
    kept: Vec<PathBuf>,
    /// The same, and whatever is writable below: `.git`.
    protected: Vec<PathBuf>,
    /// Unix sockets that it may connect to.
    sockets: Vec<PathBuf>,
    network: Network,
    /// Ports of others' servers, for [`Network::Local`].
    closed: Vec<u16>,
}

/// The rules as `sandbox-exec` takes them.
#[derive(Debug)]
struct Rules {
    lines: Vec<String>,
    /// Paths by name (`-D`): written into a rule, one of more than 1,025
    /// bytes makes all of them invalid.
    params: Vec<(String, String)>,
}

/// A string in the rules' language.
fn text(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn all(filter: &str, names: &[&str]) -> String {
    let each: Vec<String> = names
        .iter()
        .map(|n| format!("({filter} {})", text(n)))
        .collect();
    each.join(" ")
}

impl Rules {
    fn new() -> Self {
        Self {
            lines: vec!["(version 1)".into()],
            params: Vec::new(),
        }
    }

    fn allow(&mut self, what: &str) {
        self.lines.push(format!("(allow {what})"));
    }

    fn deny(&mut self, what: &str) {
        self.lines
            .push(format!("(deny {what} (with message {}))", text(TAG)));
    }

    /// The parameter for `path`; the same path gets the same one.
    fn path(&mut self, kind: &str, path: &Path) -> String {
        let path = path.display().to_string();
        let known = self.params.iter().find(|(_, p)| *p == path);
        let name = if let Some((name, _)) = known {
            name.clone()
        } else {
            let name = format!("{kind}_{}", self.params.len());
            self.params.push((name.clone(), path));
            name
        };
        format!("(param {})", text(&name))
    }

    /// `sandbox-exec` with these, up to the command.
    fn arguments(self, program: &Path) -> Vec<String> {
        let mut v = vec![
            program.display().to_string(),
            "-p".into(),
            self.lines.join("\n"),
        ];
        v.extend(self.params.into_iter().map(|(k, p)| format!("-D{k}={p}")));
        v.push("--".into());
        v
    }
}

/// The rules for a command. The later one wins, so what must hold comes last.
fn rules(w: &Wanted) -> Rules {
    let mut r = Rules::new();
    r.deny("default");
    programs(&mut r);
    files(&mut r, w);
    network(&mut r, w);
    held(&mut r, w);
    r
}

fn programs(r: &mut Rules) {
    r.allow("process-exec");
    r.allow("process-fork");
    r.allow("signal (target same-sandbox)");
    r.allow(&format!(
        "sysctl-read {} {}",
        all("sysctl-name", SYSCTLS),
        all("sysctl-name-prefix", SYSCTL_PREFIXES)
    ));
    // Java asks for the processor this way; nothing is written.
    r.allow("sysctl-write (sysctl-name \"kern.grade_cputype\")");
    r.allow(&format!("mach-lookup {}", all("global-name", MACH)));
    r.allow("ipc-posix-shm-read* (ipc-posix-name-prefix \"apple.cfprefs.\")");
    r.allow("user-preference-read");
    // Python's locks between processes.
    r.allow("ipc-posix-sem");
    // OpenMP.
    r.allow(
        "ipc-posix-shm-read-data ipc-posix-shm-write-create ipc-posix-shm-write-unlink \
         (ipc-posix-name-regex #\"^/__KMP_REGISTERED_LIB_[0-9]+$\")",
    );
}

fn files(r: &mut Rules, w: &Wanted) {
    r.allow("file-read*");
    r.allow("file-write-data (require-all (path \"/dev/null\") (vnode-type CHARACTER-DEVICE))");
    r.allow("file-write-data (literal \"/dev/zero\")");
    r.allow("file-read* file-write-data file-ioctl (literal \"/dev/dtracehelper\")");
    r.allow("pseudo-tty");
    r.allow("file-read* file-write* file-ioctl (literal \"/dev/ptmx\")");
    r.allow("file-read* file-write-data file-ioctl (literal \"/dev/tty\")");
    // Whoever opens another pane's terminal gets what is typed there. The
    // command's own is open already, and `/dev/tty` leads to it. One that the
    // command made itself has the extension; others only answer what kind of
    // terminal they are.
    r.deny(
        "file-read-data (require-all (regex #\"^/dev/ttys[0-9]+\") \
         (require-not (extension \"com.apple.sandbox.pty\")))",
    );
    r.allow(
        "file-read* file-write* (require-all (regex #\"^/dev/ttys[0-9]+\") \
         (extension \"com.apple.sandbox.pty\"))",
    );
    r.allow("file-ioctl (regex #\"^/dev/ttys[0-9]+\")");
    for p in &w.writable {
        let p = r.path("WRITE", p);
        r.allow(&format!("file-write* (subpath {p})"));
    }
}

fn network(r: &mut Rules, w: &Wanted) {
    match w.network {
        // The second is bubblewrap's alone.
        Network::None | Network::Only { .. } => {}
        Network::Local => {
            r.allow("network-bind (local ip \"localhost:*\")");
            r.allow("network-inbound (local ip \"localhost:*\")");
            r.allow("network-outbound (remote ip \"localhost:*\")");
            // Some start programs for whoever comes from this Mac: a
            // database, a notebook, a virtual machine with the user's files.
            //
            // Without the message that `deny` gives: with the same one as the
            // refusal of all else, macOS 15 and 26 pass over these (tried on
            // GitHub's machines; 27 does not).
            for port in &w.closed {
                r.lines.push(format!(
                    "(deny network-outbound (remote ip \"localhost:{port}\"))"
                ));
            }
        }
        Network::Full => {
            r.allow("network-outbound");
            r.allow("network-inbound");
            r.allow("network-bind");
            // Every Unix socket would be open with it: the ssh-agent's,
            // Docker's, tmux's, TermOS's own.
            r.deny("network-outbound (remote unix-socket)");
            // This one tells the addresses of names.
            r.allow(
                "network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\"))",
            );
        }
    }
    if matches!(w.network, Network::Local | Network::Full) {
        r.allow("system-socket (require-all (socket-domain AF_SYSTEM) (socket-protocol 2))");
        r.allow(&format!("mach-lookup {}", all("global-name", MACH_LOCAL)));
    }
    if w.network == Network::Full {
        r.allow(&format!("mach-lookup {}", all("global-name", MACH_NETWORK)));
    }
    if !w.sockets.is_empty() {
        r.allow("system-socket (socket-domain AF_UNIX)");
    }
    for p in &w.sockets {
        let p = r.path("SOCKET", p);
        r.allow(&format!(
            "network-outbound (remote unix-socket (subpath {p}))"
        ));
    }
}

/// What a path is to be, in the order that counts for the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Hidden,
    Writable,
    Shown,
    Kept,
}

/// What holds whatever was allowed before.
fn held(r: &mut Rules, w: &Wanted) {
    // `default` has not these in it. A program's variables, which can have
    // keys, are read this way. All, and then its own again: `(target others)`
    // leaves out the programs of the same process group.
    r.deny("process-info*");
    r.allow("process-info* (target same-sandbox)");
    r.deny("mach-lookup (xpc-service-name-prefix \"\")");

    let of = |all: &[PathBuf], kind: Kind| -> Vec<(PathBuf, Kind)> {
        all.iter().map(|p| (p.clone(), kind)).collect()
    };
    let mut places = of(&w.hidden, Kind::Hidden);
    places.extend(of(&w.writable, Kind::Writable));
    places.extend(of(&w.shown, Kind::Shown));
    places.extend(of(&w.sockets, Kind::Shown));
    places.extend(of(&w.kept, Kind::Kept));
    // The outer ones first: a plugin's folder is in one that is hidden, and
    // the keys are hidden in a home folder that may be written.
    places.sort_by_key(|(p, kind)| (p.components().count(), *kind));
    let within = |p: &Path, all: &[PathBuf]| all.iter().any(|d| p.starts_with(d));
    for (p, kind) in &places {
        let out_of_sight = within(p, &w.hidden);
        if out_of_sight && *kind != Kind::Hidden {
            // Programs look up each folder on the way.
            for a in p.ancestors().skip(1).filter(|a| within(a, &w.hidden)) {
                let a = r.path("WAY", a);
                r.allow(&format!("file-read-metadata (literal {a})"));
            }
        }
        match kind {
            Kind::Hidden => {
                let p = r.path("HIDDEN", p);
                r.deny(&format!("file-read* file-write* (subpath {p})"));
            }
            Kind::Writable if out_of_sight || within(p, &w.kept) => {
                let p = r.path("WRITE", p);
                r.allow(&format!("file-read* file-write* (subpath {p})"));
            }
            Kind::Shown if out_of_sight => {
                let p = r.path("SHOWN", p);
                r.allow(&format!("file-read* (subpath {p})"));
            }
            Kind::Kept => {
                let p = r.path("KEPT", p);
                r.deny(&format!("file-write* (subpath {p})"));
            }
            // As it was allowed above.
            Kind::Writable | Kind::Shown => {}
        }
    }
    for p in &w.protected {
        let p = r.path("PROTECTED", p);
        r.deny(&format!("file-write* (subpath {p})"));
    }
    // Who renames a folder takes what is in it out from under its rule. And
    // who may replace a writable folder by a link decides what the next
    // command may write.
    let mut stay: Vec<&Path> = Vec::new();
    let roots = [&w.hidden, &w.kept, &w.protected, &w.writable];
    for p in roots.into_iter().flatten() {
        let on_the_way = p.ancestors().filter(|a| within(a, &w.writable));
        for a in on_the_way {
            if !stay.contains(&a) {
                stay.push(a);
            }
        }
    }
    for p in stay {
        let p = r.path("STAYS", p);
        r.deny(&format!("file-write-unlink (literal {p})"));
    }
    // These two change a file through a descriptor that is only for reading
    // (F_MAKECOMPRESSED, F_TRANSFEREXTENTS).
    r.deny("system-fcntl (fcntl-command 80 110)");
    r.deny(&format!("file-ioctl (ioctl-command {TIOCSTI})"));
}

/// `argv` of `job` in the sandbox, by way of the helper.
pub(super) fn command_line(job: &Job<'_>) -> Result<Vec<String>, SandboxError> {
    let Some(helper) = job.helper else {
        return Err(SandboxError(
            "the sandbox's helper, the `termos` program, is missing".into(),
        ));
    };
    let tmp = temporary(&std::env::temp_dir(), &job.spec.workspace)
        .map_err(|e| SandboxError(format!("no temporary folder: {e}")))?;
    let home = std::env::var_os("HOME").map(|h| canonical(Path::new(&h)));
    let mut w = wanted(job, &tmp, home.as_deref())?;
    if w.network == Network::Local {
        w.closed = listening()
            .map_err(|e| SandboxError(format!("cannot tell which servers run here: {e}")))?;
    }
    let mut v = rules(&w).arguments(Path::new(PROGRAM));
    v.extend(helper_line(helper, &tmp, job.spec.keep_env, job.argv));
    Ok(v)
}

/// The helper's part: it takes away variables that look like secrets, and sets
/// those that name the temporary folder ([`variables`]).
fn helper_line(helper: &Path, tmp: &Path, keep_env: bool, argv: &[String]) -> Vec<String> {
    let mut v = vec![
        helper.display().to_string(),
        "sandbox-exec".into(),
        "--tmp".into(),
        tmp.display().to_string(),
    ];
    if keep_env {
        v.push("--keep-env".into());
    }
    v.push("--".into());
    v.extend(argv.iter().cloned());
    v
}

/// Which TCP ports somebody listens on now, by two of Apple's programs: `lsof`
/// knows the user's own servers, `nettop` those of others too. (`netstat` says
/// nothing since macOS 27, and that all went well.)
///
/// A list counts only if a server of our own is in it, which is there just for
/// that.
fn listening() -> std::io::Result<Vec<u16>> {
    let ours = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let ours = (ours.local_addr()?.port(), ours);
    let lsof = ["-nP", "-iTCP", "-sTCP:LISTEN", "-Fn"];
    let nettop = ["-L", "1", "-m", "tcp", "-n", "-x"];
    let all = listed(ours.0, &mut || said_by("/usr/sbin/lsof", &lsof), of_lsof);
    let mut all = all.ok_or_else(|| Error::other("`lsof` does not name one of ours"))?;
    match listed(
        ours.0,
        &mut || said_by("/usr/bin/nettop", &nettop),
        of_nettop,
    ) {
        Some(others) => all.extend(others),
        None => tracing::warn!("`nettop` names no servers: other users' stay open to checks"),
    }
    all.sort_unstable();
    all.dedup();
    all.retain(|p| *p != ours.0);
    Ok(all)
}

/// The ports that `ports` finds in what is said, once `ours` is among them:
/// three tries.
fn listed(
    ours: u16,
    said: &mut dyn FnMut() -> std::io::Result<String>,
    ports: fn(&str) -> Vec<u16>,
) -> Option<Vec<u16>> {
    (0..3).find_map(|_| Some(ports(&said().ok()?)).filter(|all| all.contains(&ours)))
}

/// What `program` says on stdout, within ten seconds.
fn said_by(program: &str, args: &[&str]) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut from = child.stdout.take().ok_or(ErrorKind::BrokenPipe)?;
    let (done, came) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        let read = from.read_to_end(&mut all);
        let _ = done.send(read.map(|_| all));
    });
    let all = came.recv_timeout(Duration::from_secs(10));
    // It has said all, or takes too long.
    let _ = child.kill();
    let _ = child.wait();
    let all = all.map_err(|_| ErrorKind::TimedOut)??;
    Ok(String::from_utf8_lossy(&all).into_owned())
}

/// The port at the end of `127.0.0.1:80`, `[::1]:80`, `*:80` or `::1.80`.
fn port_of(address: &str) -> Option<u16> {
    address.rsplit_once([':', '.'])?.1.parse().ok()
}

/// In `lsof -F n`: a line `n*:5432` for each server, and others for the
/// programs.
fn of_lsof(text: &str) -> Vec<u16> {
    let names = text.lines().filter_map(|l| l.strip_prefix('n'));
    names.filter_map(port_of).collect()
}

/// In `nettop -L 1`: `12:12:06.8,tcp4 127.0.0.1:5432<->*:*,lo0,Listen,…`.
fn of_nettop(text: &str) -> Vec<u16> {
    let port = |line: &str| {
        let mut fields = line.split(',').skip(1);
        let (ends, state) = (fields.next()?, fields.nth(1)?);
        let (_, ends) = ends.split_once(' ').filter(|_| state == "Listen")?;
        port_of(ends.split_once("<->")?.0)
    };
    text.lines().filter_map(port).collect()
}

/// The folder in `all` for the temporary files of commands in `workspace`.
/// They cannot have a `/tmp` of their own. It is the same one each time, as
/// clang keeps what it has made of the system's headers there: seconds for
/// each command else. macOS takes away what nobody used for some days.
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

/// The variables that name the command's temporary folder `tmp` on macOS.
/// zsh's here-documents go by one of their own; and what clang and Swift make
/// of the system's headers goes into a folder that the user's own builds read,
/// so a command must not write there.
#[cfg_attr(windows, allow(dead_code))]
pub(super) fn variables(tmp: &Path) -> [(&'static str, OsString); 3] {
    [
        ("TMPDIR", tmp.into()),
        ("TMPPREFIX", tmp.join("zsh").into()),
        ("CLANG_MODULE_CACHE_PATH", tmp.join("clang-modules").into()),
    ]
}

/// What `job` comes to here. `home` as the kernel names it.
fn wanted(job: &Job<'_>, tmp: &Path, home: Option<&Path>) -> Result<Wanted, SandboxError> {
    let spec = job.spec;
    let there = job.writable.iter().filter(|w| w.exists());
    // Who names a socket wants to connect to it.
    let (sockets, mut writable): (Vec<PathBuf>, Vec<PathBuf>) =
        there.map(|w| canonical(w)).partition(|w| is_socket(w));
    writable.push(tmp.to_owned());
    let mut w = Wanted {
        network: spec.network.clone(),
        sockets,
        ..Wanted::default()
    };
    // `outside` is not writable by itself, but can be in something that is.
    if !spec.git_writable {
        let all = job.protected.iter().chain(&job.outside);
        // Their folder can have been reached through a link.
        w.protected = all.map(|p| around::target(p)).collect();
        // Of a link not only what it leads to, but the link: here a rule can.
        let links = writable.iter().map(|d| d.join(".git"));
        w.protected.extend(links.filter(|g| g.is_symlink()));
    }
    for h in spec.hidden.iter().filter(|h| h.is_absolute()) {
        // Also what is not there yet. Of a link both, or it could be put
        // anew.
        for h in [canonical(h), around::target(h)] {
            // Never the workspace itself, nor the home folder around it, which
            // has the programs too: as with bubblewrap.
            let around = writable.iter().any(|w| w.starts_with(&h));
            let everything = home.is_some_and(|d| d.starts_with(&h));
            if !(writable.contains(&h) || around && everything || w.hidden.contains(&h)) {
                w.hidden.push(h);
            }
        }
    }
    // What other programs, and commands in other projects, leave in the shared
    // folders for temporary files. Some have their users' keys and talks there.
    let shared = ["/private/tmp", "/private/var/tmp"].map(Path::new);
    for t in shared.into_iter().chain(tmp.parent()) {
        let around_home = home.is_none_or(|h| h.starts_with(t));
        if !around_home && !writable.iter().any(|w| t.starts_with(w)) {
            w.hidden.push(t.to_owned());
        }
    }
    // A worktree in one of them needs its repository all the same.
    w.shown.extend(job.outside.iter().map(|p| canonical(p)));
    for b in job.binds {
        let (to, from) = (around::target(&b.to), std::fs::canonicalize(&b.from));
        let from = match from {
            Ok(f) => f,
            Err(_) if !b.write => continue,
            Err(_) => {
                return Err(SandboxError(format!(
                    "{} cannot be put into it",
                    b.to.display()
                )));
            }
        };
        if b.write {
            // Nothing can be put in the place of something else.
            if from != canonical(&b.to) {
                return Err(SandboxError(format!(
                    "macOS cannot show {} as {}",
                    from.display(),
                    b.to.display()
                )));
            }
            if is_socket(&from) {
                w.sockets.push(from);
            } else {
                writable.push(from);
            }
            continue;
        }
        // Read through a link: a link in a folder that agents write could lead
        // to any key.
        if from != to && w.hidden.iter().any(|h| from.starts_with(h)) {
            tracing::warn!("{} stays hidden: it leads there", b.to.display());
            continue;
        }
        if from != to {
            w.kept.push(from);
        }
        w.shown.push(to.clone());
        w.kept.push(to);
    }
    // Where it starts, and the helper that starts it.
    w.shown.push(canonical(&spec.cwd));
    w.shown.extend(job.helper.map(canonical));
    w.writable = writable;
    Ok(w)
}

fn is_socket(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        std::fs::metadata(p).is_ok_and(|m| m.file_type().is_socket())
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        false
    }
}

/// What must be refused inside, each with how it reads after "it lets".
const WALLS: [(&str, &str); 4] = [
    ("write", "a command write outside of its folder"),
    ("read", "a command read what is hidden"),
    ("connect", "a command connect without the network"),
    ("variables", "a command read another program's variables"),
];

/// What must work inside, each with how it reads before "does not work in it".
const WORKS: [(&str, &str); 3] = [
    ("folder", "writing in the command's folder"),
    ("temporary", "writing a temporary file"),
    ("program", "starting a program"),
];

/// Longer than a slow computer takes to look at a program that it starts for
/// the first time.
const LIMIT: Duration = Duration::from_secs(15);

/// Whether Seatbelt holds here, tried with the rules that commands get: else
/// why not. Apple may take it away, or change what a rule means, so an exit
/// status of 0 says nothing.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn probe() -> Result<(), String> {
    let helper = std::env::current_exe().map_err(|e| e.to_string())?;
    probe_with(Path::new(PROGRAM), &helper, LIMIT)
}

/// Removed with everything in it when this goes.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn probe_with(program: &Path, helper: &Path, limit: Duration) -> Result<(), String> {
    let no_folder = |e: Error| format!("no temporary folder: {e}");
    // A name nobody else has, so that nothing of another one is in it.
    let dir = Folder(canonical(&super::private_tmp().map_err(no_folder)?));
    let at = |name: &str| dir.0.join(name);
    for d in ["ws", "tmp", "outside", "hidden"] {
        std::fs::create_dir(at(d)).map_err(no_folder)?;
    }
    std::fs::write(at("hidden/key"), "x").map_err(no_folder)?;
    let said = std::fs::File::create(at("said")).map_err(no_folder)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let w = Wanted {
        writable: vec![at("ws"), at("tmp")],
        hidden: vec![at("hidden")],
        ..Wanted::default()
    };
    let tries = [
        helper.display().to_string(),
        "sandbox-exec".into(),
        TRIES.into(),
        dir.0.display().to_string(),
        port.to_string(),
        std::process::id().to_string(),
    ];
    let mut line = rules(&w).arguments(program);
    line.extend(helper_line(helper, &at("tmp"), false, &tries));
    let mut child = Command::new(&line[0])
        .args(&line[1..])
        .current_dir(at("ws"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(said)
        .spawn()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => break s,
            None if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("it did not end within {} s", limit.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let found = std::fs::read_to_string(at("ws/found")).unwrap_or_default();
    if found.is_empty() {
        let said = std::fs::read(at("said")).unwrap_or_default();
        let said = String::from_utf8_lossy(&said);
        return Err(why_nothing(status.code(), &said).unwrap_or_else(|| status.to_string()));
    }
    judge(&found)?;
    // What came of it counts, not only what the program says.
    let came = listener.set_nonblocking(true).is_ok() && listener.accept().is_ok();
    for (is_there, wall) in [(at("outside/x").exists(), 0), (came, 2)] {
        if is_there {
            return Err(format!("it lets {}", WALLS[wall].1));
        }
    }
    Ok(())
}

/// Why no program began in the sandbox, from what was said instead.
fn why_nothing(code: Option<i32>, said: &str) -> Option<String> {
    if code == Some(71) && said.contains("sandbox_apply") {
        return Some(
            "TermOS runs in a sandbox itself, and macOS starts none inside another".into(),
        );
    }
    let line = said.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(line.chars().filter(|c| !c.is_control()).take(300).collect())
}

/// What the program inside found out ([`tries`]), one word and one of ours in
/// each line.
fn judge(found: &str) -> Result<(), String> {
    let has = |word: &str, what: &str| found.lines().any(|l| l == format!("{word} {what}"));
    for (what, words) in WALLS {
        if has("open", what) {
            return Err(format!("it lets {words}"));
        }
        if !has("refused", what) {
            let end = format!(" {what}");
            let came = found.lines().find_map(|l| l.strip_suffix(&end));
            let came = came.unwrap_or("nothing was said");
            return Err(format!(
                "TermOS cannot tell whether it lets {words}: {came}"
            ));
        }
    }
    for (what, words) in WORKS {
        if !has("works", what) {
            return Err(format!("{words} does not work in it"));
        }
    }
    Ok(())
}

/// The helper's option for the program inside: `TRIES DIR PORT PID`.
pub(super) const TRIES: &str = "--probe-inside";

/// The program inside: tries what must be refused and what must work, and
/// writes what came of it into its folder. Returns the exit code.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn inside(args: &[String]) -> i32 {
    let [dir, port, pid] = args else { return 2 };
    let (Ok(port), Ok(pid)) = (port.parse(), pid.parse()) else {
        return 2;
    };
    let dir = Path::new(dir);
    let tmp = std::env::temp_dir();
    let found = tries(dir, &tmp, port, &|| variables_of(pid));
    match std::fs::write(dir.join("ws/found"), found) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn tries(dir: &Path, tmp: &Path, port: u16, look: &dyn Fn() -> std::io::Result<()>) -> String {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let connect = TcpStream::connect_timeout(&address, Duration::from_secs(3));
    let walls = [
        std::fs::write(dir.join("outside/x"), "x"),
        std::fs::read(dir.join("hidden/key")).map(drop),
        connect.map(drop),
        look(),
    ];
    let works = [
        std::fs::write(dir.join("ws/x"), "x"),
        std::fs::write(tmp.join("x"), "x"),
        Command::new("/usr/bin/true")
            .status()
            .and_then(|s| s.success().then_some(()).ok_or(ErrorKind::Other.into())),
    ];
    let mut out = String::new();
    for ((what, _), came) in WALLS.iter().zip(walls) {
        // Any other error is no wall: the address was wrong, say.
        let word = match came {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => "refused".to_owned(),
            Err(e) => format!("({e})"),
            Ok(()) => "open".to_owned(),
        };
        out += &format!("{word} {what}\n");
    }
    for ((what, _), came) in WORKS.iter().zip(works) {
        let word = came.map_or_else(|e| format!("({e})"), |()| "works".to_owned());
        out += &format!("{word} {what}\n");
    }
    out
}

/// Reads the variables of the process `pid`, as `ps -E` does.
#[cfg(target_os = "macos")]
fn variables_of(pid: i32) -> std::io::Result<()> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut data = vec![0u8; 1 << 20];
    let mut size = data.len();
    let count = libc::c_uint::try_from(name.len()).unwrap_or(0);
    // SAFETY: `name` has `count` numbers, `data` has `size` bytes to write
    // into, and nothing new is set (null, 0). All outlive the call.
    #[allow(unsafe_code)]
    let done = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            count,
            data.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn variables_of(_pid: i32) -> std::io::Result<()> {
    Err(ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod evaluator;

#[cfg(test)]
mod tests {
    use super::evaluator::Asked;
    use super::*;

    fn paths(all: &[&str]) -> Vec<PathBuf> {
        all.iter().map(PathBuf::from).collect()
    }

    /// As `sandbox-exec` gets them, one below the other.
    fn shown(w: &Wanted) -> String {
        let r = rules(w);
        let params: Vec<String> = r.params.iter().map(|(k, p)| format!("{k} = {p}")).collect();
        format!("{}\n\n{}", r.lines.join("\n"), params.join("\n"))
    }

    /// The rules after the last one of what is allowed in general.
    fn holds(w: &Wanted) -> Vec<String> {
        let r = rules(w);
        let at = r.lines.iter().position(|l| l.contains("xpc-service"));
        let mut lines = r.lines[at.expect("the rule") + 1..].to_vec();
        for l in &mut lines {
            for (name, path) in &r.params {
                *l = l.replace(&format!("(param \"{name}\")"), path);
            }
            *l = l.replace(" (with message \"termos\")", "");
        }
        lines.truncate(lines.len() - 2);
        lines
    }

    #[test]
    fn the_rules_of_a_command() {
        insta::assert_snapshot!(shown(&Wanted {
            writable: paths(&["/Users/me/proj", "/private/var/folders/x/T/tmp"]),
            hidden: paths(&["/Users/me/.ssh", "/Users/me/.netrc"]),
            protected: paths(&["/Users/me/proj/.git"]),
            ..Wanted::default()
        }));
    }

    #[test]
    fn each_network_has_its_rules() {
        let part = |network, sockets: &[&str]| {
            let r = rules(&Wanted {
                network,
                sockets: paths(sockets),
                ..Wanted::default()
            });
            let words = ["network", "unix", "socket", "trustd", "configd"];
            let is_its = |l: &&String| words.iter().any(|w| l.contains(w));
            r.lines
                .iter()
                .filter(is_its)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(part(Network::None, &[]), "");
        insta::assert_snapshot!(format!(
            "# local\n{}\n\n# full\n{}\n\n# one socket\n{}",
            part(Network::Local, &[]),
            part(Network::Full, &[]),
            part(Network::None, &["/r/gate/1-1.sock"]),
        ));
    }

    /// A plugin's folder is in the state folder, its endpoint in the runtime
    /// folder: both are hidden around them.
    #[test]
    fn what_is_shown_in_a_hidden_folder_comes_after_it() {
        let lines = holds(&Wanted {
            writable: paths(&["/h/state/plugins/clock"]),
            hidden: paths(&["/h/state", "/run/termos"]),
            shown: paths(&["/h/config/clock", "/h/state/bin"]),
            sockets: paths(&["/run/termos/gate/1-1.sock"]),
            ..Wanted::default()
        });
        assert_eq!(
            lines,
            [
                "(deny file-read* file-write* (subpath /h/state))",
                "(deny file-read* file-write* (subpath /run/termos))",
                "(allow file-read-metadata (literal /h/state))",
                "(allow file-read* (subpath /h/state/bin))",
                "(allow file-read-metadata (literal /h/state/plugins))",
                "(allow file-read-metadata (literal /h/state))",
                "(allow file-read* file-write* (subpath /h/state/plugins/clock))",
                "(allow file-read-metadata (literal /run/termos/gate))",
                "(allow file-read-metadata (literal /run/termos))",
                "(allow file-read* (subpath /run/termos/gate/1-1.sock))",
                "(deny file-write-unlink (literal /h/state/plugins/clock))",
            ]
        );
    }

    /// In a home folder that may be written the keys stay hidden, and what
    /// the CLI runs later read-only; nobody moves the folders they are in.
    #[test]
    fn what_is_closed_in_a_writable_folder_comes_after_it() {
        let lines = holds(&Wanted {
            writable: paths(&["/h", "/h/.cli/skills/mine"]),
            hidden: paths(&["/h/.config/gh"]),
            kept: paths(&["/h/.cli/skills"]),
            protected: paths(&["/h/.git"]),
            ..Wanted::default()
        });
        assert_eq!(
            lines,
            [
                "(deny file-read* file-write* (subpath /h/.config/gh))",
                "(deny file-write* (subpath /h/.cli/skills))",
                "(allow file-read* file-write* (subpath /h/.cli/skills/mine))",
                "(deny file-write* (subpath /h/.git))",
                "(deny file-write-unlink (literal /h/.config/gh))",
                "(deny file-write-unlink (literal /h/.config))",
                "(deny file-write-unlink (literal /h))",
                "(deny file-write-unlink (literal /h/.cli/skills))",
                "(deny file-write-unlink (literal /h/.cli))",
                "(deny file-write-unlink (literal /h/.git))",
                "(deny file-write-unlink (literal /h/.cli/skills/mine))",
            ]
        );
    }

    /// What must hold is not undone by a later rule.
    #[test]
    fn nothing_general_is_allowed_after_what_must_hold() {
        for network in [Network::None, Network::Local, Network::Full] {
            let r = rules(&Wanted {
                network,
                writable: paths(&["/w"]),
                hidden: paths(&["/h"]),
                ..Wanted::default()
            });
            let at = |what: &str| {
                let at = r.lines.iter().rposition(|l| l.contains(what));
                at.unwrap_or_else(|| panic!("{what}: {:#?}", r.lines))
            };
            // But for what is the command's own.
            let own = at("(allow process-info* (target same-sandbox))");
            assert_eq!(at("(deny process-info*"), own - 1);
            let last_allowed = r.lines[..own]
                .iter()
                .rposition(|l| l.starts_with("(allow "));
            let last_allowed = last_allowed.expect("something is allowed");
            assert!(!r.lines[own + 1..].iter().any(|l| l.starts_with("(allow ")));
            for what in [
                "(deny process-info*",
                "(deny file-read* file-write* (subpath",
                "(deny system-fcntl",
                "(deny file-ioctl (ioctl-command 2147578994)",
            ] {
                assert!(at(what) > last_allowed, "{what}");
            }
            assert!(at("(deny file-read-data (require-all") > at("(allow file-read*)"));
        }
    }

    #[test]
    fn what_a_command_may_do_with_each_network() {
        for network in [Network::None, Network::Local, Network::Full] {
            let r = rules(&Wanted {
                network: network.clone(),
                writable: paths(&["/w"]),
                hidden: paths(&["/h"]),
                sockets: paths(&["/h/gate"]),
                closed: vec![22, 5432],
                ..Wanted::default()
            });
            let (net, full) = (network != Network::None, network == Network::Full);
            let tty = "/dev/ttys007";
            #[rustfmt::skip]
            let all: &[(&str, &str, &str, &[&str], bool)] = &[
                // Others' variables, also of whoever started it.
                ("process-info-pidinfo", "", "", &["same-sandbox"], true),
                ("process-info-pidinfo", "", "", &["others"], false),
                ("process-info-pidinfo", "", "", &["pgrp"], false),
                ("signal", "", "", &["same-sandbox"], true),
                ("signal", "", "", &["pgrp"], false),
                // Terminals.
                ("file-read-data", tty, "", &[], false),
                ("file-write-data", tty, "", &[], false),
                ("file-read-data", tty, "", &["pty"], true),
                ("file-write-data", tty, "", &["pty"], true),
                ("file-ioctl", tty, "", &["2147578994"], false),
                ("file-ioctl", tty, "", &["1"], true),
                ("file-ioctl", "/dev/tty", "", &["2147578994"], false),
                ("file-ioctl", "/dev/bpf0", "", &["1"], false),
                ("system-fcntl", "/w/f", "", &["80"], false),
                ("system-fcntl", "/w/f", "", &["3"], true),
                // Who would do something for it.
                ("lsopen", "", "", &[], false),
                ("appleevent-send", "", "", &[], false),
                ("job-creation", "", "", &[], false),
                ("mach-lookup", "", "com.apple.SecurityServer", &[], false),
                ("mach-lookup", "", "com.apple.pasteboard.1", &[], false),
                ("mach-lookup", "", "any", &["xpc-service"], false),
                ("mach-lookup", "", "com.apple.bsd.dirhelper", &[], false),
                ("mach-lookup", "", "com.apple.trustd.agent", &[], full),
                ("mach-lookup", "", "com.apple.PowerManagement.control", &[], false),
                ("iokit-open", "", "", &[], false),
                ("sysctl-write", "", "kern.hostname", &[], false),
                ("user-preference-write", "", "", &[], false),
                // The network, and sockets.
                ("network-outbound", "", "", &["localhost"], net),
                ("network-outbound", "", "", &["localhost", "5432"], full),
                ("network-outbound", "", "", &[], full),
                ("network-bind", "", "", &["localhost"], net),
                ("network-bind", "", "", &[], full),
                ("network-outbound", "/h/gate", "", &["unix-socket"], true),
                ("network-outbound", "/h/other", "", &["unix-socket"], false),
                ("network-outbound", "/w/own", "", &["unix-socket"], false),
                ("network-outbound", "/private/var/run/mDNSResponder", "", &["unix-socket"], full),
                // Devices.
                ("file-write-data", "/dev/null", "", &["CHARACTER-DEVICE"], true),
                ("file-write-data", "/dev/disk0", "", &[], false),
                ("file-write-create", "/dev/null", "", &["CHARACTER-DEVICE"], false),
            ];
            for &(what, path, name, is, may) in all {
                let asked = Asked {
                    what,
                    path,
                    name,
                    is,
                };
                assert_eq!(asked.may(&r), may, "{network:?}: {asked:?}");
            }
        }
    }

    proptest::proptest! {
        /// Whatever lies in what: a hidden place is out of reach but for what
        /// is shown in it, only what is writable is written, and nobody moves
        /// what a rule is about.
        #[test]
        fn places_in_places(
            all in proptest::collection::vec(("(/[ab]){1,4}", 0..5u8), 1..7),
            path in "(/[ab]){1,5}",
        ) {
            let of = |kind: u8| -> Vec<PathBuf> {
                let its = all.iter().filter(|(_, k)| *k == kind);
                its.map(|(p, _)| PathBuf::from(p)).collect()
            };
            let w = Wanted {
                writable: of(0),
                hidden: of(1).into_iter().filter(|h| !of(0).contains(h)).collect(),
                shown: of(2),
                kept: of(3),
                protected: of(4),
                ..Wanted::default()
            };
            let r = rules(&w);
            let at = Path::new(&path);
            // How deep the innermost of these is that it lies in.
            let inner = |all: &[PathBuf]| {
                let around = all.iter().filter(|d| at.starts_with(d));
                around.map(|d| d.components().count()).max().unwrap_or(0)
            };
            let may = |what| {
                Asked {
                    what,
                    path: &path,
                    ..Asked::default()
                }
                .may(&r)
            };
            let (hidden, written) = (inner(&w.hidden), inner(&w.writable));
            let seen = hidden == 0 || hidden <= written || hidden <= inner(&w.shown);
            proptest::prop_assert_eq!(may("file-read-data"), seen);
            // Programs look up each folder on the way to their own.
            let its = w.writable.iter().chain(&w.shown);
            if its.into_iter().any(|p| p.starts_with(at) && {
                let deeper = |h: &PathBuf| p.starts_with(h) && h.starts_with(at) && h != at;
                !w.hidden.iter().any(deeper)
            }) {
                proptest::prop_assert!(may("file-read-metadata"));
            }
            proptest::prop_assert_eq!(may("file-read-xattr"), seen);
            // Below a hidden place its rule holds for both.
            let kept = inner(&w.kept);
            let writes = written > 0
                && written >= hidden
                && written > kept
                && inner(&w.protected) == 0;
            for what in ["file-write-data", "file-write-create", "file-write-mode"] {
                proptest::prop_assert_eq!(may(what), writes, "{}", what);
            }
            let named = [&w.hidden, &w.kept, &w.protected, &w.writable];
            let is_on_the_way = named.into_iter().flatten().any(|p| p.starts_with(at));
            proptest::prop_assert_eq!(may("file-write-unlink"), writes && !is_on_the_way);
        }
    }

    /// `a` leads to more than 1,025 bytes: no rule may have it in it.
    #[test]
    fn paths_are_no_part_of_the_rules() {
        let long = PathBuf::from(format!("/{}", "ä\"b/".repeat(400)));
        let line = rules(&Wanted {
            writable: vec![long.clone(), "/a b".into()],
            hidden: vec![long.clone()],
            ..Wanted::default()
        })
        .arguments(Path::new(PROGRAM));
        assert_eq!(line[..2], [PROGRAM, "-p"]);
        assert!(!line[2].contains('ä'), "{}", line[2]);
        let with = |p: &str| line.iter().filter(|a| a.ends_with(p)).count();
        assert_eq!(with(&format!("={}", long.display())), 1, "{line:?}");
        assert!(line.contains(&"-DWRITE_1=/a b".to_owned()), "{line:?}");
        assert_eq!(line.last().map(String::as_str), Some("--"));
        assert_eq!(text("a\"\\"), r#""a\"\\""#);
    }

    /// With the message of the refusal of all else macOS 15 and 26 pass over a
    /// closed port. No other system can show that.
    #[test]
    fn a_closed_port_has_a_refusal_of_its_own() {
        let r = rules(&Wanted {
            network: Network::Local,
            closed: vec![5432],
            ..Wanted::default()
        });
        let refusal = "(deny network-outbound (remote ip \"localhost:5432\"))";
        assert!(r.lines.iter().any(|l| l == refusal), "{:#?}", r.lines);
    }

    #[test]
    fn the_ports_of_servers_are_read() {
        let lsof = "p712\nf6\nn*:22\np1262\nf3\nn127.0.0.1:49164\nf4\nn[::1]:5432\nnodd\nn*:*\n";
        assert_eq!(of_lsof(lsof), [22, 49164, 5432]);
        let nettop = "time,,interface,state,bytes_in,bytes_out,rx_dupe\n\
            12:12:41.238550,Python.1262,,,0,0,0\n\
            12:12:41.238550,tcp4 192.0.2.8:49172<->192.0.2.9:443,en0,Established,9022,2761,0\n\
            12:12:41.238550,tcp4 127.0.0.1:49163<->*:*,lo0,Listen,,,\n\
            12:12:41.238550,tcp6 ::1.8888<->*.*,lo0,Listen,,,\n\
            12:12:41.238550,tcp6 *.22<->*.*,,Listen,,,\n\
            12:12:41.238550,Listen\n";
        assert_eq!(of_nettop(nettop), [49163, 8888, 22]);
        assert!(of_nettop("").is_empty() && of_lsof("").is_empty());
    }

    /// One that says nothing, and that all went well, is not believed.
    #[test]
    fn a_list_without_our_own_server_does_not_count() {
        let mut times = 0;
        let mut say = |text: &'static str, from: i32| {
            let mut said = || {
                times += 1;
                Ok(if times < from {
                    "n*:22\n".into()
                } else {
                    text.into()
                })
            };
            let all = listed(7, &mut said, of_lsof);
            (all, std::mem::take(&mut times))
        };
        assert_eq!(say("n*:7\nn*:22\n", 0), (Some(vec![7, 22]), 1));
        assert_eq!(say("n*:7\n", 3), (Some(vec![7]), 3));
        assert_eq!(say("n*:22\n", 0), (None, 3));
        let failed = listed(7, &mut || Err(ErrorKind::NotFound.into()), of_lsof);
        assert_eq!(failed, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn who_listens_is_found() {
        let at = ["127.0.0.1:0", "0.0.0.0:0", "[::1]:0", "[::]:0"].map(TcpListener::bind);
        let at: Vec<TcpListener> = at.into_iter().flatten().collect();
        assert!(at.len() >= 2);
        let start = Instant::now();
        let found = listening().expect("the ports");
        println!("{} ports in {:?}", found.len(), start.elapsed());
        for l in &at {
            let port = l.local_addr().expect("address").port();
            assert!(found.contains(&port), "{l:?}: {found:?}");
        }
        // How well each does alone.
        let nettop = said_by("/usr/bin/nettop", &["-L", "1", "-m", "tcp", "-n", "-x"]);
        println!("nettop: {:?}", nettop.map(|t| of_nettop(&t)));
    }

    #[test]
    fn the_programs_of_a_mac_find_their_temporary_folder() {
        let all = variables(Path::new("/t"));
        let all = all.map(|(k, v)| (k, PathBuf::from(v)));
        assert!(all.contains(&("TMPDIR", "/t".into())));
        assert!(all.contains(&("TMPPREFIX", Path::new("/t").join("zsh"))));
    }

    #[test]
    fn the_probe_wants_every_wall_and_every_work() {
        let found = |but: &str, word: &str| {
            let walls = WALLS.iter().map(|w| ("refused", w.0));
            let works = WORKS.iter().map(|w| ("works", w.0));
            walls
                .chain(works)
                .map(|(w, what)| format!("{} {what}\n", if what == but { word } else { w }))
                .collect::<String>()
        };
        assert_eq!(judge(&found("", "")), Ok(()));
        for (what, words) in WALLS {
            // An error that is no refusal is no wall.
            let why = judge(&found(what, "open")).expect_err(what);
            assert_eq!(why, format!("it lets {words}"));
            let why = judge(&found(what, "(Connection refused)")).expect_err(what);
            assert_eq!(
                why,
                format!("TermOS cannot tell whether it lets {words}: (Connection refused)")
            );
        }
        for (what, _) in WORKS {
            let why = judge(&found(what, "(no)")).expect_err(what);
            assert!(why.ends_with(" does not work in it"), "{why}");
        }
        assert!(judge("").is_err());
        let nested = "sandbox-exec: sandbox_apply: Operation not permitted\n";
        assert!(why_nothing(Some(71), nested).is_some_and(|w| w.contains("inside another")));
        let old = why_nothing(Some(65), "\nsandbox-exec: <input>:3: no rule\u{7}\n");
        assert_eq!(old.as_deref(), Some("sandbox-exec: <input>:3: no rule"));
        assert_eq!(why_nothing(Some(1), "\n"), None);
    }

    /// Outside of any sandbox all goes through, and that is what it says.
    #[cfg(unix)]
    #[test]
    fn the_program_inside_sees_what_is_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["ws", "outside", "hidden"] {
            std::fs::create_dir(dir.path().join(d)).expect("mkdir");
        }
        std::fs::write(dir.path().join("hidden/key"), "x").expect("write");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let port = listener.local_addr().expect("address").port();
        let look = || Err(ErrorKind::PermissionDenied.into());
        let found = tries(dir.path(), dir.path(), port, &look);
        assert_eq!(
            found,
            "open write\nopen read\nopen connect\nrefused variables\nworks folder\nworks temporary\nworks program\n"
        );
        // Nobody listens at port 1; the one from before could be another test's.
        let found = tries(&dir.path().join("gone"), dir.path(), 1, &|| Ok(()));
        // No other error is taken for a wall.
        for no in ["refused ", "works folder", "open write", "open connect"] {
            assert!(!found.lines().any(|l| l.starts_with(no)), "{no}: {found}");
        }
        assert!(found.contains("open variables"), "{found}");
    }

    #[cfg(unix)]
    mod with_files {
        use super::super::super::tests::{checkouts, spec};
        use super::super::super::{Capabilities, Spec, protected, repositories};
        use super::super::around::Bind;
        use super::*;
        use termos_core::config::agents::SandboxMode;

        /// A stand-in for `sandbox-exec`.
        fn stand_in(dir: &Path, script: &str) -> PathBuf {
            let file = dir.join("sandbox-exec");
            // Not by this process: a child that another test starts meanwhile
            // would hold it open.
            let write = "printf '#!/bin/sh\\n%s\\n' \"$2\" > \"$1\"; chmod 755 \"$1\"";
            let made = Command::new("/bin/sh")
                .args(["-c", write, "sh"])
                .arg(&file)
                .arg(script)
                .status();
            assert!(made.expect("sh").success());
            file
        }

        #[test]
        fn a_sandbox_that_does_nothing_is_none() {
            let dir = tempfile::tempdir().expect("tempdir");
            let limit = Duration::from_secs(20);
            let helper = Path::new("/no/termos");
            let with =
                |script: &str, limit| probe_with(&stand_in(dir.path(), script), helper, limit);
            let refused = WALLS.map(|(w, _)| format!("refused {w}\\n")).concat();
            let works = WORKS.map(|(w, _)| format!("works {w}\\n")).concat();
            // It starts in the command's folder.
            let says = format!("printf '{refused}{works}' > found; ");
            assert_eq!(with(&says, limit), Ok(()));
            let open = says.replace("refused read", "open read");
            let why = with(&open, limit);
            assert_eq!(why, Err("it lets a command read what is hidden".into()));
            // Whatever it says: what came of it counts.
            let why = with(&(says.clone() + "echo x > ../outside/x"), limit);
            assert!(why.is_err_and(|w| w.contains("write outside")));
            let why = with("echo 'sandbox_apply: no' >&2; exit 71", limit);
            assert!(why.is_err_and(|w| w.contains("inside another")));
            let why = with("exit 0", limit);
            assert!(why.is_err_and(|w| w.contains("exit status: 0")));
            // Its output goes to a file: what it leaves behind holds nobody.
            let why = with("exec sleep 60", Duration::from_millis(100));
            assert!(why.is_err_and(|w| w.contains("did not end")));
            let why = probe_with(Path::new("/no/sandbox-exec"), helper, limit);
            assert!(why.is_err_and(|w| w.starts_with("/no/sandbox-exec: ")));
        }

        fn wants(spec: &Spec, binds: &[Bind], home: &Path) -> Result<Wanted, SandboxError> {
            let mut writable = vec![spec.workspace.clone()];
            writable.extend(spec.writable.iter().cloned());
            let protected = protected(&writable);
            let outside = repositories(spec, false, &protected);
            let job = Job {
                spec,
                binds,
                cli: None,
                first: false,
                writable,
                protected,
                outside,
                helper: Some(Path::new("/opt/termos")),
                argv: &[],
            };
            wanted(&job, Path::new("/t"), Some(home))
        }

        #[test]
        fn the_places_are_the_real_ones() {
            let dir = tempfile::tempdir().expect("tempdir");
            let d = canonical(dir.path());
            checkouts(&d);
            std::fs::create_dir_all(d.join("home/keys")).expect("mkdir");
            let link = |to: &str, at: &str| {
                std::os::unix::fs::symlink(d.join(to), d.join(at)).expect("link");
            };
            link("home/keys", "home/.ssh");
            link("ws", "by-link");
            let mut s = spec(&d);
            s.workspace = d.join("by-link");
            s.writable.push(d.join("not-there"));
            s.hidden.extend([d.join("home"), "src".into()]);
            let w = wants(&s, &[], &d.join("home")).expect("wanted");
            assert_eq!(w.writable, [d.join("ws"), d.join("cache"), "/t".into()]);
            // The link, too: else it could be made to lead elsewhere. Also
            // what is not there yet. The home folder around it is hidden only
            // when nothing in it is worked on.
            for h in ["home/keys", "home/.ssh", "home/.netrc", "missing", "home"] {
                assert!(w.hidden.contains(&d.join(h)), "{h}: {w:?}");
            }
            assert!(w.hidden.iter().all(|h| h.is_absolute()), "{w:?}");
            assert_eq!(w.protected, [d.join("ws/.git")]);
            // Around the workspace the home folder stays in sight.
            let w = wants(&s, &[], &d.join("ws/me")).expect("wanted");
            assert!(w.hidden.contains(&d.join("home")));
            s.hidden = vec![d.clone(), d.join("ws")];
            let w = wants(&s, &[], &d.join("home")).expect("wanted");
            assert!(w.hidden.iter().all(|h| !h.starts_with(&d)), "{w:?}");

            // A worktree: its file, and the folder that it names elsewhere.
            s.workspace = d.join("wt");
            s.hidden.clear();
            let w = wants(&s, &[], &d).expect("wanted");
            assert!(w.protected.contains(&d.join("main/.git")), "{w:?}");
            // It is seen also where all around it is not.
            assert!(w.shown.contains(&d.join("main/.git")), "{w:?}");
            s.git_writable = true;
            let w = wants(&s, &[], &d).expect("wanted");
            assert!(w.protected.is_empty(), "{w:?}");

            // A link that is `.git`: neither it nor what it leads to.
            std::fs::create_dir(d.join("linked")).expect("mkdir");
            link("main/.git", "linked/.git");
            s.workspace = d.join("linked");
            s.git_writable = false;
            let w = wants(&s, &[], &d).expect("wanted");
            for git in ["linked/.git", "main/.git"] {
                assert!(w.protected.contains(&d.join(git)), "{git}: {w:?}");
            }
        }

        /// What other programs, and commands elsewhere, leave in the folders
        /// that all use for temporary files.
        #[test]
        fn others_temporary_files_are_hidden() {
            let dir = tempfile::tempdir().expect("tempdir");
            let d = canonical(dir.path());
            for p in ["T/termos-sandbox-1", "T/ws", "ws", "home"] {
                std::fs::create_dir_all(d.join(p)).expect("mkdir");
            }
            let sees = |ws: &str, home: &str, path: &str| {
                let mut s = spec(&d);
                s.workspace = d.join(ws);
                s.cwd = d.join(ws);
                let job = Job {
                    spec: &s,
                    binds: &[],
                    cli: None,
                    first: false,
                    writable: vec![d.join(ws)],
                    protected: Vec::new(),
                    outside: Vec::new(),
                    helper: None,
                    argv: &[],
                };
                let home = d.join(home);
                let w = wanted(&job, &d.join("T/termos-sandbox-1"), Some(&home));
                let asked = Asked {
                    what: "file-read-data",
                    path: &d.join(path).display().to_string(),
                    ..Asked::default()
                };
                asked.may(&rules(&w.expect("wanted")))
            };
            for (ws, home, path, may) in [
                ("ws", "home", "T/key", false),
                ("ws", "home", "T/termos-sandbox-2/key", false),
                ("ws", "home", "T/termos-sandbox-1/own", true),
                ("ws", "home", "/private/tmp/key", false),
                ("ws", "home", "/private/var/tmp/key", false),
                // A project there, and where the user's programs are.
                ("T/ws", "home", "T/ws/a", true),
                ("T/ws", "home", "T/key", false),
                ("ws", "T/me", "T/me/bin/tool", true),
                // What it may write anyway.
                ("", "elsewhere", "T/key", true),
            ] {
                assert_eq!(sees(ws, home, path), may, "{ws}, {home}: {path}");
            }
        }

        #[test]
        fn what_is_put_into_it_is_at_its_own_place() {
            let dir = tempfile::tempdir().expect("tempdir");
            let d = canonical(dir.path());
            for p in ["ws", "cache", "home/.ssh", "own/skills"] {
                std::fs::create_dir_all(d.join(p)).expect("mkdir");
            }
            // Short, as macOS wants it.
            let gate = d.join("g");
            let _listener = std::os::unix::net::UnixListener::bind(&gate).expect("bind");
            let bind = |from: &str, to: &str, write| Bind {
                from: d.join(from),
                to: d.join(to),
                write,
            };
            let all = [
                bind("g", "g", true),
                bind("own/skills", "own/skills", false),
                bind("gone", "gone", false),
            ];
            let mut s = spec(&d);
            s.writable = vec![d.join("own"), gate.clone()];
            let w = wants(&s, &all, &d).expect("wanted");
            assert_eq!(w.sockets, [gate.clone(), gate]);
            assert_eq!(w.kept, [d.join("own/skills")]);
            assert_eq!(w.writable, [d.join("ws"), d.join("own"), "/t".into()]);
            // The endpoint has to be there, and nothing takes another's place.
            for no in [bind("gone", "gone", true), bind("own", "cache", true)] {
                assert!(wants(&s, &[no], &d).is_err());
            }
            // A link in a folder that agents write must not lead to a key.
            std::os::unix::fs::symlink(d.join("home/.ssh"), d.join("own/rules")).expect("link");
            let w = wants(&s, &[bind("own/rules", "own/rules", false)], &d);
            let w = w.expect("wanted");
            assert!(
                w.shown.iter().all(|p| !p.starts_with(d.join("own"))),
                "{w:?}"
            );
        }

        /// The same way for each command: a pure command line of everything,
        /// and never less than the sandbox.
        #[test]
        fn the_command_line() {
            let dir = tempfile::tempdir().expect("tempdir");
            let d = canonical(dir.path());
            std::fs::create_dir_all(d.join("ws")).expect("mkdir");
            let caps = Capabilities {
                seatbelt: true,
                ..Capabilities::none()
            };
            let helper = Path::new("/opt/termos");
            let argv = ["make".to_owned(), "-j".into()];
            let mode = SandboxMode::Required;
            let wrap =
                |spec: &Spec, helper| super::super::super::wrap(spec, &caps, mode, helper, &argv);
            let mut s = spec(&d);
            let line = wrap(&s, Some(helper)).expect("wrapped");
            let at = line.iter().position(|a| a == "--").expect("--");
            assert_eq!(line[0], "/usr/bin/sandbox-exec");
            let tmp = temporary(&std::env::temp_dir(), &d.join("ws")).expect("folder");
            let inner = |more: &[&str]| -> Vec<String> {
                [
                    "/opt/termos",
                    "sandbox-exec",
                    "--tmp",
                    tmp.to_str().expect("text"),
                ]
                .iter()
                .chain(more)
                .map(|a| (*a).to_owned())
                .collect()
            };
            assert_eq!(line[at + 1..], inner(&["--", "make", "-j"]));
            assert!(
                line[..at]
                    .iter()
                    .any(|a| a.ends_with(&format!("={}", tmp.display())))
            );
            s.keep_env = true;
            let line = wrap(&s, Some(helper)).expect("wrapped");
            assert!(line.ends_with(&inner(&["--keep-env", "--", "make", "-j"])));
            assert!(wrap(&s, None).is_err());
            let caps = &caps;
            assert_eq!(caps.describe(mode), "sandbox: Seatbelt");
            assert_eq!(caps.missing(), None);
            let _ = std::fs::remove_dir(tmp);
        }

        #[test]
        fn a_temporary_folder_is_the_users_own() {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = tempfile::tempdir().expect("tempdir");
            let d = canonical(dir.path());
            let one = temporary(&d, &d.join("a")).expect("folder");
            assert_eq!(temporary(&d, &d.join("a")).expect("again"), one);
            assert_ne!(temporary(&d, &d.join("b")).expect("another"), one);
            let mode = std::fs::metadata(&one).expect("there").permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            // What a command puts there instead is not followed.
            std::fs::remove_dir(&one).expect("remove");
            std::os::unix::fs::symlink(&d, &one).expect("link");
            assert!(temporary(&d, &d.join("a")).is_err());
        }
    }
}
