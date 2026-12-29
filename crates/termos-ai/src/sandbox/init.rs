// SPDX-License-Identifier: GPL-3.0-or-later
//! TermOS's helper as process 1 of a sandbox (D-167).
//!
//! bubblewrap leaves a process of its own there, which has no filter for
//! system calls ([`super::filter`]). Landlock keeps the command from reaching
//! into it. Where Landlock does not, a debugger makes it ask the kernel for
//! whatever is refused to the command, and `/proc` shows its environment. So the
//! helper takes its place, behind the filter as well.

use std::io;
use std::process::{Child, Command};

use rustix::io::Errno;
use rustix::process::{DumpableBehavior, WaitOptions, set_dumpable_behavior, wait};

use super::Landlock;

/// Whether bubblewrap's own process 1 would be a way around the filter.
/// Around a CLI only Landlock's scopes are there (Linux 6.12), for a command
/// its rules for files, too.
pub(super) fn needed(cli: bool, landlock: Landlock) -> bool {
    match landlock {
        Landlock::Full => false,
        Landlock::Partial => cli,
        Landlock::None => true,
    }
}

/// Starts `cmd` and stays until it is over: with process 1 ends all that it
/// left running. Its exit code, as a shell gives it.
pub(super) fn run(mut cmd: Command) -> io::Result<i32> {
    // Its own environment still has the secrets that `cmd` does not get. This
    // way nobody in the sandbox can read it in `/proc`; `cmd` is not touched.
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    let child = cmd.spawn()?;
    loop {
        // Also for those whose parent is gone: they end up here.
        match wait(WaitOptions::empty()) {
            Ok(Some((pid, status))) if is(&child, pid) => {
                let signal = status.terminating_signal().map(|s| 128 + s);
                return Ok(status.exit_status().or(signal).unwrap_or(1));
            }
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn is(child: &Child, pid: rustix::process::Pid) -> bool {
    u32::try_from(pid.as_raw_nonzero().get()) == Ok(child.id())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use termos_core::config::agents::SandboxMode;

    use super::super::tests::{bubblewrap, spec};
    use super::super::{Capabilities, around, build};
    use super::*;

    #[test]
    fn the_helper_is_process_1_where_landlock_does_not_guard_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = |cli: bool, landlock, helper| {
            let caps = Capabilities {
                landlock,
                ..bubblewrap()
            };
            let cli = cli.then_some(around::Cli { headless: false });
            let line = build(
                &spec(dir.path()),
                &[],
                cli,
                &caps,
                SandboxMode::Auto,
                helper,
                &["x".to_owned()],
            );
            line.expect("wrapped").contains(&"--as-pid-1".to_owned())
        };
        let helper = Some(Path::new("/opt/termos"));
        for (landlock, command, cli) in [
            (Landlock::Full, false, false),
            (Landlock::Partial, false, true),
            (Landlock::None, true, true),
        ] {
            let got = (
                first(false, landlock, helper),
                first(true, landlock, helper),
            );
            assert_eq!(got, (command, cli), "{landlock:?}");
        }
        // The command itself would have to do its work.
        assert!(!first(false, Landlock::None, None));
    }
}
