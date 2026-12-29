// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs a project's checks (D-140): for `termos check`, best-of-N and the
//! harness.
//!
//! **Code an agent wrote never runs outside a sandbox without the user's
//! yes.** What a check runs is the project's code, with the tests an agent
//! has just written. So each step runs in the sandbox agents' commands run
//! in (`termos_ai::sandbox`):
//!
//! - it writes in the checkout, but not in its `.git`, and in a cache
//!   folder that goes afterwards ([`Cache`]);
//! - it has a network of its own, with only itself in it: tests that start a
//!   server work, and nothing leaves the computer;
//! - keys, sign-ins and what TermOS keeps are hidden.
//!
//! Where there is no such sandbox, nothing runs unless the user said so
//! ([`Without`]). Landlock alone is none: it hides nothing.
//!
//! A sandbox that does not start would look like a failed test. So `exit 0`
//! goes through the same command line first; when that fails, nothing has
//! been checked, and that is what the result says.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use termos_ai::policy::Confinement;
use termos_ai::sandbox::{self, Capabilities, Network, Spec};
use termos_ai::tools::shell_command;
use termos_core::config::agents::SandboxMode;
use termos_core::paths::Paths;
use termos_core::runs::{RunLogs, Stream};
use termos_devkit::checks::{self, Done, Outcome, Step, TAIL};
use termos_devkit::run::{End, Run, Runner, Stopper};
use termos_devkit::trust;
use tokio::sync::watch;

/// Whether the checks may run without a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Without {
    /// The user has not said yes, or was not asked.
    #[default]
    Never,
    /// Where there is none: their answer for this project.
    WhereNone,
    /// Also where there is one: they said so for this run.
    Always,
}

/// How the checks run.
#[derive(Debug, Clone)]
pub struct Policy {
    pub without: Without,
    /// The longest one step may take.
    pub limit: Duration,
    /// TermOS's data folder, with its tools and the accounts.
    pub data_dir: Option<PathBuf>,
    /// TermOS's state folder, where outputs are kept.
    pub state_dir: PathBuf,
    /// For the caches of build tools: writable in the sandbox, and not used
    /// outside of it.
    pub cache: PathBuf,
    /// Set for every step (a worktree's ports).
    pub env: Vec<(String, String)>,
    /// How many of its last lines a result has.
    pub tail: usize,
    /// Hidden besides what always is (where recordings are kept).
    pub hide: Vec<PathBuf>,
    /// The `termos` binary, the sandbox's helper. Without it Landlock is
    /// left out.
    pub helper: Option<PathBuf>,
    /// What this system offers, when it is not to be looked up.
    pub caps: Option<Capabilities>,
}

impl Policy {
    /// The user's answer for the project around `dir`, `limit` for a step,
    /// and nothing else.
    pub fn new(
        dir: &Path,
        data_dir: Option<&Path>,
        state_dir: &Path,
        cache: &Cache,
        limit: Duration,
    ) -> Self {
        let yes = trust::unsandboxed_checks(data_dir, dir).allowed();
        Self {
            without: if yes {
                Without::WhereNone
            } else {
                Without::Never
            },
            limit,
            data_dir: data_dir.map(Path::to_owned),
            state_dir: state_dir.to_owned(),
            cache: cache.path().to_owned(),
            env: Vec::new(),
            tail: TAIL,
            hide: Vec::new(),
            helper: None,
            caps: None,
        }
    }
}

/// A folder for build tools' caches, removed with this. One that stays would
/// carry code out of the sandbox: a check could leave a script there that a
/// later run without a sandbox starts, as Gradle does with `init.d`.
#[derive(Debug)]
pub struct Cache(PathBuf);

/// A cache this old was left by a TermOS that was stopped.
const LEFT: Duration = Duration::from_secs(3 * 24 * 60 * 60);

impl Cache {
    pub fn new(state_dir: &Path) -> std::io::Result<Self> {
        let all = state_dir.join("check-cache");
        termos_core::paths::ensure_private_dir(&all)?;
        for old in std::fs::read_dir(&all)?.flatten() {
            let age = old.metadata().and_then(|m| m.modified());
            let age = age.ok().and_then(|at| at.elapsed().ok());
            if age.is_some_and(|a| a > LEFT) {
                let _ = remove(&old.path());
            }
        }
        let dir = tempfile::Builder::new().prefix("c-").tempdir_in(&all)?;
        // Without a link in it: in the sandbox that can lead nowhere.
        Ok(Self(termos_ai::policy::canonical(&dir.keep())))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        if let Err(e) = remove(&self.0) {
            tracing::warn!("a cache of checks stays in {}: {e}", self.0.display());
        }
    }
}

/// Removes a cache, also when a check left folders in it that nobody may
/// write in.
fn remove(dir: &Path) -> std::io::Result<()> {
    let removed = std::fs::remove_dir_all(dir);
    #[cfg(unix)]
    if removed.is_err() {
        open_up(dir);
        return std::fs::remove_dir_all(dir);
    }
    removed
}

/// Lets the user write in `dir` and all folders below, but not through a
/// link.
#[cfg(unix)]
fn open_up(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            open_up(&e.path());
        }
    }
}

/// What happens while they run, for those who look on.
#[derive(Debug, Clone, Copy)]
pub enum Said<'a> {
    /// Not for a step that does not run at all.
    Begins(&'a Step),
    /// A line of output, masked.
    Output(Stream, &'a [u8]),
    Ended(&'a Done),
}

/// Told from another thread.
pub type Live = Arc<dyn Fn(Said<'_>) + Send + Sync>;

/// How the reason begins when only the user's yes is missing.
pub const NO_SANDBOX: &str = "no sandbox here";

/// Variables for a command.
type Vars = Vec<(String, String)>;

/// How a step runs here.
enum Way {
    Sandbox(Capabilities),
    Bare,
    /// Not at all, and why.
    No(String),
}

/// Whether checks can run in a sandbox with what there is here, or why not.
fn lacks(caps: &Capabilities, helper: Option<&Path>) -> Option<String> {
    // On Windows the helper is the sandbox, on macOS it begins in it.
    if (caps.appcontainer || caps.seatbelt) && helper.is_none() {
        return Some("its helper, the `termos` program, is missing".into());
    }
    (caps.confinement(SandboxMode::Auto) != Confinement::Full)
        .then(|| caps.missing().unwrap_or_else(|| "it hides nothing".into()))
}

/// Why checks have no sandbox here, if so; `caps`: what there is, when that
/// is not to be looked up. Starts programs to find out.
pub fn no_sandbox(helper: Option<&Path>, caps: Option<&Capabilities>) -> Option<String> {
    lacks(caps.unwrap_or_else(|| sandbox::probe(helper)), helper)
}

impl Way {
    fn of(policy: &Policy, caps: Capabilities) -> Self {
        if policy.without == Without::Always {
            return Self::Bare;
        }
        match lacks(&caps, policy.helper.as_deref()) {
            None => Self::Sandbox(caps),
            Some(_) if policy.without == Without::WhereNone => Self::Bare,
            Some(why) => Self::No(format!(
                "{NO_SANDBOX} ({why}), and you have not said yes to running without one"
            )),
        }
    }
}

/// How steps run here, by what this system offers.
async fn way(policy: &Policy) -> Way {
    let caps = match &policy.caps {
        Some(c) => Ok(c.clone()),
        None => {
            let helper = policy.helper.clone();
            tokio::task::spawn_blocking(move || sandbox::probe(helper.as_deref()).clone()).await
        }
    };
    match caps {
        Ok(caps) => Way::of(policy, caps),
        Err(e) => Way::No(format!("TermOS cannot tell what sandbox there is: {e}")),
    }
}

/// Why no check can run here at all: no sandbox, and no yes to do without.
pub async fn cannot_run(policy: &Policy) -> Option<String> {
    match way(policy).await {
        Way::No(why) => Some(why),
        Way::Sandbox(_) | Way::Bare => None,
    }
}

/// Runs `steps` one after another in the checkout at `folder` (its top
/// folder), and says what came of each. `stop` turning true stops the one
/// that runs, with all it started, and leaves the rest out.
pub async fn run(
    folder: &Path,
    steps: &[Step],
    policy: &Policy,
    stop: watch::Receiver<bool>,
    live: Option<Live>,
) -> Vec<Done> {
    let mut out: Vec<Done> = Vec::new();
    if steps.is_empty() {
        return out;
    }
    let way = Arc::new(way(policy).await);
    let top = Arc::new(termos_ai::policy::canonical(folder));
    // It is in use, however long ago it was made ([`LEFT`]).
    let _ = std::fs::File::open(&policy.cache)
        .and_then(|d| d.set_modified(std::time::SystemTime::now()));
    let mut stop = stop;
    for step in steps {
        let stopped = *stop.borrow();
        if let Some(live) = &live
            && !stopped
            && !matches!(*way, Way::No(_))
        {
            live(Said::Begins(step));
        }
        let done = if stopped {
            ended_early(step, Outcome::Stopped)
        } else {
            let one = One {
                top: Arc::clone(&top),
                way: Arc::clone(&way),
                step: step.clone(),
                policy: policy.clone(),
                live: live.clone(),
                // Those before it have shown that it starts.
                known: out.iter().any(|d| d.outcome == Outcome::Passed),
            };
            one.run(&mut stop).await
        };
        if let Some(live) = &live {
            live(Said::Ended(&done));
        }
        out.push(done);
    }
    out
}

/// A step of which no output is there.
fn ended_early(step: &Step, outcome: Outcome) -> Done {
    Done {
        outcome,
        ..Done::not_run(step, "")
    }
}

/// One step and what it needs, on a thread of its own.
struct One {
    top: Arc<PathBuf>,
    way: Arc<Way>,
    step: Step,
    policy: Policy,
    live: Option<Live>,
    known: bool,
}

/// Runs the step itself, and before and after it the look whether the
/// sandbox starts. More than one of each: a socket that is hidden can go, with
/// its folder, before bubblewrap comes to it, and then nothing has run.
#[derive(Default)]
struct Runners {
    before: [Runner; 2],
    step: [Runner; 3],
    after: [Runner; 2],
}

/// Stops them, also when nobody waits for them any more.
struct Held(Vec<Stopper>);

impl Held {
    fn stop(&self) {
        for s in &self.0 {
            s.stop();
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.stop();
    }
}

impl One {
    async fn run(self, stop: &mut watch::Receiver<bool>) -> Done {
        let step = self.step.clone();
        let all = Runners::default();
        let each = all.before.iter().chain(&all.after).chain(&all.step);
        let held = Held(each.map(Runner::stopper).collect());
        let mut work = tokio::task::spawn_blocking(move || self.work(all));
        loop {
            tokio::select! {
                done = &mut work => {
                    return done.unwrap_or_else(|e| Done::not_run(&step, &e.to_string()));
                }
                Ok(()) = stop.changed() => {
                    if *stop.borrow() {
                        held.stop();
                    }
                }
            }
        }
    }

    fn work(self, runners: Runners) -> Done {
        let cwd = termos_ai::policy::canonical(&self.top.join(&self.step.dir));
        if !cwd.starts_with(self.top.as_path()) || !cwd.is_dir() {
            let why = format!("{}: {}", checks::NO_FOLDER, self.step.dir.display());
            return Done::not_run(&self.step, &why);
        }
        let env = self.env(&cwd);
        if !self.known
            && let Some(early) = self.does_not_start(runners.before, &cwd, &env)
        {
            return ended_early(&self.step, early);
        }
        let logs = RunLogs::new(&self.policy.state_dir);
        let printed = RefCell::new(Printed::default());
        let live = |stream: Stream, line: &[u8]| {
            printed.borrow_mut().take(stream, line);
            if let Some(live) = &self.live {
                live(Said::Output(stream, line));
            }
        };
        let start = Instant::now();
        let mut tries = runners.step.into_iter();
        let (ran, sandboxed) = loop {
            let mut env = env.clone();
            let argv = match &*self.way {
                Way::No(why) => return Done::not_run(&self.step, why),
                Way::Bare => None,
                Way::Sandbox(caps) => match self.wrapped(caps, &cwd, &self.step.command) {
                    Ok((argv, more)) => {
                        env.extend(more);
                        Some(argv)
                    }
                    Err(why) => return Done::not_run(&self.step, &why),
                },
            };
            let Some(runner) = tries.next() else {
                return Done::not_run(&self.step, "the sandbox does not start");
            };
            let ran = runner.run(&Run {
                command: &self.step.command,
                argv: argv.as_deref(),
                dir: &cwd,
                env: &env,
                limit: self.policy.limit,
                data_dir: self.policy.data_dir.as_deref(),
                logs: &logs,
                tail: self.policy.tail,
                live: Some(&live),
            });
            let again = argv.is_some() && tries.len() > 0 && ran.end == End::Exited(Some(1));
            if !(again && printed.borrow().not_begun()) {
                break (ran, argv.is_some());
            }
            printed.take();
        };
        let seconds = start.elapsed().as_secs_f64();
        let printed = printed.into_inner();
        // The same in every checkout.
        let text = printed.text().replace(&*self.top.to_string_lossy(), ".");
        let mut outcome = checks::outcome(&self.step, ran.end, &text);
        let (mut failing, mut named, mut print) = (Vec::new(), false, String::new());
        if outcome == Outcome::Failed {
            (failing, named) = checks::failing(&self.step.command, &text);
            if !printed.cut {
                print = checks::print(&text);
            }
        }
        // TermOS can have been replaced since, by an update. The check itself
        // can also break the sandbox, but then it has run.
        let nothing_ran = ["bwrap: ", "termos sandbox-exec: "]
            .iter()
            .any(|p| text.starts_with(p));
        if nothing_ran
            && matches!(outcome, Outcome::Failed | Outcome::NotRun(_))
            && let Some(early) = self.does_not_start(runners.after, &cwd, &env)
        {
            outcome = early;
        }
        Done {
            outcome,
            exit: match ran.end {
                End::Exited(code) => code,
                _ => None,
            },
            failing,
            named: named && !printed.cut,
            tail: ran.output.tail,
            log: ran.output.id,
            seconds,
            sandboxed,
            print,
            ..Done::not_run(&self.step, "")
        }
    }

    /// `command` in the sandbox around it: the program with its arguments,
    /// and variables it needs besides.
    fn wrapped(
        &self,
        caps: &Capabilities,
        cwd: &Path,
        command: &str,
    ) -> Result<(Vec<String>, Vars), String> {
        let home = home();
        // With `~/.bashrc` in it, which the user's next shell runs.
        if home
            .as_ref()
            .is_some_and(|h| termos_ai::policy::canonical(h).starts_with(self.top.as_path()))
        {
            return Err(
                "this checkout has your whole home folder in it, and in the sandbox checks may change all of theirs"
                    .into(),
            );
        }
        let (inner, env) = shell_command(command);
        let here = Paths::detect();
        let paths = Paths {
            state_dir: self.policy.state_dir.clone(),
            data_dir: self
                .policy
                .data_dir
                .clone()
                .unwrap_or(here.data_dir.clone()),
            ..here
        };
        let mut hidden = sandbox::hidden(&paths, home.as_deref(), None);
        hidden.extend(self.policy.hide.iter().cloned());
        let spec = Spec {
            workspace: self.top.as_path().to_owned(),
            writable: vec![self.policy.cache.clone()],
            readable: Vec::new(),
            hidden,
            hide_sockets: true,
            network: Network::Local,
            cwd: cwd.to_owned(),
            keep_env: false,
            git_writable: false,
        };
        let helper = self.policy.helper.as_deref();
        let argv = sandbox::wrap(&spec, caps, SandboxMode::Required, helper, &inner)
            .map_err(|e| e.to_string())?;
        if argv == inner {
            return Err("TermOS could not put the sandbox around it".into());
        }
        Ok((argv, env))
    }

    /// What to say of the step when nothing runs in the sandbox here: the
    /// whole command line with a command that does nothing.
    fn does_not_start(
        &self,
        runners: [Runner; 2],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Option<Outcome> {
        let Way::Sandbox(caps) = &*self.way else {
            return None;
        };
        let failed = |why: String| {
            Some(Outcome::NotRun(format!(
                "the sandbox does not start: {why}"
            )))
        };
        // Its output is for nobody else.
        let logs = match tempfile::tempdir() {
            Ok(d) => d,
            Err(e) => return failed(format!("no temporary folder: {e}")),
        };
        for (runner, last) in runners.into_iter().zip([false, true]) {
            let (argv, more) = match self.wrapped(caps, cwd, "exit 0") {
                Ok(all) => all,
                Err(why) => return Some(Outcome::NotRun(why)),
            };
            let env: Vars = env.iter().cloned().chain(more).collect();
            let ran = runner.run(&Run {
                command: "exit 0",
                argv: Some(&argv),
                dir: cwd,
                env: &env,
                limit: Duration::from_secs(60),
                data_dir: self.policy.data_dir.as_deref(),
                logs: &RunLogs::new(logs.path()),
                tail: 3,
                live: None,
            });
            let said = ran.output.tail.join(" / ");
            return match ran.end {
                End::Exited(Some(0)) => None,
                End::Stopped => Some(Outcome::Stopped),
                End::Exited(_) if !last => continue,
                _ if !said.is_empty() => failed(said),
                End::Exited(Some(code)) => failed(format!("exit status {code}")),
                End::TimedOut => failed("it did not end".into()),
                _ => failed("it was ended".into()),
            };
        }
        None
    }

    fn env(&self, cwd: &Path) -> Vars {
        let text = |p: &Path| p.display().to_string();
        let mut env = self.policy.env.clone();
        let mut set = |name: &str, value: String| env.push((name.to_owned(), value));
        // No runner waits for changes or asks something.
        set("CI", "true".into());
        // Their words are read: make, for one, says in the user's language
        // that there is nothing to do.
        set("LANGUAGE", "en".into());
        // Never a folder that checkouts share, whatever the user's settings
        // say: cargo takes the other checkout's test program for this one's,
        // and a broken test passes.
        let target = text(&self.cargo_target(cwd));
        set("CARGO_TARGET_DIR", target.clone());
        set("CARGO_BUILD_BUILD_DIR", target);
        let Way::Sandbox(caps) = &*self.way else {
            return env;
        };
        let cache = |name: &str| text(&self.policy.cache.join(name));
        set("GOCACHE", cache("go"));
        set("npm_config_cache", cache("npm"));
        set("UV_CACHE_DIR", cache("uv"));
        set("ZIG_GLOBAL_CACHE_DIR", cache("zig"));
        // Gradle finds what it has downloaded in the user's own folder, and
        // only reads there.
        let own = std::env::var_os("GRADLE_USER_HOME").map(PathBuf::from);
        let own = own.or_else(|| Some(home()?.join(".gradle")));
        if let Some(own) = &own
            && own.join("caches").is_dir()
        {
            set("GRADLE_RO_DEP_CACHE", text(&own.join("caches")));
        }
        set("GRADLE_USER_HOME", cache("gradle"));
        // TODO(M9b): let the AppContainer read what Gradle, Maven and .NET
        // have downloaded into the user's profile, without their passwords.
        #[cfg(unix)]
        if let Some(own) = &own {
            link_gradles(own, &self.policy.cache.join("gradle"));
        }
        if caps.bwrap.is_some() {
            // Its own; the user's may be a folder it can only read.
            set("TMPDIR", "/tmp".into());
        }
        env
    }

    /// Where cargo builds: in the project's own `target`, as it would by
    /// itself. Where git does not ignore that folder, in the cache: it would
    /// be committed with an agent's work.
    fn cargo_target(&self, cwd: &Path) -> PathBuf {
        let within = cwd
            .ancestors()
            .take_while(|d| d.starts_with(self.top.as_path()));
        let manifests: Vec<&Path> = within.filter(|d| d.join("Cargo.toml").is_file()).collect();
        let is_workspace = |d: &Path| {
            let text = termos_core::project::read_inside(&self.top, &d.join("Cargo.toml"), 1 << 20);
            text.is_some_and(|t| t.lines().any(|l| l.trim_start().starts_with("[workspace")))
        };
        let root = manifests
            .iter()
            .find(|d| is_workspace(d))
            .or(manifests.first())
            .copied()
            .unwrap_or(self.top.as_path());
        let target = root.join("target");
        let ignored = || {
            let mut git = termos_core::git::look(root)?.git;
            // With the slash it is a folder, also before it is there.
            git.args(["check-ignore", "-q", "--", "target/"]);
            let said = termos_core::git::run(git, None).ok()?;
            Some(said.status.success())
        };
        if !self.top.join(".git").exists() || ignored() == Some(true) {
            return target;
        }
        // Another for each checkout.
        let mut name = std::hash::DefaultHasher::new();
        std::hash::Hash::hash(self.top.as_path(), &mut name);
        let name = std::hash::Hasher::finish(&name);
        self.policy.cache.join(format!("target-{name:016x}"))
    }
}

/// The Gradle versions a project's `gradlew` has downloaded, seen from
/// `private`, another folder for Gradle: without the network it could not get
/// them again. The wrapper wants to write a lock beside each, so only the
/// folders above are new and what is in them is linked.
///
/// Only into a folder that is not there yet: a check writes in it, and could
/// have put a link there that leads anywhere.
#[cfg(unix)]
fn link_gradles(own: &Path, private: &Path) {
    if private.symlink_metadata().is_ok() {
        return;
    }
    let folders = |d: &Path| {
        let all = std::fs::read_dir(d).into_iter().flatten().flatten();
        all.map(|e| e.file_name()).collect::<Vec<_>>()
    };
    let dists = Path::new("wrapper/dists");
    for version in folders(&own.join(dists)) {
        for hash in folders(&own.join(dists).join(&version)) {
            let below = dists.join(&version).join(hash);
            let to = private.join(&below);
            if std::fs::create_dir_all(&to).is_err() {
                continue;
            }
            for name in folders(&own.join(&below)) {
                let lock = Path::new(&name)
                    .extension()
                    .is_some_and(|e| e == "lck" || e == "part");
                if !lock {
                    let from = own.join(&below).join(&name);
                    if let Err(e) = std::os::unix::fs::symlink(&from, to.join(&name)) {
                        tracing::warn!("cannot link {}: {e}", from.display());
                    }
                }
            }
        }
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Its whole output, each stream by itself: lines of one get in between
/// those of the other as they come.
#[derive(Default)]
struct Printed {
    of: [String; 2],
    /// It printed more than this.
    cut: bool,
}

/// The most of one stream looked through for failed tests.
const MOST: usize = 8 * 1024 * 1024;

impl Printed {
    fn take(&mut self, stream: Stream, line: &[u8]) {
        let to = &mut self.of[stream as usize];
        if to.len() + line.len() > MOST {
            self.cut = true;
            return;
        }
        to.push_str(&String::from_utf8_lossy(line));
    }

    fn text(&self) -> String {
        self.of.concat()
    }

    /// One line of bubblewrap's, and nothing else: it did not start the
    /// command. (Or that prints just this; then it runs again.)
    fn not_begun(&self) -> bool {
        let text = self.text();
        text.starts_with("bwrap: Can't ") && text.lines().count() == 1
    }
}

#[cfg(test)]
mod tests;
