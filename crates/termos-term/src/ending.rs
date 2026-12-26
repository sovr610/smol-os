// SPDX-License-Identifier: GPL-3.0-or-later
//! How the end of a pane's program is noticed (Unix).
//!
//! The end of its output is not enough: something it left running can hold
//! the terminal for hours. On Linux the reader also watches the program
//! itself, takes what it had still written, and goes on. macOS takes the
//! terminal from everybody when its program ends, so the output ends there.

use std::os::fd::BorrowedFd;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::process::Child as StdChild;
use std::sync::{Arc, Mutex};

use portable_pty::{Child, ChildKiller, MasterPty};
use rustix::io::Errno;
use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

/// Ends the program. Empty once it has ended: the system may give its
/// process id to another one.
pub(crate) type Killer = Arc<Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>>;

/// Does something with the terminal's own descriptor.
#[allow(unsafe_code)]
pub(crate) fn with_tty<T>(
    master: &dyn MasterPty,
    f: impl FnOnce(BorrowedFd<'_>) -> T,
) -> Option<T> {
    let fd = master.as_raw_fd()?;
    // SAFETY: `master` owns the descriptor, and is borrowed until `f` is
    // done with it.
    Some(f(unsafe { BorrowedFd::borrow_raw(fd) }))
}

/// Waits for the program and gives its exit status: 128 and the signal's
/// number when a signal ended it, as shells say it.
pub(crate) fn status(child: &mut (dyn Child + Send + Sync), killer: &Killer) -> Option<u32> {
    let pid = child
        .process_id()
        .and_then(|p| i32::try_from(p).ok())
        .and_then(Pid::from_raw)?;
    // First without taking it from the system: until then its process id is
    // its own, and it can still be ended.
    let ended = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    while matches!(waitid(WaitId::Pid(pid), ended), Err(Errno::INTR)) {}
    let mut killer = killer.lock().ok()?;
    *killer = None;
    let child: &mut dyn Child = child;
    match child.downcast_mut::<StdChild>() {
        Some(c) => code(c.wait().ok()?),
        None => child.wait().ok().map(|s| s.exit_code()),
    }
}

fn code(status: std::process::ExitStatus) -> Option<u32> {
    use std::os::unix::process::ExitStatusExt as _;
    let code = status.code().or_else(|| status.signal().map(|n| 128 + n))?;
    u32::try_from(code).ok()
}

/// The program and its terminal, watched while its output is read.
#[cfg(target_os = "linux")]
pub(crate) struct Watch {
    tty: OwnedFd,
    program: OwnedFd,
    /// Once the program has ended: how long to wait, and how much to take,
    /// before what others write there is left alone.
    rest: Option<(std::time::Duration, usize)>,
}

#[cfg(target_os = "linux")]
impl Watch {
    /// What the program wrote last is in the terminal's buffer already, or
    /// a moment later.
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(100);
    const LONGEST: std::time::Duration = std::time::Duration::from_millis(500);
    /// More than that buffer holds.
    const MOST: usize = 256 * 1024;

    /// `None` where the system cannot watch a program (Linux before 5.3).
    pub(crate) fn new(master: &dyn MasterPty, pid: Option<u32>) -> Option<Self> {
        let tty = with_tty(master, |fd| fd.try_clone_to_owned().ok()).flatten()?;
        let pid = pid.and_then(|p| i32::try_from(p).ok())?;
        let program =
            rustix::process::pidfd_open(Pid::from_raw(pid)?, rustix::process::PidfdFlags::empty())
                .ok()?;
        Some(Self {
            tty,
            program,
            rest: None,
        })
    }

    /// Waits until there is something to read, or the terminal is closed;
    /// `false`: the program has ended, and all it wrote was read.
    pub(crate) fn has_more(&mut self) -> bool {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        if self.rest.is_none() {
            let mut fds = [
                PollFd::new(&self.tty, PollFlags::IN),
                PollFd::new(&self.program, PollFlags::IN),
            ];
            loop {
                match poll(&mut fds, None) {
                    Ok(_) => break,
                    Err(Errno::INTR) => {}
                    Err(_) => return true,
                }
            }
            if fds[1].revents().is_empty() {
                return true;
            }
            self.rest = Some((Self::LONGEST, Self::MOST));
        }
        let Some((time, _)) = &mut self.rest else {
            return true;
        };
        let pause = (*time).min(Self::PAUSE);
        let wait = Timespec {
            tv_sec: 0,
            tv_nsec: pause.subsec_nanos().into(),
        };
        let started = std::time::Instant::now();
        let ready = poll(&mut [PollFd::new(&self.tty, PollFlags::IN)], Some(&wait));
        *time = time.saturating_sub(started.elapsed());
        ready != Ok(0)
    }

    /// So much was read; `false`: enough, the rest is not the program's.
    pub(crate) fn took(&mut self, bytes: usize) -> bool {
        match &mut self.rest {
            Some((_, left)) => {
                *left = left.saturating_sub(bytes);
                *left > 0
            }
            None => true,
        }
    }
}
