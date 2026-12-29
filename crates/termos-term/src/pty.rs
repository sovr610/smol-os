// SPDX-License-Identifier: GPL-3.0-or-later
//! Child processes on pseudo-terminals (DECISIONS.md D-025).
//!
//! Each pane gets two threads that sleep in the kernel while idle:
//! - a reader that forwards output chunks to the server over a bounded
//!   channel (backpressure: a flooding child is slowed, not buffered without
//!   limit) and reports the exit status when the program has ended
//!   ([`crate::ending`]);
//! - a writer that delivers input, so a child that stops reading can never
//!   block the desktop.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use termos_core::ids::PaneId;
use termos_core::runs::RunLog;
use tokio::sync::mpsc;

/// What a pane's PTY reports to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    Output(PaneId, Vec<u8>),
    /// The pane's program ended, and all it wrote came before this. Its exit
    /// status, if known: 128 and the signal's number when a signal ended it.
    Exited(PaneId, Option<u32>),
    /// An app pane's background work finished: draw it again. (App panes
    /// have no PTY; their wakeups travel the same way to the desktop.)
    Wake(PaneId),
}

/// How to start a pane's program.
#[derive(Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Extra environment variables (added to the inherited environment).
    pub env: Vec<(String, String)>,
    /// Inherited variables to leave out (an agent's commands do not get
    /// the server's keys or sockets).
    pub env_remove: Vec<String>,
    pub cols: u16,
    pub rows: u16,
}

impl std::fmt::Debug for SpawnSpec {
    // A command and its environment can hold keys (D-017).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnSpec")
            .field("program", &self.program)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

impl SpawnSpec {
    /// A login-less interactive shell (`program` with no arguments).
    pub fn shell(program: impl Into<String>, cols: u16, rows: u16) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            cols,
            rows,
        }
    }
}

/// Output chunks are at most this large.
const READ_CHUNK: usize = 64 * 1024;

/// The PTY master, shared with the Windows waiter thread, which closes it
/// once the child exits.
type SharedMaster = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;

#[cfg(unix)]
use crate::ending::Killer;
/// Ends the program, by a handle that is never another one's.
#[cfg(not(unix))]
type Killer = Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>;

/// How a pane's program takes what is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typing {
    Shown,
    /// By lines, which are not shown: how most programs ask for a password.
    HiddenLines,
    /// Key by key, none shown by the terminal: a shell's prompt, an editor,
    /// and some that ask for a password.
    Keys,
}

/// A running child on a PTY.
pub struct PtyPane {
    id: PaneId,
    master: SharedMaster,
    /// `None`: let go of ([`PtyPane::release`]).
    input: Option<std_mpsc::Sender<Vec<u8>>>,
    killer: Killer,
    pid: Option<u32>,
    /// The last look at the foreground program and until when it is used
    /// again: tabs ask on every frame, and asking the OS costs more here than
    /// reading Linux's /proc.
    #[cfg(any(target_os = "macos", windows))]
    foreground: std::sync::Mutex<Option<(std::time::Instant, os::Foreground)>>,
}

impl std::fmt::Debug for PtyPane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtyPane")
            .field("id", &self.id)
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

fn io_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

impl PtyPane {
    /// Starts `spec` on a new PTY. Output and exit arrive on `events`.
    pub fn spawn(id: PaneId, spec: &SpawnSpec, events: mpsc::Sender<PtyEvent>) -> io::Result<Self> {
        Self::spawn_logged(id, spec, events, None)
    }

    /// The same; `log` gets all it prints too, and is complete when its exit
    /// arrives. Masking takes time: it slows this program, not the server.
    pub fn spawn_logged(
        id: PaneId,
        spec: &SpawnSpec,
        events: mpsc::Sender<PtyEvent>,
        mut log: Option<RunLog>,
    ) -> io::Result<Self> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: spec.rows.max(1),
                cols: spec.cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io_err)?;
        let mut cmd = CommandBuilder::new(&spec.program);
        cmd.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            cmd.cwd(cwd);
        } else if let Ok(cwd) = std::env::current_dir() {
            cmd.cwd(cwd);
        }
        for k in &spec.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        let mut child = pair.slave.spawn_command(cmd).map_err(io_err)?;
        // Close our copy of the slave so EOF arrives when the child exits.
        drop(pair.slave);
        let pid = child.process_id();
        let killer: Killer = Arc::new(Mutex::new(Some(child.clone_killer())));
        let mut reader = pair.master.try_clone_reader().map_err(io_err)?;
        let mut writer = pair.master.take_writer().map_err(io_err)?;
        #[cfg(target_os = "linux")]
        let mut watch = crate::ending::Watch::new(pair.master.as_ref(), pid);
        let master: SharedMaster = Arc::new(Mutex::new(Some(pair.master)));

        // How the reader learns the exit code. On Unix it waits for the
        // child when there is no more to read. A ConPTY keeps its output
        // open until the pseudo-console is closed: a waiter thread waits for
        // the child, then closes it, which ends the output.
        #[cfg(windows)]
        let exit_code = {
            let (tx, rx) = std_mpsc::channel::<Option<u32>>();
            let master = Arc::clone(&master);
            thread::Builder::new()
                .name(format!("pty-wait-{}", id.0))
                .spawn(move || {
                    let code = child.wait().ok().map(|s| s.exit_code());
                    let _ = tx.send(code);
                    if let Ok(mut m) = master.lock() {
                        m.take();
                    }
                })?;
            move || rx.recv().ok().flatten()
        };
        #[cfg(not(windows))]
        let mut exit_code = {
            let killer = Arc::clone(&killer);
            move || crate::ending::status(child.as_mut(), &killer)
        };

        thread::Builder::new()
            .name(format!("pty-read-{}", id.0))
            .spawn(move || {
                let mut buf = vec![0u8; READ_CHUNK];
                loop {
                    #[cfg(target_os = "linux")]
                    if watch.as_mut().is_some_and(|w| !w.has_more()) {
                        break;
                    }
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Some(log) = &mut log {
                                log.write(&buf[..n]);
                            }
                            if events
                                .blocking_send(PtyEvent::Output(id, buf[..n].to_vec()))
                                .is_err()
                            {
                                // The server is gone.
                                return;
                            }
                            #[cfg(target_os = "linux")]
                            if watch.as_mut().is_some_and(|w| !w.took(n)) {
                                break;
                            }
                        }
                    }
                }
                let status = exit_code();
                if let Some(log) = log {
                    let how = status.map_or("exit status unknown".to_owned(), |s| {
                        format!("exit status {s}")
                    });
                    log.finish(&how, 0);
                }
                let _ = events.blocking_send(PtyEvent::Exited(id, status));
            })?;

        let (input, input_rx) = std_mpsc::channel::<Vec<u8>>();
        thread::Builder::new()
            .name(format!("pty-write-{}", id.0))
            .spawn(move || {
                while let Ok(bytes) = input_rx.recv() {
                    if writer
                        .write_all(&bytes)
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            })?;

        Ok(Self {
            id,
            master,
            input: Some(input),
            killer,
            pid,
            #[cfg(any(target_os = "macos", windows))]
            foreground: std::sync::Mutex::new(None),
        })
    }

    pub fn id(&self) -> PaneId {
        self.id
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Queues bytes for the child's input. Never blocks.
    pub fn write(&self, bytes: impl Into<Vec<u8>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            // If the writer thread ended, the child is exiting; drop input.
            let _ = self.input.as_ref().map(|i| i.send(bytes));
        }
    }

    /// Resizes the PTY (the child receives SIGWINCH). A pane whose child
    /// has exited has nothing left to resize.
    /// Resizes the terminal, telling the program the pixel size too when
    /// the cell size is known (image tools size their output by it).
    pub fn resize(
        &self,
        cols: u16,
        rows: u16,
        cell_px: Option<termos_render::caps::PxSize>,
    ) -> io::Result<()> {
        let px = |n: u16, cell: Option<u32>| {
            cell.map_or(0, |c| u16::try_from(u32::from(n) * c).unwrap_or(u16::MAX))
        };
        let master = self
            .master
            .lock()
            .map_err(|_| io_err("pty lock poisoned"))?;
        match master.as_ref() {
            Some(m) => m
                .resize(PtySize {
                    rows: rows.max(1),
                    cols: cols.max(1),
                    pixel_width: px(cols, cell_px.map(|c| c.width)),
                    pixel_height: px(rows, cell_px.map(|c| c.height)),
                })
                .map_err(io_err),
            None => Ok(()),
        }
    }

    /// Ends the pane's program, and as when a terminal is closed also the one
    /// in front: an editor that `git commit` opened would live on unseen.
    pub fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self
            .master
            .lock()
            .ok()
            .and_then(|m| m.as_ref()?.process_group_leader())
            .filter(|g| *g > 1)
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::HUP);
        }
        if let Ok(mut k) = self.killer.lock()
            && let Some(k) = k.as_mut()
        {
            let _ = k.kill();
        }
    }

    /// The program has ended, and the pane stays: lets go of the terminal
    /// and of the process id, which another program can get. What is typed
    /// or asked later goes nowhere.
    pub fn release(&mut self) {
        if let Ok(mut m) = self.master.lock() {
            m.take();
        }
        if let Ok(mut k) = self.killer.lock() {
            k.take();
        }
        self.input = None;
        self.pid = None;
    }

    /// How the program takes what is typed now; `None` where the system does
    /// not say (Windows).
    pub fn typing(&self) -> Option<Typing> {
        #[cfg(unix)]
        {
            use rustix::termios::{LocalModes, tcgetattr};
            let master = self.master.lock().ok()?;
            let tty = crate::ending::with_tty(master.as_ref()?.as_ref(), |fd| tcgetattr(fd).ok());
            let modes = tty.flatten()?.local_modes;
            Some(if modes.contains(LocalModes::ECHO) {
                Typing::Shown
            } else if modes.contains(LocalModes::ICANON) {
                Typing::HiddenLines
            } else {
                Typing::Keys
            })
        }
        #[cfg(not(unix))]
        None
    }

    /// The PID of the PTY's foreground process group leader (the program
    /// the user is interacting with), falling back to the child. Windows
    /// has no foreground process group: always the child.
    pub fn foreground_pid(&self) -> Option<u32> {
        #[cfg(unix)]
        let leader = self
            .master
            .lock()
            .ok()
            .and_then(|m| m.as_ref()?.process_group_leader())
            .and_then(|p| u32::try_from(p).ok());
        #[cfg(not(unix))]
        let leader = None;
        leader.or(self.pid)
    }

    /// The foreground process group, which stays the same while a program
    /// runs, whatever it starts. `None` on Windows, which has none.
    pub fn foreground_group(&self) -> Option<u32> {
        if cfg!(unix) {
            self.foreground_pid()
        } else {
            None
        }
    }

    /// Whether the pane's own program (its shell) has the terminal, as far
    /// as the system says (Unix).
    pub fn own_program_in_front(&self) -> bool {
        self.foreground_pid() == self.pid
    }

    /// Name of the foreground program.
    pub fn foreground_name(&self) -> Option<String> {
        #[cfg(any(target_os = "macos", windows))]
        return self.foreground_info()?.name;
        #[cfg(not(any(target_os = "macos", windows)))]
        proc_comm(self.foreground_pid()?)
    }

    /// The names of the foreground program and of those it runs in the
    /// foreground: behind `sh -c`, or a program that starts another and waits,
    /// [`PtyPane::foreground_name`] says nothing of that one. What one that
    /// `ends` names has started is its own affair, and left out. (Looks at all
    /// processes: not while drawing.)
    pub fn programs_in_front(&self, ends: impl Fn(&str) -> bool) -> Vec<String> {
        let leader = self.foreground_pid();
        leader.map_or_else(Vec::new, |l| in_front(&processes(l), l, &ends))
    }

    /// Working directory of the foreground program, now: the user may have
    /// typed `cd` a moment ago. (Asked for when something is opened, not
    /// while drawing.)
    pub fn foreground_cwd(&self) -> Option<PathBuf> {
        #[cfg(any(target_os = "macos", windows))]
        return self.look_at_foreground()?.cwd;
        #[cfg(not(any(target_os = "macos", windows)))]
        proc_cwd(self.foreground_pid()?)
    }

    /// Where the pane's own program, its shell, is now, with another one in
    /// front (Linux). PowerShell does not tell the system.
    pub fn own_cwd(&self) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            let pid = self.pid?;
            proc_comm(pid).filter(|n| n != "pwsh")?;
            proc_cwd(pid)
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// The command line of the foreground program when it is not the
    /// pane's own program, e.g. `vim notes.md` started from the shell
    /// (`None` at the shell prompt). Nor that of one in a sandbox or a
    /// container: it says what it likes there, and whoever runs it again does
    /// so outside.
    pub fn foreground_command(&self) -> Option<Vec<String>> {
        #[cfg(any(target_os = "macos", windows))]
        {
            let fg = self.foreground_info()?;
            if Some(fg.pid) == self.pid {
                return None;
            }
            fg.argv
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let pid = self.foreground_pid()?;
            if Some(pid) == self.pid {
                return None;
            }
            #[cfg(target_os = "linux")]
            if is_in_a_box(pid) {
                return None;
            }
            // Between fork and exec it is not the user's program yet.
            proc_comm(pid)?;
            proc_cmdline(pid)
        }
    }

    /// The foreground program as the OS reports it.
    #[cfg(any(target_os = "macos", windows))]
    fn look_at_foreground(&self) -> Option<os::Foreground> {
        // macOS: the terminal's foreground process group, as on Linux.
        // Windows has none: the newest program started under the shell.
        #[cfg(target_os = "macos")]
        return self.foreground_pid().and_then(os::describe);
        #[cfg(windows)]
        return self.pid.and_then(os::newest_below);
    }

    /// The foreground program as the OS reports it, looked at most once a
    /// second (no timer: a stale look is replaced when asked for). One that
    /// has just come is looked at again soon: at first it is still a copy of
    /// the shell, with its name.
    #[cfg(any(target_os = "macos", windows))]
    fn foreground_info(&self) -> Option<os::Foreground> {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut cache = self.foreground.lock().ok()?;
        if let Some((until, fg)) = cache.as_ref()
            && now < *until
            // macOS says at once when another one has the terminal.
            && (cfg!(windows) || Some(fg.pid) == self.foreground_pid())
        {
            return Some(fg.clone());
        }
        let fg = self.look_at_foreground();
        // Nothing known yet: looked at again when asked again.
        *cache = fg.clone().map(|f| {
            let known = cache.as_ref().is_some_and(|(_, old)| old.pid == f.pid);
            let good_for = Duration::from_millis(if known { 1000 } else { 100 });
            (now + good_for, f)
        });
        fg
    }
}

/// Whether Microsoft's newer ConPTY sits beside this program, as the
/// Windows zip ships it (D-107). portable-pty then loads it instead of the
/// system's, and the pictures programs print in panes get through; the
/// system's ConPTY drops them.
#[cfg(windows)]
pub fn bundled_conpty() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        .is_some_and(|dir| {
            dir.join("conpty.dll").is_file() && dir.join("OpenConsole.exe").is_file()
        })
}

impl Drop for PtyPane {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A process, as far as it matters for who has a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Process {
    pid: u32,
    parent: u32,
    /// Its process group; Windows has none: 0.
    group: u32,
    name: String,
}

/// [`PtyPane::programs_in_front`]: those in the group of `leader`, and on
/// Windows those below it.
fn in_front(all: &[Process], leader: u32, ends: &dyn Fn(&str) -> bool) -> Vec<String> {
    let by_pid: HashMap<u32, &Process> = all.iter().map(|p| (p.pid, p)).collect();
    // A leader can have ended: its group keeps its number.
    let group = by_pid.get(&leader).map_or(leader, |l| l.group);
    let is_there = |p: &&Process| {
        let mut at = *p;
        // Windows gives numbers anew: parents can go round in a circle.
        for _ in 0..64 {
            if at.pid == leader {
                return true;
            }
            match by_pid.get(&at.parent) {
                Some(up) if up.group == group && ends(&up.name) => return false,
                Some(up) if up.group == group => at = up,
                // The shell's: a pipeline has its first program as leader.
                _ => return group != 0,
            }
        }
        false
    };
    let there = all.iter().filter(|p| p.group == group).filter(is_there);
    there.map(|p| p.name.clone()).collect()
}

#[cfg(target_os = "linux")]
fn processes(_with: u32) -> Vec<Process> {
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter(|e| e.file_name().to_string_lossy().parse::<u32>().is_ok())
        .filter_map(|e| std::fs::read(e.path().join("stat")).ok())
        .filter_map(|stat| parse_stat(&String::from_utf8_lossy(&stat)))
        .collect()
}

/// `/proc/PID/stat`: `PID (NAME) STATE PARENT GROUP …`. The name can hold
/// anything.
#[cfg(target_os = "linux")]
fn parse_stat(stat: &str) -> Option<Process> {
    let (pid, rest) = stat.split_once(" (")?;
    let (name, rest) = rest.rsplit_once(") ")?;
    let mut numbers = rest.split(' ').skip(1).map(str::parse);
    Some(Process {
        pid: pid.parse().ok()?,
        parent: numbers.next()?.ok()?,
        group: numbers.next()?.ok()?,
        name: name.to_owned(),
    })
}

#[cfg(any(target_os = "macos", windows))]
use os::processes;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn processes(_with: u32) -> Vec<Process> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn proc_comm(pid: u32) -> Option<String> {
    let read = |path: &str| {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let name = read(&format!("/proc/{pid}/comm"))?;
    // Between fork and exec the child still carries the name of the thread
    // that spawned it (ours); that is not the program the user started.
    if read("/proc/thread-self/comm").as_deref() == Some(name.as_str()) {
        return None;
    }
    Some(name)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn proc_comm(_pid: u32) -> Option<String> {
    None
}

/// Whether the process `pid` is in a process namespace below ours. What cannot
/// be read counts as that.
#[cfg(target_os = "linux")]
fn is_in_a_box(pid: u32) -> bool {
    let depth = |of: &str| {
        let status = std::fs::read(format!("/proc/{of}/status")).ok()?;
        namespaces(&String::from_utf8_lossy(&status))
    };
    match (depth("self"), depth(&pid.to_string())) {
        (Some(ours), Some(its)) => its > ours,
        // A kernel without namespaces has no such line.
        (None, _) => false,
        (Some(_), None) => true,
    }
}

/// In how many process namespaces a process is, by its `/proc/PID/status`: it
/// has a number in each.
#[cfg(target_os = "linux")]
fn namespaces(status: &str) -> Option<usize> {
    let line = status.lines().find_map(|l| l.strip_prefix("NSpid:"))?;
    Some(line.split_whitespace().count())
}

#[cfg(target_os = "linux")]
fn proc_cmdline(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    (!argv.is_empty()).then_some(argv)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn proc_cmdline(_pid: u32) -> Option<Vec<String>> {
    None
}

#[cfg(target_os = "linux")]
fn proc_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn proc_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

/// The foreground program on macOS and Windows, through `sysinfo` (which
/// asks libproc and sysctl on macOS, and the process list and each
/// process's parameters on Windows).
#[cfg(any(target_os = "macos", windows))]
mod os {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use sysinfo::{Pid, Process, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Foreground {
        pub pid: u32,
        pub name: Option<String>,
        pub cwd: Option<PathBuf>,
        pub argv: Option<Vec<String>>,
    }

    fn details() -> ProcessRefreshKind {
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_cwd(UpdateKind::Always)
    }

    const A_MOMENT: Duration = Duration::from_millis(30);

    /// Its name, without `.exe`.
    fn name(p: &Process) -> String {
        let name = p.name().to_string_lossy();
        match name.len().checked_sub(4) {
            Some(i) if name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".exe") => {
                name[..i].to_owned()
            }
            _ => name.into_owned(),
        }
    }

    /// Every process of this computer, `with` among them if it is still there.
    /// As it was a moment ago at most: a look takes time here, and what is sent
    /// into a pane needs a few, but a program that has just started counts. The
    /// moment begins with the look: on a busy computer it takes longer, and has
    /// a program that started meanwhile as the copy of the shell it was.
    pub(super) fn processes(with: u32) -> Arc<[super::Process]> {
        static LAST: Mutex<Option<(Instant, Arc<[super::Process]>)>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        match &*last {
            Some((at, all)) if at.elapsed() < A_MOMENT && all.iter().any(|p| p.pid == with) => {
                Arc::clone(all)
            }
            _ => {
                let began = Instant::now();
                let mut all = look();
                // `sysinfo` gives nothing at all when many have started while
                // it counted them.
                if all.is_empty() {
                    all = look();
                }
                let all: Arc<[super::Process]> = all.into();
                *last = Some((began, Arc::clone(&all)));
                all
            }
        }
    }

    fn look() -> Vec<super::Process> {
        #[cfg(target_os = "macos")]
        let group = |pid: u32| {
            let pid = rustix::process::Pid::from_raw(i32::try_from(pid).ok()?);
            let group = rustix::process::getpgid(Some(pid?)).ok()?;
            u32::try_from(group.as_raw_nonzero().get()).ok()
        };
        #[cfg(windows)]
        let group = |_| Some(0);
        let Ok(mut sys) = System::new() else {
            return Vec::new();
        };
        let what = ProcessRefreshKind::nothing();
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, what);
        let all = sys.processes().iter();
        all.filter_map(|(pid, p)| {
            Some(super::Process {
                pid: pid.as_u32(),
                parent: p.parent().map_or(0, Pid::as_u32),
                group: group(pid.as_u32())?,
                name: name(p),
            })
        })
        .collect()
    }

    fn foreground(pid: u32, p: &Process) -> Foreground {
        let name = name(p);
        let argv: Vec<String> = p
            .cmd()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        Foreground {
            pid,
            name: (!name.is_empty()).then_some(name),
            cwd: p.cwd().map(std::path::Path::to_path_buf),
            argv: (!argv.is_empty()).then_some(argv),
        }
    }

    /// The process `pid`; `None` between fork and exec, when it is still a
    /// copy of this one and not the program the user started. In the middle
    /// of exec the system tells its file, still ours, but not its arguments.
    #[cfg(target_os = "macos")]
    pub(super) fn describe(pid: u32) -> Option<Foreground> {
        let mut sys = System::new().ok()?;
        let id = Pid::from_u32(pid);
        let own = Pid::from_u32(std::process::id());
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[id, own]), true, details());
        let p = sys.process(id)?;
        let copy = sys
            .process(own)
            .is_some_and(|o| o.name() == p.name() && (p.cmd().is_empty() || o.cmd() == p.cmd()));
        (!copy).then(|| foreground(pid, p))
    }

    /// The newest process below `shell` (not a console host): the
    /// program the user started last, or the shell itself.
    #[cfg(windows)]
    pub(super) fn newest_below(shell: u32) -> Option<Foreground> {
        use std::collections::HashMap;

        let mut sys = System::new().ok()?;
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
        for (pid, p) in sys.processes() {
            if let Some(parent) = p.parent() {
                children.entry(parent).or_default().push(*pid);
            }
        }
        let root = Pid::from_u32(shell);
        let (mut best, mut best_start) = (root, 0);
        let mut stack = vec![root];
        let mut seen = std::collections::HashSet::new();
        while let Some(parent) = stack.pop() {
            for &pid in children.get(&parent).into_iter().flatten() {
                let Some(p) = sys.process(pid) else { continue };
                let name = p.name().to_string_lossy().to_ascii_lowercase();
                if !seen.insert(pid) || name == "conhost.exe" || name == "openconsole.exe" {
                    continue;
                }
                stack.push(pid);
                if p.start_time() >= best_start {
                    (best, best_start) = (pid, p.start_time());
                }
            }
        }
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[best]), false, details());
        sys.process(best).map(|p| foreground(best.as_u32(), p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// (In a sandbox it is tried with bubblewrap, in `termos-cli`.)
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_in_a_box_has_a_number_more() {
        assert_eq!(
            namespaces("Name:\tvim\nNSpid:\t812\t5\nNSpgid:\t1\n"),
            Some(2)
        );
        assert_eq!(namespaces("Name:\tvim\n"), None);
        assert!(!is_in_a_box(std::process::id()));
        assert!(is_in_a_box(u32::MAX), "what is not there is not believed");
    }

    /// Collects output until the program exits. Answers cursor-position
    /// queries the way a terminal would: ConPTY asks one (`CSI 6n`) when it
    /// starts and holds back all output until it gets the answer.
    async fn collect(pane: &PtyPane, rx: &mut mpsc::Receiver<PtyEvent>) -> (Vec<u8>, Option<u32>) {
        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
                Ok(Some(PtyEvent::Output(_, bytes))) => {
                    if bytes.windows(4).any(|w| w == b"\x1b[6n") {
                        pane.write(b"\x1b[1;1R".to_vec());
                    }
                    out.extend(bytes);
                }
                Ok(Some(PtyEvent::Exited(_, code))) => return (out, code),
                Ok(Some(PtyEvent::Wake(_))) => {}
                Ok(None) | Err(_) => {
                    panic!("pty did not exit; got {:?}", String::from_utf8_lossy(&out))
                }
            }
        }
    }

    /// All in a table: no process is started, so it holds for every system.
    #[test]
    fn who_is_in_front_is_told_from_who_started_whom() {
        let on = |table: &[(u32, u32, u32, &str)], leader| -> Vec<String> {
            let all: Vec<Process> = table
                .iter()
                .map(|&(pid, parent, group, name)| Process {
                    pid,
                    parent,
                    group,
                    name: name.to_owned(),
                })
                .collect();
            in_front(&all, leader, &|n| n == "agent")
        };
        let shell = (10, 1, 10, "bash");
        // What the shell left in the background is not in front.
        let at_prompt = [shell, (20, 10, 20, "cli"), (99, 1, 99, "other")];
        assert_eq!(on(&at_prompt, 10), ["bash"]);
        let by_script = [shell, (30, 10, 30, "sh"), (31, 30, 30, "cli")];
        assert_eq!(on(&by_script, 30), ["sh", "cli"]);
        // `cat notes | cli`: beside the leader, and still there after it.
        let piped = [shell, (31, 10, 30, "cli"), (30, 10, 30, "cat")];
        assert_eq!(on(&piped, 30), ["cli", "cat"]);
        assert_eq!(on(&piped[..2], 30), ["cli"]);
        let agents = [
            shell,
            (30, 10, 30, "agent"),
            (31, 30, 30, "sh"),
            (32, 31, 30, "cli"),
        ];
        assert_eq!(on(&agents, 30), ["agent"], "the rest is the agent's");
        // Windows: the shell is all that is known of who is in front.
        let windows = [
            (10, 1, 0, "pwsh"),
            (20, 10, 0, "cli"),
            (21, 20, 0, "termos"),
            (99, 1, 0, "other"),
            // Their parents have ended, and one's number is there again.
            (70, 71, 0, "round"),
            (71, 70, 0, "round"),
        ];
        assert_eq!(on(&windows, 10), ["pwsh", "cli", "termos"]);
        assert!(on(&windows, 11).is_empty(), "it has just ended");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_can_hold_anything() {
        let p = parse_stat("7 (a) b (c) S 3 5 3 34816 5 4194304 96").expect("read");
        assert_eq!(
            (p.pid, p.parent, p.group, p.name.as_str()),
            (7, 3, 5, "a) b (c")
        );
        for bad in ["", "7 (a", "x (a) S 3 5", "7 (a) S 3"] {
            assert_eq!(parse_stat(bad), None, "{bad}");
        }
        let me = std::process::id();
        assert!(processes(me).iter().any(|p| p.pid == me));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_a_program_and_reports_exit() {
        let (tx, mut rx) = mpsc::channel(16);
        let spec = SpawnSpec {
            args: vec![
                "-c".into(),
                "printf 'hi %s' \"$TERMOS_TEST\"; exit 3".into(),
            ],
            env: vec![("TERMOS_TEST".into(), "there".into())],
            env_remove: Vec::new(),
            ..SpawnSpec::shell("/bin/sh", 40, 5)
        };
        let pane = PtyPane::spawn(PaneId(1), &spec, tx).expect("spawn");
        let (out, code) = collect(&pane, &mut rx).await;
        assert!(String::from_utf8_lossy(&out).contains("hi there"));
        assert_eq!(code, Some(3));
    }

    #[cfg(unix)]
    fn sh(script: &str) -> SpawnSpec {
        SpawnSpec {
            args: vec!["-c".into(), script.into()],
            ..SpawnSpec::shell("/bin/sh", 80, 5)
        }
    }

    /// A signal's number is not lost.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_ended_by_a_signal_says_which() {
        let (tx, mut rx) = mpsc::channel(16);
        let pane = PtyPane::spawn(PaneId(1), &sh("kill -TERM $$"), tx).expect("spawn");
        assert_eq!(collect(&pane, &mut rx).await.1, Some(128 + 15));
    }

    /// What it left running holds the terminal, and may even write there.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_programs_own_end_counts() {
        for left in ["sleep 600", "while :; do echo noise; sleep 0.01; done"] {
            let (tx, mut rx) = mpsc::channel(16);
            let script = format!("trap '' HUP; {left} & echo \"left $! here\"; exit 3");
            let pane = PtyPane::spawn(PaneId(1), &sh(&script), tx).expect("spawn");
            let (out, code) = collect(&pane, &mut rx).await;
            let out = String::from_utf8_lossy(&out).into_owned();
            let left = out.split("left ").nth(1).expect("its id");
            let left: i32 = left
                .split(' ')
                .next()
                .and_then(|n| n.parse().ok())
                .expect("a number");
            let left = rustix::process::Pid::from_raw(left).expect("a process");
            let ended = rustix::process::kill_process(left, rustix::process::Signal::KILL);
            assert_eq!(code, Some(3), "{out}");
            // macOS may have ended it with the terminal.
            assert!(ended.is_ok() || cfg!(target_os = "macos"), "{ended:?}");
        }
    }

    /// Also when more comes than the server takes in.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_flood_left_behind_does_not_hide_the_end() {
        let (tx, mut rx) = mpsc::channel(1);
        let script = "trap '' HUP; yes noise & echo \"left $! here\"; exit 3";
        let _pane = PtyPane::spawn(PaneId(1), &sh(script), tx).expect("spawn");
        let (mut out, mut end) = (Vec::new(), None);
        let start = std::time::Instant::now();
        while end.is_none() && start.elapsed() < Duration::from_secs(20) {
            match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
                Ok(Some(PtyEvent::Output(_, b))) => out.extend(b),
                Ok(Some(PtyEvent::Exited(_, code))) => end = Some(code),
                _ => break,
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let out = String::from_utf8_lossy(&out);
        let left = out.split("left ").nth(1).and_then(|s| s.split(' ').next());
        let left: i32 = left.expect("its id").parse().expect("a number");
        let left = rustix::process::Pid::from_raw(left).expect("a process");
        let _ = rustix::process::kill_process(left, rustix::process::Signal::KILL);
        assert_eq!(end, Some(Some(3)));
    }

    /// All a program wrote comes before its end.
    #[cfg(unix)]
    #[tokio::test]
    async fn nothing_written_before_the_end_is_lost() {
        let (tx, mut rx) = mpsc::channel(1);
        let script = "i=0; while [ $i -lt 3000 ]; do echo line$i; i=$((i+1)); done; printf last";
        let pane = PtyPane::spawn(PaneId(1), &sh(script), tx).expect("spawn");
        let (out, code) = collect(&pane, &mut rx).await;
        let out = String::from_utf8_lossy(&out);
        assert!(out.contains("line2999\r\n") && out.ends_with("last"));
        assert_eq!(code, Some(0));
    }

    #[test]
    fn debug_output_has_no_command_and_no_environment() {
        let mut spec = SpawnSpec::shell("sh", 10, 10);
        spec.args = vec!["-c".into(), "login a-secret".into()];
        spec.env = vec![("KEY".into(), "a-secret".into())];
        let debug = format!("{spec:?}");
        assert!(debug.contains("sh") && !debug.contains("secret"), "{debug}");
    }

    /// A pane that stays after its program's end has nothing that could
    /// reach another program.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_released_pane_reaches_nobody() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut pane = PtyPane::spawn(PaneId(1), &sh("exit 0"), tx).expect("spawn");
        assert!(pane.pid().is_some());
        collect(&pane, &mut rx).await;
        assert!(pane.killer.lock().expect("lock").is_none(), "already");
        pane.release();
        assert_eq!((pane.pid(), pane.foreground_pid()), (None, None));
        assert_eq!((pane.foreground_name(), pane.typing()), (None, None));
        pane.write(b"x".to_vec());
        pane.resize(10, 10, None).expect("nothing to resize");
        pane.kill();
    }

    /// How passwords are read, from outside.
    #[cfg(unix)]
    #[tokio::test]
    async fn how_a_program_takes_what_is_typed() {
        for (modes, wanted) in [
            ("sane", Typing::Shown),
            ("-echo", Typing::HiddenLines),
            ("-echo -icanon", Typing::Keys),
        ] {
            let (tx, mut rx) = mpsc::channel(16);
            let script = format!("stty {modes}; echo ready; read -r line");
            let pane = PtyPane::spawn(PaneId(1), &sh(&script), tx).expect("spawn");
            let mut out = Vec::new();
            while !String::from_utf8_lossy(&out).contains("ready") {
                let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await;
                match ev.expect("in time") {
                    Some(PtyEvent::Output(_, b)) => out.extend(b),
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(pane.typing(), Some(wanted), "{modes}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn input_reaches_the_child_and_size_is_applied() {
        let (tx, mut rx) = mpsc::channel(16);
        let spec = SpawnSpec {
            args: vec![
                "-c".into(),
                "read line; stty size; echo \"got:$line\"".into(),
            ],
            ..SpawnSpec::shell("/bin/sh", 50, 7)
        };
        let pane = PtyPane::spawn(PaneId(2), &spec, tx).expect("spawn");
        pane.write(b"hello\r".to_vec());
        let (out, code) = collect(&pane, &mut rx).await;
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("7 50"), "{text:?}");
        assert!(text.contains("got:hello"), "{text:?}");
        assert_eq!(code, Some(0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_the_foreground_command() {
        let (tx, mut rx) = mpsc::channel(64);
        let spec = SpawnSpec::shell("/bin/sh", 40, 5);
        let pane = PtyPane::spawn(PaneId(3), &spec, tx).expect("spawn");
        // Keep the channel drained so the reader never blocks.
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        assert_eq!(pane.foreground_command(), None, "the shell itself");
        pane.write(b"sleep 30\r".to_vec());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            // At first it is a copy of the shell, which macOS shows.
            if let Some(argv) = pane.foreground_command().filter(|a| *a != ["/bin/sh"]) {
                assert_eq!(argv, ["sleep", "30"]);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sleep never became the foreground program"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(pane.foreground_name().as_deref(), Some("sleep"));
        assert!(pane.foreground_cwd().is_some_and(|d| d.is_dir()));
    }

    /// Windows has no foreground process group: the newest program under
    /// the shell is the one shown and restored.
    #[cfg(windows)]
    #[tokio::test]
    async fn reports_the_newest_program_under_the_shell() {
        let (tx, mut rx) = mpsc::channel(64);
        let spec = SpawnSpec::shell("cmd.exe", 60, 5);
        let pane = PtyPane::spawn(PaneId(4), &spec, tx).expect("spawn");
        // Answer ConPTY's cursor query, and keep the channel drained.
        let writer = pane.input.clone().expect("open");
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if let PtyEvent::Output(_, bytes) = ev
                    && bytes.windows(4).any(|w| w == b"\x1b[6n")
                {
                    let _ = writer.send(b"\x1b[1;1R".to_vec());
                }
            }
        });
        pane.write(b"ping -n 60 127.0.0.1\r".to_vec());
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(argv) = pane.foreground_command() {
                assert!(
                    argv.first()
                        .is_some_and(|a| a.to_ascii_lowercase().contains("ping")),
                    "{argv:?}"
                );
                assert!(argv.iter().any(|a| a == "127.0.0.1"), "{argv:?}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "ping never showed up under the shell"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            pane.foreground_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("ping")),
            "{:?}",
            pane.foreground_name()
        );
        assert!(pane.foreground_cwd().is_some_and(|d| d.is_dir()));
    }

    /// The ConPTY shipped beside termos.exe lets programs' pictures
    /// through, Sixel and Kitty alike (D-107). CI puts it beside the test
    /// binaries and sets `TERMOS_BUNDLED_CONPTY`; elsewhere the system's
    /// ConPTY is in use, which drops them, and there is nothing to check.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_bundled_conpty_lets_pictures_through() {
        let required = std::env::var_os("TERMOS_BUNDLED_CONPTY").is_some();
        if !required && !bundled_conpty() {
            return;
        }
        assert!(
            bundled_conpty(),
            "conpty.dll and OpenConsole.exe are not beside the tests"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let sixel = "\x1bPq#0;2;100;0;0#0~~~~~~-\x1b\\";
        let kitty = "\x1b_Gf=24,s=1,v=1;/wAA\x1b\\";
        std::fs::write(
            dir.path().join("pic.txt"),
            format!("{sixel}{kitty}done\r\n"),
        )
        .expect("write");
        let (tx, mut rx) = mpsc::channel(64);
        let spec = SpawnSpec {
            args: vec!["/c".into(), "type pic.txt".into()],
            cwd: Some(dir.path().to_path_buf()),
            ..SpawnSpec::shell("cmd.exe", 40, 5)
        };
        let pane = PtyPane::spawn(PaneId(5), &spec, tx).expect("spawn");
        let (out, _) = collect(&pane, &mut rx).await;
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("done"), "{text:?}");
        assert!(
            text.contains("\x1bPq"),
            "the Sixel picture was dropped: {text:?}"
        );
        assert!(
            text.contains("\x1b_G"),
            "the Kitty picture was dropped: {text:?}"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn conpty_runs_a_program_and_reports_exit() {
        let (tx, mut rx) = mpsc::channel(64);
        let spec = SpawnSpec {
            args: vec!["/c".into(), "echo hi %TERMOS_TEST%& exit 3".into()],
            env: vec![("TERMOS_TEST".into(), "there".into())],
            env_remove: Vec::new(),
            ..SpawnSpec::shell("cmd.exe", 40, 5)
        };
        let pane = PtyPane::spawn(PaneId(11), &spec, tx).expect("spawn");
        let (out, code) = collect(&pane, &mut rx).await;
        assert!(String::from_utf8_lossy(&out).contains("hi there"));
        assert_eq!(code, Some(3));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn conpty_input_reaches_the_child() {
        let (tx, mut rx) = mpsc::channel(64);
        let spec = SpawnSpec {
            args: vec![
                "/v:on".into(),
                "/c".into(),
                "set /p line=& echo got:!line!".into(),
            ],
            ..SpawnSpec::shell("cmd.exe", 50, 7)
        };
        let pane = PtyPane::spawn(PaneId(12), &spec, tx).expect("spawn");
        pane.write(b"hello\r".to_vec());
        let (out, code) = collect(&pane, &mut rx).await;
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("got:hello"), "{text:?}");
        assert_eq!(code, Some(0));
        pane.resize(60, 10, None)
            .expect("resizing after exit is harmless");
    }
}
