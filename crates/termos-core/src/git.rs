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

use std::io::{Error, ErrorKind, Read as _, Result};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The longest a git command that only looks may take: a named pipe where
/// git expects a file, or a network folder that is gone, never ends.
pub const LIMIT: Duration = Duration::from_secs(120);

/// What a command said ([`run`]).
#[derive(Debug)]
pub struct Said {
    pub out: Vec<u8>,
    /// `out` is only its beginning; the command was ended.
    pub cut: bool,
    /// Its error messages.
    pub err: Vec<u8>,
    pub status: ExitStatus,
}

/// A git that can be ended. On Windows the `git.exe` on the `PATH` only starts
/// the real one, which would go on, and hold its lock on the index: there both
/// are in a job.
struct Child {
    git: std::process::Child,
    #[cfg(windows)]
    job: Option<crate::job::Job>,
}

impl Child {
    #[cfg(not(windows))]
    fn start(c: &mut Command) -> Result<Self> {
        Ok(Self { git: c.spawn()? })
    }

    #[cfg(windows)]
    fn start(c: &mut Command) -> Result<Self> {
        use std::os::windows::io::AsRawHandle as _;
        use std::os::windows::process::CommandExt as _;
        let mut git = c.creation_flags(crate::job::CREATE_SUSPENDED).spawn()?;
        match crate::job::Job::start(git.as_raw_handle(), git.id()) {
            Ok(job) => Ok(Self { git, job }),
            Err(e) => {
                let _ = git.kill();
                Err(e)
            }
        }
    }

    fn end(&mut self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        let _ = self.git.kill();
    }
}

/// Runs a git command that only looks, within [`LIMIT`]; at most `most`
/// bytes of its output.
pub fn run(c: Command, most: Option<u64>) -> Result<Said> {
    run_until(c, most, None)
}

/// [`run`] that ends the command at `until`, when that is sooner: somebody
/// waits for the answer.
pub fn run_until(mut c: Command, most: Option<u64>, until: Option<Instant>) -> Result<Said> {
    let limit = until.map_or(LIMIT, |u| {
        LIMIT.min(u.saturating_duration_since(Instant::now()))
    });
    let mut child = Child::start(c.stdout(Stdio::piped()).stderr(Stdio::piped()))?;
    let (out, err) = (child.git.stdout.take(), child.git.stderr.take());
    let complaint = std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(mut e) = err {
            let _ = e.by_ref().take(16 * 1024).read_to_end(&mut text);
            let _ = std::io::copy(&mut e, &mut std::io::sink());
        }
        text
    });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(o) = out {
            let _ = o
                .take(most.map_or(u64::MAX, |m| m.saturating_add(1)))
                .read_to_end(&mut bytes);
        }
        let _ = tx.send(bytes);
    });
    let Ok(mut out) = rx.recv_timeout(limit) else {
        child.end();
        let _ = child.git.wait();
        return Err(Error::new(
            ErrorKind::TimedOut,
            if limit < LIMIT {
                "git did not answer in time".to_owned()
            } else {
                format!("git took longer than {} minutes", LIMIT.as_secs() / 60)
            },
        ));
    };
    let cut = most.is_some_and(|m| out.len() as u64 > m);
    if cut {
        // It waits to print the rest.
        child.end();
        out.truncate(usize::try_from(most.unwrap_or_default()).unwrap_or(usize::MAX));
    }
    Ok(Said {
        out,
        cut,
        status: child.git.wait()?,
        err: complaint.join().unwrap_or_default(),
    })
}

/// What git has against a folder it cannot be asked about ([`look`]):
/// `bad config line 3 in file .git/config`.
pub fn complaint(dir: &Path) -> Option<String> {
    let mut ask = base(dir);
    ask.args(["rev-parse", "--git-dir"]);
    let said = run(ask, None).ok()?;
    let text = String::from_utf8_lossy(&said.err);
    let line = text.lines().next().filter(|_| !said.status.success())?;
    Some(line.trim_start_matches("fatal: ").trim().to_owned())
}

/// Which git there is: its first two numbers.
pub fn version() -> Option<(u32, u32)> {
    let out = Command::new(crate::programs::git())
        .arg("--version")
        .output()
        .ok()?;
    parse_version(&String::from_utf8_lossy(&out.stdout))
}

/// `git version 2.39.5 (Apple Git-154)`
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split_whitespace().nth(2)?.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Git for looking at a repository ([`look`]).
#[derive(Debug)]
pub struct Look {
    pub git: Command,
    /// The repository has filters of its own (git-crypt, `git lfs install
    /// --local`), which did not run: a file that needs one can look
    /// changed.
    pub filters_aside: bool,
}

/// `git -C dir` for a command that only reads (`status`, `rev-parse`,
/// `diff --no-ext-diff --no-textconv`), so that nothing in the repository
/// makes it run a program. With `status` and `diff`, pass
/// [`NO_SUBMODULES`]: git looks into a submodule with that one's settings.
/// Never for a commit: without its filters a secret file would go in as it
/// is.
///
/// `None` without git, or when the repository's programs cannot be told.
pub fn look(dir: &Path) -> Option<Look> {
    look_until(dir, None)
}

/// [`look`], which gives up at `until`.
pub fn look_until(dir: &Path, until: Option<Instant>) -> Option<Look> {
    let mut ask = base(dir);
    ask.args(["config", "--show-scope", "-z", "--name-only"])
        .args(["--get-regexp", r"^(filter|hook|lfs\.extension)\."]);
    let out = run_until(ask, None, until).ok()?;
    let mut git = base(dir);
    let mut filters: Vec<&str> = Vec::new();
    let mut hooks: Vec<&str> = Vec::new();
    let text = match out.status.code() {
        Some(0) => String::from_utf8(out.out).ok()?,
        // There are none.
        Some(1) => String::new(),
        _ => return None,
    };
    let mut parts = text.split('\0');
    while let (Some(scope), Some(name)) = (parts.next(), parts.next()) {
        // The user's own (git-lfs) stay.
        if matches!(scope, "system" | "global" | "command") {
            continue;
        }
        let (list, rest) = if name.starts_with("lfs.extension.") {
            // A program that git-lfs runs for the user's own filter.
            (&mut filters, "lfs.clean")
        } else if let Some(rest) = name.strip_prefix("filter.") {
            (&mut filters, rest)
        } else {
            // Hooks named in the settings (git 2.54), which
            // `core.hooksPath` does not switch off.
            (&mut hooks, name.strip_prefix("hook.")?)
        };
        // `hook.jobs` is a setting for all of them, and names none.
        let Some((own, _)) = rest.rsplit_once('.') else {
            continue;
        };
        // `-c` ends the name at the first `=`.
        if own.contains(['=', '\n']) {
            return None;
        }
        if !list.contains(&own) {
            list.push(own);
        }
    }
    for f in &filters {
        for set in ["clean=", "smudge=", "process=", "required=false"] {
            git.arg("-c").arg(format!("filter.{f}.{set}"));
        }
    }
    for h in &hooks {
        git.arg("-c").arg(format!("hook.{h}.enabled=false"));
    }
    Some(Look {
        git,
        filters_aside: !filters.is_empty(),
    })
}

/// What git takes from its environment about which repository it is in: a
/// shell that TermOS was started from may have set it.
pub const ENVIRONMENT: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

/// See [`look`].
pub const NO_SUBMODULES: &str = "--ignore-submodules=dirty";

fn base(dir: &Path) -> Command {
    let mut c = Command::new(crate::programs::git());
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
        // A signature is checked with a program the settings can name.
        .args(["-c", "log.showSignature=false"])
        // A folder that only looks like a repository, inside another.
        .args(["-c", "safe.bareRepository=explicit"])
        // Nothing is written, and nothing fetched.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_TERMINAL_PROMPT", "0")
        // `git replace` can show another file than the one there is.
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(Stdio::null());
    for var in ENVIRONMENT {
        c.env_remove(var);
    }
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
            .git
            .args(status)
            .output()
            .expect("git");
        assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
        touch("two\n", 20);
        let out = look(&repo)
            .expect("git")
            .git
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

        let seen = look(&repo).expect("git");
        assert!(seen.filters_aside);

        // A key's signature on a commit, a hook in the settings.
        std::fs::remove_file(&ran).expect("remove");
        git(&["config", "log.showSignature", "true"]);
        git(&["config", "gpg.program", &program]);
        git(&["config", "hook.mine.command", &program]);
        git(&["config", "hook.mine.event", "post-index-change"]);
        let log = ["log", "-1", "--format=%s"];
        let out = look(&repo).expect("git").git.args(log).output();
        assert_eq!(out.expect("git").stdout, b"x\n");
        let args: Vec<_> = look(&repo)
            .expect("git")
            .git
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"hook.mine.enabled=false".to_owned()));
        assert!(!ran.exists());

        // A filter whose name cannot be set aside.
        git(&["config", "filter.a=b.clean", &program]);
        assert!(look(&repo).is_none());
    }

    #[test]
    fn gits_version_is_read() {
        for (text, v) in [
            ("git version 2.25.1", Some((2, 25))),
            ("git version 2.39.5 (Apple Git-154)", Some((2, 39))),
            ("git version 2.47.1.windows.1\n", Some((2, 47))),
            ("something else", None),
        ] {
            assert_eq!(parse_version(text), v, "{text}");
        }
        assert!(version().is_some_and(|v| v >= (2, 26)));
    }

    #[test]
    fn output_is_cut_and_messages_are_kept() {
        let git = |args: &[&str]| {
            let mut c = Command::new("git");
            c.args(args);
            c
        };
        let said = run(git(&["--version"]), Some(3)).expect("git");
        assert_eq!((said.out.as_slice(), said.cut), (&b"git"[..], true));
        let said = run(git(&["--version"]), None).expect("git");
        assert!(said.status.success() && !said.cut && said.out.len() > 5);
        let said = run(git(&["no-such-command"]), None).expect("git");
        assert!(!said.status.success() && !said.err.is_empty());
        // It waits for its standard input, and somebody for the answer.
        let mut c = git(&["hash-object", "--stdin"]);
        c.stdin(Stdio::piped());
        let (begun, soon) = (Instant::now(), Duration::from_millis(100));
        let e = run_until(c, None, Some(begun + soon)).expect_err("too slow");
        assert_eq!(e.kind(), ErrorKind::TimedOut);
        assert!(begun.elapsed() < Duration::from_secs(20));
    }

    /// Git LFS is the user's own filter; a repository can name a program
    /// that it runs.
    #[test]
    fn a_program_named_to_git_lfs_does_not_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output();
            assert!(out.expect("git").status.success(), "{args:?}");
        };
        run(&["init", "-q"]);
        let quiet = look(dir.path()).expect("git");
        assert!(!quiet.filters_aside);
        run(&["config", "hook.jobs", "2"]);
        assert!(look(dir.path()).is_some(), "it names no hook");
        run(&["config", "lfs.extension.mine.clean", "anything"]);
        let got = look(dir.path()).expect("git");
        let args: Vec<_> = got.git.get_args().collect();
        assert!(got.filters_aside);
        assert!(args.contains(&std::ffi::OsStr::new("filter.lfs.clean=")));
    }

    #[test]
    fn a_folder_that_looks_like_a_repository_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bare = dir.path().join("docs");
        let out = Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&bare)
            .output();
        assert!(out.expect("git").status.success());
        let out = look(&bare).map(|mut l| {
            let out = l.git.args(["rev-parse", "--git-dir"]).output();
            out.expect("git").status.success()
        });
        assert_ne!(out, Some(true));
    }
}
