// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs a project's command for TermOS itself (D-134): best-of-N's tests,
//! and later the checks after a plan.
//!
//! - It has a process group (Unix) or a job (Windows) of its own, so a time
//!   limit, or the user, stops everything it started.
//! - It gets no credentials from TermOS's environment, and no terminal.
//! - Its whole output is kept, masked ([`termos_core::runs`]), also what
//!   the project's `.env` files have in them.

use std::io::Read as _;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use termos_core::redact::Redactor;
use termos_core::runs::{Kept, RunLogs};
use termos_core::secret_env::secret_env_names;

use crate::{leaks, tasks, worktrees};

/// What to run.
#[derive(Debug, Clone, Copy)]
pub struct Run<'a> {
    /// For a shell.
    pub command: &'a str,
    pub dir: &'a Path,
    /// Set besides what it inherits (a worktree's ports).
    pub env: &'a [(String, String)],
    pub limit: Duration,
    /// Where its output is kept.
    pub logs: &'a RunLogs,
    /// How many of its last lines to give back.
    pub tail: usize,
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

    /// Whether `command` says that it found no tests: pytest and unittest
    /// (Python 3.12 and newer) exit with 5 then, and nothing has failed.
    pub fn no_tests(&self, command: &str) -> bool {
        self.end == End::Exited(Some(5))
            && command
                .split_whitespace()
                .any(|w| w == "pytest" || w == "unittest")
    }
}

enum Event {
    Output(Vec<u8>),
    Closed,
    Exited(std::io::Result<ExitStatus>),
    Stop,
}

/// Runs one command, on the thread that calls [`Runner::run`].
#[derive(Debug)]
pub struct Runner {
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
}

/// Stops a [`Runner`]'s command from another thread.
#[derive(Debug, Clone)]
pub struct Stopper(mpsc::Sender<Event>);

impl Stopper {
    pub fn stop(&self) {
        let _ = self.0.send(Event::Stop);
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
        let (tx, rx) = mpsc::channel();
        Self { tx, rx }
    }

    pub fn stopper(&self) -> Stopper {
        Stopper(self.tx.clone())
    }

    pub fn run(self, r: &Run<'_>) -> Ran {
        let mut mask = Redactor::new();
        for (_, value) in leaks::env_values(&main_checkout(r.dir)) {
            mask.add(&value);
        }
        let mut log = r.logs.start(r.command, r.dir, mask);
        let mut group = match Group::spawn(r) {
            Ok(g) => g,
            Err(e) => {
                log.write(format!("cannot run it: {e}\n").as_bytes());
                return Ran {
                    end: End::NotStarted,
                    output: log.finish("it was not started", r.tail),
                };
            }
        };
        let mut open = 0;
        for pipe in group.pipes() {
            open += 1;
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let mut pipe = pipe;
                let mut buf = [0u8; 16 * 1024];
                while let Ok(n @ 1..) = pipe.read(&mut buf) {
                    if tx.send(Event::Output(buf[..n].to_vec())).is_err() {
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
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Event::Output(bytes)) => log.write(&bytes),
                Ok(Event::Closed) => open -= 1,
                Ok(Event::Exited(status)) => {
                    exited = true;
                    end.get_or_insert(match status {
                        Ok(s) => End::Exited(s.code()),
                        Err(_) => End::Exited(None),
                    });
                    deadline = Instant::now() + DRAIN;
                }
                Ok(Event::Stop) if end.is_none() => {
                    end = Some(End::Stopped);
                    killer.stop();
                    deadline = Instant::now() + DRAIN;
                }
                Ok(Event::Stop) => {}
                Err(_) if end.is_none() => {
                    end = Some(End::TimedOut);
                    killer.stop();
                    deadline = Instant::now() + DRAIN;
                }
                // It has ended; what it left running keeps its output open.
                Err(_) => break,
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
            output: log.finish(&how, r.tail),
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
    job: std::sync::Arc<Option<crate::job::Job>>,
}

/// Stops a [`Group`]: asks first, then insists.
struct Killer {
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
    #[cfg(windows)]
    job: std::sync::Arc<Option<crate::job::Job>>,
}

impl Group {
    fn spawn(r: &Run<'_>) -> std::io::Result<Self> {
        let (program, args) = tasks::shell(r.command);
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
        cmd.env_remove("TERMOS_PANE")
            .envs(r.env.iter().map(|(k, v)| (k, v)));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
            Ok(Self {
                child: cmd.spawn()?,
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle as _;
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(crate::job::CREATE_SUSPENDED);
            let mut child = cmd.spawn()?;
            match crate::job::Job::start(child.as_raw_handle(), child.id()) {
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

    fn pipes(&mut self) -> Vec<Pipe> {
        let out = self.child.stdout.take().map(|p| Box::new(p) as Pipe);
        let err = self.child.stderr.take().map(|p| Box::new(p) as Pipe);
        out.into_iter().chain(err).collect()
    }

    fn killer(&self) -> Killer {
        Killer {
            #[cfg(unix)]
            group: i32::try_from(self.child.id())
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

impl Killer {
    #[cfg(unix)]
    fn stop(&self) {
        use rustix::process::{Signal, kill_process_group, test_kill_process_group};
        let Some(group) = self.group else { return };
        // No such group: nothing of it is left. (Its number is given out
        // again only after millions of processes.)
        if kill_process_group(group, Signal::TERM).is_err() {
            return;
        }
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(50));
            if test_kill_process_group(group).is_err() {
                return;
            }
        }
        let _ = kill_process_group(group, Signal::KILL);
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
            dir,
            env: &[("PORT".to_owned(), "20010".to_owned())],
            limit,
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
        let r = run(dir.path(), "exit 5", LONG);
        assert!(r.no_tests("uv run pytest") && !r.no_tests("make test"));
        assert!(!run(dir.path(), "exit 1", LONG).no_tests("python3 -m pytest"));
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
            dir: dir.path(),
            env: &[],
            limit: LONG,
            logs: &logs,
            tail: 3,
        });
        assert_eq!(r.end, End::Stopped);
        assert_eq!(r.output.tail, ["on"]);
    }
}
