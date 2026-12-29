// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the real `termos` binary on a pseudo-terminal and parses its output
//! with an independent emulator (`vt100`), so tests see exactly what a user
//! would.

#![allow(dead_code, unreachable_pub)]

use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

/// Writes an executable script without this process ever holding it open
/// for writing. A child another test thread forks meanwhile could keep
/// such a handle until it execs, and running the script then fails with
/// "Text file busy" (ETXTBSY). A short-lived `sh` writes it instead.
#[cfg(unix)]
pub fn write_script(path: &Path, body: &str) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("sh");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(body.as_bytes()).expect("write");
    }
    assert!(
        child.wait().expect("sh").success(),
        "writing {}",
        path.display()
    );
}

pub const COLS: u16 = 80;
pub const ROWS: u16 = 24;

/// The screen as text, one line per row. (`Screen::contents` joins rows
/// that wrapped, and ConPTY repaints full-width rows that way.)
fn text(screen: &vt100::Screen) -> String {
    let (_, cols) = screen.size();
    screen.rows(0, cols.get()).collect::<Vec<_>>().join("\n")
}

struct Shared {
    parser: vt100::Parser,
    raw: Vec<u8>,
    generation: u64,
    closed: bool,
}

/// What Claude Code says of itself to its hooks: the tests can run in one.
const OF_CLAUDE_CODE: &[&str] = &[
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_KIND",
    "CLAUDE_JOB_DIR",
    "CLAUDE_PID",
    "CLAUDE_PROJECT_DIR",
];

/// An isolated home, config, state and runtime directory. Dropping it
/// stops the server started in it.
pub struct Env {
    dir: tempfile::TempDir,
    /// More environment for every `termos` this runs.
    extra: Vec<(&'static str, PathBuf)>,
    /// A program, with its options, that starts every `termos`.
    around: Vec<String>,
}

impl Env {
    pub fn new(extra_config: &str) -> Arc<Self> {
        Self::with_vars(extra_config, Vec::new())
    }

    /// Like [`Env::new`], with more environment variables.
    pub fn with_vars(extra_config: &str, extra: Vec<(&'static str, PathBuf)>) -> Arc<Self> {
        Self::below(&std::env::temp_dir(), extra_config, extra)
    }

    /// Like [`Env::with_vars`], in a folder of `parent`: the sandbox has a
    /// `/tmp` of its own.
    pub fn below(
        parent: &Path,
        extra_config: &str,
        extra: Vec<(&'static str, PathBuf)>,
    ) -> Arc<Self> {
        let dir = tempfile::tempdir_in(parent).expect("tempdir");
        let cfg = dir.path().join("config").join("termos");
        std::fs::create_dir_all(&cfg).expect("mkdir");
        // The server ignores $SHELL on Windows; name the shell explicitly.
        let shell = if cfg!(windows) {
            "shell = \"cmd.exe\"\n"
        } else {
            ""
        };
        std::fs::write(
            cfg.join("config.toml"),
            format!(
                "{shell}[tutorial]\nshow-on-first-run = false\n[status]\nclock = false\n[ui]\nanimations = false\nstart = \"terminal\"\n{extra_config}\n"
            ),
        )
        .expect("config");
        let around = Vec::new();
        Arc::new(Self { dir, extra, around })
    }

    /// Like [`Env::with_vars`], where TermOS finds no sandbox, whatever this
    /// system has. Linux: a bubblewrap in `bin` that does not start, as with
    /// Ubuntu's AppArmor rules. macOS: `termos` is in a sandbox already, which
    /// refuses nothing but another one.
    #[cfg(unix)]
    pub fn without_sandbox(
        bin: &Path,
        extra_config: &str,
        mut extra: Vec<(&'static str, PathBuf)>,
    ) -> Arc<Self> {
        write_script(
            &bin.join("bwrap"),
            "#!/bin/sh\necho 'bwrap: setting up uid map: Permission denied' >&2\nexit 1\n",
        );
        let path = std::env::var_os("PATH").unwrap_or_default();
        let all = std::iter::once(bin.to_owned()).chain(std::env::split_paths(&path));
        let path = std::env::join_paths(all).expect("PATH");
        extra.push(("PATH", path.into()));
        let mut env = Self::with_vars(extra_config, extra);
        if cfg!(target_os = "macos") {
            let around = ["/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)"];
            Arc::get_mut(&mut env).expect("not shared yet").around =
                around.map(str::to_owned).to_vec();
        }
        env
    }

    /// The program that `termos ARGS` starts here, and what comes before ARGS.
    fn program(&self) -> Vec<String> {
        let mut all = self.around.clone();
        all.push(env!("CARGO_BIN_EXE_termos").to_owned());
        all
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The default server's endpoint (a socket, or a pipe on Windows).
    pub fn socket(&self) -> PathBuf {
        let vars = self.vars();
        termos_core::paths::Paths::from_env(|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        })
        .socket_path("default")
    }

    /// The directories `termos` uses in this environment.
    pub fn paths(&self) -> termos_core::paths::Paths {
        let vars = self.vars();
        termos_core::paths::Paths::from_env(|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        })
    }

    /// Whether the default server's endpoint still exists.
    pub fn server_alive(&self) -> bool {
        termos_core::local::exists(&self.socket())
    }

    pub fn vars(&self) -> Vec<(&'static str, PathBuf)> {
        let d = self.path();
        let mut v = vec![
            ("HOME", d.to_owned()),
            ("XDG_CONFIG_HOME", d.join("config")),
            ("XDG_STATE_HOME", d.join("state")),
            ("XDG_RUNTIME_DIR", d.join("run")),
            ("XDG_DATA_HOME", d.join("data")),
            ("SHELL", "/bin/sh".into()),
            ("TERM", "xterm-256color".into()),
            ("PS1", "$ ".into()),
            // cmd's prompt, `$ ` like the POSIX shell's.
            ("PROMPT", "$$$S".into()),
        ];
        v.extend(self.extra.iter().cloned());
        v
    }

    /// Runs `termos ARGS` without a terminal (`ls`, `msg`, …).
    pub fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.path(), args)
    }

    /// Runs `termos ARGS` in `dir`, without a terminal.
    pub fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.command_in(dir, args).output().expect("spawn termos")
    }

    /// `termos ARGS` in `dir` in this environment, to start.
    pub fn command_in(&self, dir: &Path, args: &[&str]) -> Command {
        let program = self.program();
        let mut cmd = Command::new(&program[0]);
        cmd.args(&program[1..])
            .args(args)
            .current_dir(dir)
            .env_remove("TERMOS")
            .env_remove("TERMOS_PANE")
            .env_remove("TMUX");
        for var in OF_CLAUDE_CODE {
            cmd.env_remove(var);
        }
        for (k, v) in self.vars() {
            cmd.env(k, v);
        }
        cmd
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if self.server_alive() {
            let _ = self.run(&["kill-server"]);
        }
    }
}

pub struct Termos {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    pub child: Box<dyn Child + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
    pub env: Arc<Env>,
}

impl Termos {
    /// Starts `termos` with an isolated config/state/runtime directory and
    /// `/bin/sh` as the shell.
    pub fn start(extra_config: &str) -> Self {
        Self::spawn(Env::new(extra_config), &[])
    }

    /// Starts `termos` in an environment made beforehand.
    pub fn start_in(env: Arc<Env>) -> Self {
        Self::spawn(env, &[])
    }

    /// Another client in the same environment: `termos ARGS` on a new
    /// terminal.
    pub fn client(&self, args: &[&str]) -> Self {
        Self::spawn(Arc::clone(&self.env), args)
    }

    /// Runs `termos ARGS` without a terminal in the same environment.
    pub fn run(&self, args: &[&str]) -> Output {
        self.env.run(args)
    }

    /// `termos ARGS` on a terminal in an environment made beforehand.
    pub fn spawn(env: Arc<Env>, args: &[&str]) -> Self {
        Self::spawn_sized(env, args, (COLS, ROWS))
    }

    /// The same on a terminal of this size.
    pub fn spawn_sized(env: Arc<Env>, args: &[&str], (cols, rows): (u16, u16)) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let program = env.program();
        let mut cmd = CommandBuilder::new(&program[0]);
        cmd.args(&program[1..]);
        cmd.args(args);
        cmd.env_remove("TERMOS");
        cmd.env_remove("TMUX");
        // Run from an SSH session or not, the terminal here is local.
        for var in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            cmd.env_remove(var);
        }
        for var in OF_CLAUDE_CODE {
            cmd.env_remove(var);
        }
        for (k, v) in env.vars() {
            cmd.env(k, v);
        }
        let child = pair.slave.spawn_command(cmd).expect("spawn termos");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(pair.master.take_writer().expect("writer")));
        let nz = |v: u16| NonZeroU16::new(v).expect("non-zero");
        let shared = Arc::new((
            Mutex::new(Shared {
                parser: vt100::Parser::new(nz(rows), nz(cols), 0),
                raw: Vec::new(),
                generation: 0,
                closed: false,
            }),
            Condvar::new(),
        ));
        let (s2, w2) = (Arc::clone(&shared), Arc::clone(&writer));
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let chunk = &buf[..n];
                let (lock, cv) = &*s2;
                let mut cursor = (0, 0);
                if let Ok(mut s) = lock.lock() {
                    s.parser.process(chunk);
                    s.raw.extend_from_slice(chunk);
                    s.generation += 1;
                    cursor = s.parser.screen().cursor_position();
                }
                cv.notify_all();
                // Answer queries like a VT220 would: primary device
                // attributes (crossterm's keyboard-protocol probe), and the
                // cursor position (ConPTY asks when it starts and holds
                // back all output until it gets the answer).
                // Like kitty: graphics, its keyboard protocol, a 10×20 cell
                // and programs' own status, in the order the capability probe
                // asks, DA1 last.
                let mut answer = Vec::new();
                if chunk.windows(7).any(|w| w == b"\x1b_Gi=31") {
                    answer.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                }
                // Kitty keyboard protocol: no flags set yet.
                if chunk.windows(4).any(|w| w == b"\x1b[?u") {
                    answer.extend_from_slice(b"\x1b[?0u");
                }
                if chunk.windows(5).any(|w| w == b"\x1b[16t") {
                    answer.extend_from_slice(b"\x1b[6;20;10t");
                }
                if chunk.windows(9).any(|w| w == b"\x1b]7501;?\x1b") {
                    answer.extend_from_slice(b"\x1b]7501;?:states=idle,working\x1b\\");
                }
                if chunk.windows(3).any(|w| w == b"\x1b[c") {
                    answer.extend_from_slice(b"\x1b[?62;22c");
                }
                if chunk.windows(4).any(|w| w == b"\x1b[6n") {
                    answer.extend(format!("\x1b[{};{}R", cursor.0 + 1, cursor.1 + 1).bytes());
                }
                if !answer.is_empty()
                    && let Ok(mut w) = w2.lock()
                {
                    let _ = w.write_all(&answer);
                    let _ = w.flush();
                }
            }
            let (lock, cv) = &*s2;
            if let Ok(mut s) = lock.lock() {
                s.closed = true;
            }
            cv.notify_all();
        });
        Self {
            shared,
            writer,
            child,
            _master: pair.master,
            env,
        }
    }

    pub fn send(&self, bytes: &[u8]) {
        let mut w = self.writer.lock().expect("writer lock");
        w.write_all(bytes).expect("write to termos");
        w.flush().expect("flush");
    }

    pub fn screen(&self) -> String {
        let (lock, _) = &*self.shared;
        text(lock.lock().expect("lock").parser.screen())
    }

    pub fn generation(&self) -> u64 {
        let (lock, _) = &*self.shared;
        lock.lock().expect("lock").generation
    }

    pub fn raw_output(&self) -> String {
        let (lock, _) = &*self.shared;
        String::from_utf8_lossy(&lock.lock().expect("lock").raw).into_owned()
    }

    /// Waits until `pred(screen)` holds; panics with the screen on timeout.
    pub fn wait_for(&self, what: &str, timeout: Duration, pred: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().expect("lock");
        loop {
            let screen = text(guard.parser.screen());
            if pred(&screen) {
                return screen;
            }
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for {what}; screen:\n{screen}"
            );
            guard = cv.wait_timeout(guard, deadline - now).expect("wait").0;
        }
    }

    /// Waits until the raw output contains `needle`: a program's last words
    /// can still be in the PTY when it has already exited. Panics with the
    /// output on timeout or once the PTY closed without it.
    pub fn wait_output(&self, timeout: Duration, needle: &str) -> String {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().expect("lock");
        loop {
            let raw = String::from_utf8_lossy(&guard.raw).into_owned();
            if raw.contains(needle) {
                return raw;
            }
            let now = Instant::now();
            assert!(
                now < deadline && !guard.closed,
                "{needle:?} never appeared in the output:\n{raw}"
            );
            guard = cv.wait_timeout(guard, deadline - now).expect("wait").0;
        }
    }

    /// Waits until the screen changes after generation `since`; returns the
    /// elapsed time.
    pub fn wait_change(&self, since: u64, timeout: Duration) -> Duration {
        let start = Instant::now();
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().expect("lock");
        while guard.generation == since {
            let left = timeout.saturating_sub(start.elapsed());
            assert!(!left.is_zero(), "no output within {timeout:?}");
            guard = cv.wait_timeout(guard, left).expect("wait").0;
        }
        start.elapsed()
    }

    pub fn wait_ready(&self) {
        self.wait_for("the status line", Duration::from_secs(20), |s| {
            s.lines().last().is_some_and(|l| l.contains("[main]"))
        });
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> portable_pty::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "termos did not exit; screen:\n{}",
                self.screen()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Termos {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}
