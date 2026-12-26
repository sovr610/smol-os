// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs a project's command for TermOS itself (D-134): its checks
//! ([`crate::checks`]).
//!
//! - It has a session (Unix) or a job (Windows) of its own, so a time
//!   limit, or the user, stops everything it started. (On Unix not what
//!   makes itself another session, as a daemon does.)
//! - It gets no credentials from TermOS's environment, and no terminal: a
//!   password prompt fails instead of showing up on the user's screen.
//! - It finds mise's tools, as a TermOS pane does.
//! - Its whole output is kept, masked ([`termos_core::runs`]), also what
//!   the project's `.env` files have in them.

use std::io::Read as _;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use termos_core::redact::Redactor;
use termos_core::runs::{Kept, RunLogs, Stream};
use termos_core::secret_env::secret_env_names;

use crate::{leaks, tasks, worktrees};

/// Gets a run's output line by line, as it comes and masked.
pub type Live<'a> = &'a dyn Fn(Stream, &[u8]);

/// What to run.
#[derive(Clone, Copy)]
pub struct Run<'a> {
    /// For a shell; the log names it.
    pub command: &'a str,
    /// What is started instead of the shell: the sandbox around it.
    pub argv: Option<&'a [String]>,
    pub dir: &'a Path,
    /// Set besides what it inherits (a worktree's ports).
    pub env: &'a [(String, String)],
    pub limit: Duration,
    /// TermOS's data folder, where its mise is.
    pub data_dir: Option<&'a Path>,
    /// Where its output is kept.
    pub logs: &'a RunLogs,
    /// How many of its last lines to give back.
    pub tail: usize,
    pub live: Option<Live<'a>>,
}

/// How it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Its exit status; `None`: a signal ended it.
    Exited(Option<i32>),
    TimedOut,
    Stopped,
    /// It could not be started.
    NotStarted,
}

/// A command that has run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub end: End,
    pub output: Kept,
}

impl Ran {
    pub fn passed(&self) -> bool {
        self.end == End::Exited(Some(0))
    }
}

enum Event {
    Output(Stream, Vec<u8>),
    Closed,
    Exited(std::io::Result<ExitStatus>),
    /// Look at the flag.
    Stop,
}

/// Pieces of output waiting to be written. Then a program that prints
/// faster has to wait, instead of filling the memory.
const WAITING: usize = 32;

/// Runs one command, on the thread that calls [`Runner::run`].
#[derive(Debug)]
pub struct Runner {
    tx: mpsc::SyncSender<Event>,
    rx: mpsc::Receiver<Event>,
    stop: Arc<AtomicBool>,
}

/// Stops a [`Runner`]'s command from another thread.
#[derive(Debug, Clone)]
pub struct Stopper(Arc<AtomicBool>, mpsc::SyncSender<Event>);

impl Stopper {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
        // Full: the runner is awake, and looks at the flag each time.
        let _ = self.1.try_send(Event::Stop);
    }
}

impl Default for Runner {
    fn default() -> Self {
        Self::new()
    }
}

/// How long output may still come after the command has ended: something it
/// left in the background can hold it open for ever.
const DRAIN: Duration = Duration::from_secs(2);

impl Runner {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::sync_channel(WAITING);
        Self {
            tx,
            rx,
            stop: Arc::default(),
        }
    }

    pub fn stopper(&self) -> Stopper {
        Stopper(Arc::clone(&self.stop), self.tx.clone())
    }

    pub fn run(self, r: &Run<'_>) -> Ran {
        let mut mask = Redactor::new();
        for (_, value) in leaks::env_values(&main_checkout(r.dir)) {
            mask.add(&value);
        }
        let mut log = r.logs.start(r.command, r.dir, mask);
        let mut show = |stream: Stream, line: &str| {
            if let Some(live) = r.live {
                live(stream, format!("{line}\n").as_bytes());
            }
        };
        if self.stop.load(Ordering::Acquire) {
            return Ran {
                end: End::Stopped,
                output: log.finish("stopped before it began", r.tail),
            };
        }
        let mut group = match Group::spawn(r) {
            Ok(g) => g,
            Err(e) => {
                let why = format!("cannot run it: {e}\n");
                log.write_shown(Stream::Err, why.as_bytes(), &mut show);
                return Ran {
                    end: End::NotStarted,
                    output: log.finish_shown("it was not started", r.tail, &mut show),
                };
            }
        };
        let mut open = 0;
        for (stream, pipe) in group.pipes() {
            open += 1;
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let mut pipe = pipe;
                let mut buf = [0u8; 16 * 1024];
                while let Ok(n @ 1..) = pipe.read(&mut buf) {
                    if tx.send(Event::Output(stream, buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Event::Closed);
            });
        }
        let killer = group.killer();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Event::Exited(group.wait()));
        });
        // Until it ends or is stopped, then until its output has been read.
        let mut deadline = Instant::now() + r.limit;
        let mut end = None;
        let mut exited = false;
        while !(exited && open == 0) {
            // Each time, not only when nothing comes: it may never stop
            // printing.
            let now = Instant::now();
            if end.is_none() {
                let stopped = self.stop.load(Ordering::Acquire);
                if stopped || now >= deadline {
                    end = Some(if stopped { End::Stopped } else { End::TimedOut });
                    killer.stop();
                    deadline = Instant::now() + DRAIN;
                }
            } else if now >= deadline {
                // It has ended; what it left running keeps its output open.
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Event::Output(stream, bytes)) => log.write_shown(stream, &bytes, &mut show),
                Ok(Event::Closed) => open -= 1,
                Ok(Event::Exited(status)) => {
                    exited = true;
                    end.get_or_insert(match status {
                        Ok(s) => End::Exited(s.code()),
                        Err(_) => End::Exited(None),
                    });
                    deadline = Instant::now() + DRAIN;
                }
                Ok(Event::Stop) | Err(_) => {}
            }
        }
        // Nothing it started outlives it.
        killer.stop();
        let end = end.unwrap_or(End::Exited(None));
        let how = match end {
            End::Exited(Some(c)) => format!("exit status {c}"),
            End::Exited(None) => "ended by a signal".to_owned(),
            End::TimedOut => format!("stopped after {} s", r.limit.as_secs()),
            End::Stopped | End::NotStarted => "stopped".to_owned(),
        };
        Ran {
            end,
            output: log.finish_shown(&how, r.tail, &mut show),
        }
    }
}

/// The checkout whose `.env` files say what is secret here.
fn main_checkout(dir: &Path) -> std::path::PathBuf {
    let top = dir
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(dir);
    worktrees::main_checkout(top)
}

type Pipe = Box<dyn std::io::Read + Send>;

/// A command with everything it starts.
struct Group {
    child: std::process::Child,
    #[cfg(windows)]
    job: std::sync::Arc<Option<termos_core::job::Job>>,
}

/// Stops a [`Group`]: asks first, then insists.
struct Killer {
    #[cfg(unix)]
    session: Option<rustix::process::Pid>,
    #[cfg(windows)]
    job: std::sync::Arc<Option<termos_core::job::Job>>,
}

impl Group {
    fn spawn(r: &Run<'_>) -> std::io::Result<Self> {
        let (program, args) = match r.argv.and_then(<[String]>::split_first) {
            Some((program, args)) => (program.clone(), args.to_vec()),
            None => tasks::shell(r.command),
        };
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(r.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in
            secret_env_names(std::env::vars_os().filter_map(|(k, v)| {
                Some((k.into_string().ok()?, v.to_string_lossy().into_owned()))
            }))
        {
            cmd.env_remove(name);
        }
        for name in termos_core::outer_terminal::inherited() {
            cmd.env_remove(name);
        }
        cmd.env_remove("TERMOS_PANE");
        if let Some(path) = r.data_dir.and_then(|d| {
            let get = |k: &str| std::env::var(k).ok();
            crate::mise::pane_path(&get, d, std::env::var_os("PATH").as_ref())
        }) {
            cmd.env("PATH", path);
        }
        cmd.envs(r.env.iter().map(|(k, v)| (k, v)));
        #[cfg(unix)]
        {
            own_session(&mut cmd);
            Ok(Self {
                child: cmd.spawn()?,
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(termos_core::job::CREATE_SUSPENDED);
            let mut child = cmd.spawn()?;
            match termos_core::job::Job::start(child.as_raw_handle(), child.id()) {
                Ok(job) => Ok(Self {
                    child,
                    job: std::sync::Arc::new(job),
                }),
                Err(e) => {
                    let _ = child.kill();
                    Err(e)
                }
            }
        }
    }

    fn pipes(&mut self) -> Vec<(Stream, Pipe)> {
        let out = self.child.stdout.take().map(|p| Box::new(p) as Pipe);
        let err = self.child.stderr.take().map(|p| Box::new(p) as Pipe);
        out.map(|p| (Stream::Out, p))
            .into_iter()
            .chain(err.map(|p| (Stream::Err, p)))
            .collect()
    }

    fn killer(&self) -> Killer {
        Killer {
            #[cfg(unix)]
            session: i32::try_from(self.child.id())
                .ok()
                .and_then(rustix::process::Pid::from_raw),
            #[cfg(windows)]
            job: std::sync::Arc::clone(&self.job),
        }
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.child.wait()
    }
}

/// Starts `cmd` in a session of its own: no controlling terminal, and all
/// it starts can be found by the session, also what makes itself another
/// process group (`timeout`, `set -m`).
#[cfg(unix)]
#[allow(unsafe_code)]
fn own_session(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: between fork and exec it makes one system call, which is
    // async-signal-safe, and allocates nothing.
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid()?;
            Ok(())
        });
    }
}

/// The processes of `session`.
#[cfg(target_os = "linux")]
fn members(session: rustix::process::Pid) -> Vec<rustix::process::Pid> {
    let wanted = session.as_raw_nonzero().get();
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid: i32 = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
            // After the name, which can hold anything: state, parent,
            // group, session.
            let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
            let zombie = fields.next()? == "Z";
            let its: i32 = fields.nth(2)?.parse().ok()?;
            (its == wanted && !zombie).then(|| rustix::process::Pid::from_raw(pid))?
        })
        .collect()
}

/// The processes of `session`.
#[cfg(all(unix, not(target_os = "linux")))]
fn members(session: rustix::process::Pid) -> Vec<rustix::process::Pid> {
    let listed = Command::new("ps").args(["-axo", "pid="]).output();
    let text = listed.map(|o| o.stdout).unwrap_or_default();
    String::from_utf8_lossy(&text)
        .split_whitespace()
        .filter_map(|p| rustix::process::Pid::from_raw(p.parse().ok()?))
        .filter(|p| rustix::process::getsid(Some(*p)).is_ok_and(|s| s == session))
        .collect()
}

impl Killer {
    #[cfg(unix)]
    fn stop(&self) {
        use rustix::process::{Signal, kill_process};
        let Some(session) = self.session else { return };
        let to_all = |signal| {
            let left = members(session);
            for p in &left {
                let _ = kill_process(*p, signal);
            }
            left.is_empty()
        };
        if to_all(Signal::TERM) {
            return;
        }
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(50));
            if members(session).is_empty() {
                return;
            }
        }
        // Again for what they started meanwhile.
        for _ in 0..3 {
            if to_all(Signal::KILL) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    fn stop(&self) {
        if let Some(job) = self.job.as_ref() {
            job.terminate();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn run(dir: &Path, command: &str, limit: Duration) -> Ran {
        let logs = RunLogs::new(&dir.join("state"));
        Runner::new().run(&Run {
            command,
            argv: None,
            live: None,
            dir,
            env: &[("PORT".to_owned(), "20010".to_owned())],
            limit,
            data_dir: None,
            logs: &logs,
            tail: 3,
        })
    }

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn its_status_and_its_output_come_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let r = run(
            dir.path(),
            "echo a; echo b >&2; echo $PORT; read x; exit 3",
            LONG,
        );
        assert_eq!(r.end, End::Exited(Some(3)));
        let mut tail = r.output.tail.clone();
        tail.sort();
        assert_eq!(tail, ["20010", "a", "b"]);
        assert!(r.output.id.is_some());
        assert!(run(dir.path(), "true", LONG).passed());
    }

    #[test]
    fn a_run_that_is_stopped_before_it_begins_starts_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = Runner::new();
        runner.stopper().stop();
        let ran = dir.path().join("ran");
        let r = runner.run(&Run {
            command: "echo x > ran",
            argv: None,
            live: None,
            dir: dir.path(),
            env: &[],
            limit: LONG,
            data_dir: None,
            logs: &RunLogs::new(&dir.path().join("state")),
            tail: 1,
        });
        assert!(r.end == End::Stopped && !ran.exists(), "{r:?}");
    }

    /// The sandbox around it runs; the log says what the user knows. Its
    /// output is seen as it comes.
    #[test]
    fn something_around_the_command_runs_and_its_output_is_seen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let logs = RunLogs::new(&dir.path().join("state"));
        let argv = [
            "/bin/sh",
            "-c",
            "echo around: $0; sleep 0.2; echo e >&2",
            "x",
        ];
        let seen = std::cell::RefCell::new(Vec::new());
        let r = Runner::new().run(&Run {
            command: "make test",
            argv: Some(&argv.map(str::to_owned)),
            dir: dir.path(),
            env: &[],
            limit: LONG,
            data_dir: None,
            logs: &logs,
            tail: 3,
            live: Some(&|stream, bytes| {
                seen.borrow_mut()
                    .push((stream, String::from_utf8_lossy(bytes).into_owned()));
            }),
        });
        assert!(r.passed(), "{r:?}");
        assert_eq!(
            seen.into_inner(),
            [
                (Stream::Out, "around: x\n".to_owned()),
                (Stream::Err, "e\n".to_owned())
            ]
        );
        let log = logs.read(
            r.output.id.as_deref().expect("kept"),
            &termos_core::runs::Query {
                from: Some(1),
                lines: 1,
                search: None,
            },
        );
        assert!(log.expect("read").contains("$ make test   (in "));
    }

    #[test]
    fn the_projects_secrets_are_masked() {
        let dir = tempfile::tempdir().expect("tempdir");
        worktrees::git(dir.path(), &["init", "-q"]).expect("git");
        std::fs::write(dir.path().join(".gitignore"), ".env\n").expect("write");
        std::fs::write(dir.path().join(".env"), "API_KEY=q8w7e6r5t4y3u2\n").expect("write");
        let r = run(dir.path(), "cat .env", LONG);
        assert_eq!(r.output.tail, ["API_KEY=[redacted]"]);
    }

    /// Whether the process whose number is in `file` is gone soon.
    fn gone(file: &Path) -> bool {
        let pid: i32 = std::fs::read_to_string(file)
            .expect("a number")
            .trim()
            .parse()
            .expect("a number");
        let pid = rustix::process::Pid::from_raw(pid).expect("a pid");
        (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            rustix::process::test_kill_process(pid).is_err()
        })
    }

    #[test]
    fn a_time_limit_stops_everything_it_started() {
        let dir = tempfile::tempdir().expect("tempdir");
        let start = Instant::now();
        let r = run(
            dir.path(),
            "sleep 60 & echo $! > pid; echo started; wait",
            Duration::from_secs(1),
        );
        assert_eq!(r.end, End::TimedOut);
        assert_eq!(r.output.tail, ["started"]);
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(gone(&dir.path().join("pid")));
    }

    #[test]
    fn what_it_leaves_running_does_not_hold_it_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let start = Instant::now();
        let r = run(dir.path(), "sleep 60 & echo $! > pid; echo done", LONG);
        assert!(r.passed(), "{r:?}");
        assert!(start.elapsed() < Duration::from_secs(15));
        assert!(gone(&dir.path().join("pid")));
    }

    /// Printing without an end, and a process group of its own.
    #[test]
    fn the_limit_holds_for_whatever_it_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        let start = Instant::now();
        let r = run(
            dir.path(),
            "sh -c 'set -m; sleep 60 & echo $! > pid; wait' & while :; do echo printing on and on; done",
            Duration::from_secs(1),
        );
        assert_eq!(r.end, End::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
        assert!(gone(&dir.path().join("pid")));
        // No terminal of the user's.
        let r = run(
            dir.path(),
            "(echo x > /dev/tty) 2>/dev/null || echo none",
            LONG,
        );
        assert_eq!(r.output.tail, ["none"]);
    }

    #[test]
    fn it_finds_mises_tools() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path().join("data");
        let mise = crate::mise::fetched_path(&data);
        std::fs::create_dir_all(mise.parent().expect("a folder")).expect("mkdir");
        std::fs::write(&mise, "").expect("write");
        let logs = RunLogs::new(&dir.path().join("state"));
        let r = Runner::new().run(&Run {
            command: "echo $PATH",
            argv: None,
            live: None,
            dir: dir.path(),
            env: &[],
            limit: LONG,
            data_dir: Some(&data),
            logs: &logs,
            tail: 1,
        });
        let folder = crate::mise::fetched_dir(&data);
        assert!(
            r.output.tail[0].contains(&folder.display().to_string()),
            "{r:?}"
        );
    }

    #[test]
    fn another_thread_stops_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = Runner::new();
        let stop = runner.stopper();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stop.stop();
        });
        let logs = RunLogs::new(&dir.path().join("state"));
        let r = runner.run(&Run {
            command: "echo on; sleep 60",
            argv: None,
            live: None,
            dir: dir.path(),
            env: &[],
            limit: LONG,
            data_dir: None,
            logs: &logs,
            tail: 3,
        });
        assert_eq!(r.end, End::Stopped);
        assert_eq!(r.output.tail, ["on"]);
    }
}
