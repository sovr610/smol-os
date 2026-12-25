// SPDX-License-Identifier: GPL-3.0-or-later
//! Looking at a git repository nobody vouched for (D-135).
//!
//! Git runs programs that a repository's own settings name, also when it is
//! only asked for the status: a file monitor, a filter for files whose
//! contents it compares, a hook when it writes its index, a transport when
//! an object is missing. Such settings come with a folder from an archive,
//! and an agent can write them.
//!
//! In worktrees TermOS made, `termos_devkit::worktrees` knows the git
//! folder on record and uses that one.

use std::path::Path;
use std::process::{Command, Stdio};

/// `git -C dir` for a command that only reads (`status`, `rev-parse`,
/// `diff --no-ext-diff --no-textconv`), so that nothing in the repository
/// makes it run a program. With `status` and `diff`, pass
/// [`NO_SUBMODULES`]: git looks into a submodule with that one's settings.
///
/// `None` without git, or when the repository's filters cannot be told.
pub fn look(dir: &Path) -> Option<Command> {
    let out = base(dir)
        .args(["config", "--show-scope", "-z", "--name-only"])
        .args(["--get-regexp", r"^filter\."])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let mut git = base(dir);
    match out.status.code() {
        Some(0) => {
            let text = String::from_utf8(out.stdout).ok()?;
            let mut drivers: Vec<&str> = Vec::new();
            let mut parts = text.split('\0');
            while let (Some(scope), Some(name)) = (parts.next(), parts.next()) {
                // The user's own filters (git-lfs) stay.
                if matches!(scope, "system" | "global" | "command") {
                    continue;
                }
                let driver = name.strip_prefix("filter.")?.rsplit_once('.')?.0;
                // `-c` ends the name at the first `=`.
                if driver.contains(['=', '\n']) {
                    return None;
                }
                if !drivers.contains(&driver) {
                    drivers.push(driver);
                }
            }
            for d in drivers {
                for set in ["clean=", "smudge=", "process=", "required=false"] {
                    git.arg("-c").arg(format!("filter.{d}.{set}"));
                }
            }
        }
        // There are none.
        Some(1) => {}
        _ => return None,
    }
    Some(git)
}

/// See [`look`].
pub const NO_SUBMODULES: &str = "--ignore-submodules=dirty";

fn base(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(dir)
        .args(["-c", "core.fsmonitor=false"])
        .args([
            "-c",
            if cfg!(windows) {
                "core.hooksPath=NUL"
            } else {
                "core.hooksPath=/dev/null"
            },
        ])
        // Nothing is written, and nothing fetched.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    c
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// Every way named above, each of which runs with plain `git status`.
    #[test]
    fn nothing_in_the_repository_runs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        let ran = dir.path().join("ran");
        std::fs::create_dir(&repo).expect("mkdir");
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&repo).args(args).output();
            let out = out.expect("git");
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.invalid"]);
        std::fs::write(repo.join("a.txt"), "one\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "x"]);
        std::fs::write(repo.join(".gitattributes"), "*.txt filter=a.b\n").expect("write");
        let program = format!("sh -c 'echo x >> {}; cat'", ran.display());
        git(&["config", "filter.a.b.clean", &program]);
        git(&["config", "filter.a.b.required", "true"]);
        git(&["config", "core.fsmonitor", &program]);
        let hook = repo.join(".git/hooks/post-index-change");
        std::fs::create_dir_all(hook.parent().expect("a folder")).expect("mkdir");
        std::fs::write(&hook, format!("#!/bin/sh\necho x >> {}\n", ran.display())).expect("write");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        // Same size, another time: its contents are compared.
        let touch = |text: &str, secs: u64| {
            std::fs::write(repo.join("a.txt"), text).expect("write");
            let at = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
            let f = std::fs::File::options()
                .write(true)
                .open(repo.join("a.txt"));
            f.expect("open").set_modified(at).expect("time");
        };
        let status = ["status", "--porcelain", NO_SUBMODULES, "-uno"];
        touch("one\n", 10);
        let out = look(&repo)
            .expect("git")
            .args(status)
            .output()
            .expect("git");
        assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
        touch("two\n", 20);
        let out = look(&repo)
            .expect("git")
            .args(status)
            .output()
            .expect("git");
        assert_eq!(String::from_utf8_lossy(&out.stdout), " M a.txt\n");
        assert!(!ran.exists());
        // They do run otherwise.
        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(status)
            .output();
        assert!(ran.exists());

        // A filter whose name cannot be set aside.
        git(&["config", "filter.a=b.clean", &program]);
        assert!(look(&repo).is_none());
    }
}
