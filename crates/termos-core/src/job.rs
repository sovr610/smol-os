// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows: each program TermOS runs and may have to stop (a project's
//! command, an agent CLI) runs in a job object, so stopping it stops everything
//! it started, as its own process group does on Unix (D-107).
//!
//! The CLI is started suspended, put in the job, and only then let run,
//! so not even its first child can start outside the job.

use std::io;
use std::os::windows::io::RawHandle;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

pub use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

/// A handle kept as an integer, so the job can move between tasks.
fn handle(h: usize) -> HANDLE {
    h as HANDLE
}

/// A job holding a CLI and whatever it starts.
pub struct Job(usize);

impl Job {
    /// Puts a process, started with [`CREATE_SUSPENDED`], into a new job,
    /// then lets it run. Without a job (one could not be made) the child
    /// still runs, and stopping it stops only the child: that is logged.
    /// An error means the child could not be let run: the caller stops it.
    #[allow(unsafe_code)]
    pub fn start(process: RawHandle, pid: u32) -> io::Result<Option<Job>> {
        // SAFETY: default security and no name; the handle is checked.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        let job = if job.is_null() {
            tracing::warn!(
                "no job object ({}): stopping it will stop only the program itself",
                io::Error::last_os_error()
            );
            None
        } else {
            let job = Job(job as usize);
            // SAFETY: an open job and the child's open process handle.
            if unsafe { AssignProcessToJobObject(handle(job.0), process as HANDLE) } == 0 {
                tracing::warn!(
                    "cannot put the program in a job ({}): stopping it will stop only the program itself",
                    io::Error::last_os_error()
                );
                None
            } else {
                Some(job)
            }
        };
        resume(pid)?;
        Ok(job)
    }

    /// Lets nothing in the job outlive it: all of it is stopped when `self` is
    /// dropped, and when this process ends, however that happens.
    #[allow(unsafe_code)]
    pub fn ends_with_us(&self) -> io::Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>();
        // SAFETY: the job is open while `self` lives; a structure of the size
        // given.
        let ok = unsafe {
            SetInformationJobObject(
                handle(self.0),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                u32::try_from(size).expect("a small struct"),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Stops every process in the job.
    #[allow(unsafe_code)]
    pub fn terminate(&self) {
        // SAFETY: the job handle is open while `self` lives.
        unsafe { TerminateJobObject(handle(self.0), 1) };
    }
}

impl Drop for Job {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateJobObjectW and is closed once.
        // Without `ends_with_us` closing it stops nothing.
        unsafe { CloseHandle(handle(self.0)) };
    }
}

/// Resumes the threads of process `pid` (a process started suspended has
/// one).
#[allow(unsafe_code)]
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: a snapshot of all threads; the handle is checked and closed
    // below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut entry = THREADENTRY32 {
        dwSize: u32::try_from(std::mem::size_of::<THREADENTRY32>()).expect("a small struct"),
        cntUsage: 0,
        th32ThreadID: 0,
        th32OwnerProcessID: 0,
        tpBasePri: 0,
        tpDeltaPri: 0,
        dwFlags: 0,
    };
    let mut resumed = 0;
    // SAFETY: an open snapshot and an entry whose size field is set.
    let mut more = unsafe { Thread32First(snap, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: only suspend/resume access to a thread of our child.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !thread.is_null() {
                // SAFETY: an open thread handle, closed right after.
                unsafe {
                    if ResumeThread(thread) != u32::MAX {
                        resumed += 1;
                    }
                    CloseHandle(thread);
                }
            }
        }
        // SAFETY: as for Thread32First.
        more = unsafe { Thread32Next(snap, &mut entry) } != 0;
    }
    // SAFETY: the snapshot is open and closed once.
    unsafe { CloseHandle(snap) };
    if resumed == 0 {
        return Err(io::Error::other(
            "cannot let the program run (no thread to resume)",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle as _;
    use std::os::windows::process::CommandExt as _;
    use std::time::Duration;

    /// Runs `outer.cmd`, which starts `inner.cmd` in the background and
    /// exits; `inner.cmd` writes a file after a few seconds. Stopping the
    /// job stops `inner.cmd` too, so the file never appears.
    fn background_survives(stop: Option<fn(Job)>) -> bool {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("outer.cmd"),
            "@start \"\" /b cmd /c inner.cmd\r\n@exit 0\r\n",
        )
        .expect("write");
        std::fs::write(
            dir.path().join("inner.cmd"),
            "@ping -n 4 127.0.0.1 >nul\r\n@echo late> marker.txt\r\n",
        )
        .expect("write");
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.args(["/c", "outer.cmd"])
            .current_dir(dir.path())
            .creation_flags(CREATE_SUSPENDED);
        let mut child = cmd.spawn().expect("spawn");
        let job = Job::start(child.as_raw_handle(), child.id())
            .expect("runs")
            .expect("a job");
        let _ = child.wait();
        if let Some(stop) = stop {
            std::thread::sleep(Duration::from_millis(500));
            stop(job);
        }
        std::thread::sleep(Duration::from_secs(8));
        dir.path().join("marker.txt").exists()
    }

    #[test]
    fn stopping_the_job_stops_what_the_program_started() {
        assert!(
            background_survives(None),
            "the background script should finish when nothing stops it"
        );
        assert!(
            !background_survives(Some(|job| job.terminate())),
            "the background script outlived the job"
        );
        assert!(
            !background_survives(Some(|job| {
                job.ends_with_us().expect("a limit");
                drop(job);
            })),
            "the background script outlived the job's last handle"
        );
    }
}
