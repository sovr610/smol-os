// SPDX-License-Identifier: GPL-3.0-or-later
//! Agents that outlived TermOS (M12f).
//!
//! When TermOS is killed, a CLI outside of its sandbox works on in its folder.
//! Whoever takes up the plan would be the second one there. So each run of a CLI
//! holds a lock file of the plan, which its whole tree inherits: held by nobody
//! means that nobody is left, whatever has the number of its process by now. What
//! is left is ended first.
//!
//! On Windows the job that the CLI runs in ends with TermOS.

use std::io;
use std::path::{Path, PathBuf};

use crate::kept::Store;

const SUFFIX: &str = "agent";

/// The file of one run; it goes with it.
#[derive(Debug)]
pub struct Mark {
    path: PathBuf,
    #[cfg(unix)]
    file: std::fs::File,
}

impl Drop for Mark {
    fn drop(&mut self) {
        // What it started has been stopped, or may stay.
        let _ = std::fs::remove_file(&self.path);
    }
}

fn is_mark(path: &Path, id: &str) -> bool {
    let name = path.file_name().and_then(|n| n.to_str());
    name.and_then(|n| n.strip_suffix(SUFFIX)?.strip_prefix(id)?.strip_prefix('.'))
        .is_some()
}

impl Mark {
    /// For a run of the plan `id`.
    pub fn new(store: &Store, id: &str) -> io::Result<Self> {
        termos_core::paths::ensure_private_dir(store.dir())?;
        let mut n = [0; 8];
        getrandom::fill(&mut n).map_err(io::Error::other)?;
        let n = u64::from_le_bytes(n);
        let path = store.dir().join(format!("{id}.{n:016x}.{SUFFIX}"));
        #[cfg(unix)]
        {
            let file = std::fs::File::options()
                .create_new(true)
                .write(true)
                .open(&path)?;
            file.lock_shared()?;
            Ok(Self { path, file })
        }
        #[cfg(not(unix))]
        Ok(Self { path })
    }

    /// `cmd` and all that it starts hold it, too.
    #[cfg(unix)]
    #[allow(unsafe_code)]
    pub fn with(&self, cmd: &mut tokio::process::Command) -> io::Result<()> {
        // One of its own, to read: what stands there says whom to end, and is not
        // for an agent to write.
        let file = std::fs::File::open(&self.path)?;
        file.lock_shared()?;
        // SAFETY: between fork and exec it makes one system call, which is
        // async-signal-safe, and allocates nothing.
        unsafe {
            cmd.pre_exec(move || {
                rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty())?;
                Ok(())
            });
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub fn with(&self, _: &mut tokio::process::Command) -> io::Result<()> {
        Ok(())
    }

    /// The process that was started, which leads its own group.
    pub fn is(&self, pid: Option<u32>) {
        #[cfg(unix)]
        if let Some(pid) = pid {
            use std::io::Write as _;
            let _ = (&self.file).write_all(pid.to_string().as_bytes());
        }
        let _ = pid;
    }
}

/// Ends the agents that earlier runs of the plan `id` have left. Waits for them;
/// `Err`: some are still there.
pub fn end(store: &Store, id: &str) -> Result<(), String> {
    let all = std::fs::read_dir(store.dir()).into_iter().flatten();
    for path in all.flatten().map(|e| e.path()) {
        if is_mark(&path, id) {
            end_one(&path)?;
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn end_one(_: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn end_one(path: &Path) -> Result<(), String> {
    use std::time::{Duration, Instant};

    use rustix::process::{Pid, Signal, kill_process_group};

    let Ok(file) = std::fs::File::open(path) else {
        return Ok(());
    };
    let is_free = || {
        let free = !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock));
        let _ = file.unlock();
        free
    };
    if is_free() {
        return Ok(());
    }
    let pid = std::fs::read_to_string(path).unwrap_or_default();
    // Never 0 or 1: those are other groups than one of ours.
    let pid = pid.parse().ok().filter(|p| *p > 1).and_then(Pid::from_raw);
    for signal in [Signal::TERM, Signal::KILL] {
        if let Some(pid) = pid {
            let _ = kill_process_group(pid, signal);
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if is_free() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let who = pid.map(|p| format!(" (process {})", p.as_raw_nonzero()));
    Err(format!(
        "an agent of its last run is still at work{} and does not end",
        who.unwrap_or_default()
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn whoever_is_left_is_ended() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path());
        let mark = Mark::new(&store, "a").expect("mark");
        // What it started holds it as well.
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 600 & sleep 600; wait"]);
        cmd.process_group(0);
        mark.with(&mut cmd).expect("with");
        let mut child = cmd.spawn().expect("sh");
        mark.is(child.id());
        drop(cmd);
        // As if TermOS was killed.
        let path = mark.path.clone();
        let copy = dir.path().join("copy");
        std::fs::hard_link(&path, &copy).expect("link");
        drop(mark);
        std::fs::hard_link(&copy, &path).expect("link");
        end(&store, "b").expect("another plan's");
        assert!(child.try_wait().expect("wait").is_none());
        let s = store.clone();
        let ended = tokio::task::spawn_blocking(move || end(&s, "a"));
        assert!(!child.wait().await.expect("wait").success());
        assert_eq!(ended.await.expect("join"), Ok(()));
        assert!(!path.exists());
        assert_eq!(end(&store, "a"), Ok(()));
    }
}
