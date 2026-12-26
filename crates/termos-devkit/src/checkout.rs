// SPDX-License-Identifier: GPL-3.0-or-later
//! A checkout git works in (D-139): a worktree TermOS made, or any git
//! folder of the user's, such as the project they have open.
//!
//! - **Looking** ([`Checkout::look`]) runs nothing that a folder's own
//!   settings name and changes nothing in it. It works on a copy of git's
//!   index ([`IndexCopy`]): with the lock on the real one held, an agent's
//!   `git add` fails, and `git diff` takes it whatever it is told.
//! - **The user's own git** ([`Checkout::user_git`]) is for what they
//!   asked for by name: their hooks, filters, editor and terminal.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime};

use termos_core::paths::plain;

use crate::worktrees::{
    self, Hooks, Result, Worktree, WorktreeError, git_at, git_cmd, git_failed, io_err,
    main_checkout, output, succeeds,
};

/// Where git works.
pub trait Checkout: Send + Sync {
    /// Its top folder.
    fn path(&self) -> &Path;

    /// The repository's main checkout (itself, unless it is a worktree).
    fn main(&self) -> &Path;

    /// Its name, for messages.
    fn label(&self) -> String;

    /// Its git folder.
    fn git_dir(&self) -> Result<PathBuf>;

    /// Git for looking, and whether filters of the folder's own were left
    /// out for it.
    fn look(&self) -> Result<(Command, bool)>;

    /// Git in it, never asking on the terminal.
    fn command(&self, hooks: Hooks) -> Result<Command>;

    /// Runs git in it; its standard output, or its error.
    fn git(&self, args: &[&str]) -> Result<String> {
        output(self.command(Hooks::Off)?, args, &[])
    }

    /// Whether git exits successfully (a question, not an action).
    fn git_ok(&self, args: &[&str]) -> bool {
        self.command(Hooks::Off).is_ok_and(|c| succeeds(c, args))
    }

    /// Git with the user's hooks, which find what git by hand gives them. It
    /// is in the folder and does not name it: hooks would find that too, and
    /// one that works in another repository take it for that one's.
    fn plain_git(&self) -> Result<Command>;

    /// Git in it for something the user asked for by name (a commit, a
    /// push): their hooks, editor and terminal.
    fn user_git(&self) -> Result<Command> {
        let mut c = self.plain_git()?;
        c.stdin(Stdio::inherit())
            .env_remove("GIT_TERMINAL_PROMPT")
            .env_remove("GIT_OPTIONAL_LOCKS");
        // The status in the editor's commit message looks into
        // repositories inside.
        if inner_repositories(self).is_ok_and(|i| !i.is_empty()) {
            c.args(["-c", "commit.status=false"]);
        }
        // Where a signing key's passphrase is asked for: here, not where
        // TermOS's server was started.
        #[cfg(unix)]
        if let Ok(tty) = rustix::termios::ttyname(std::io::stdin(), Vec::new()) {
            use std::os::unix::ffi::OsStrExt as _;
            c.env("GPG_TTY", std::ffi::OsStr::from_bytes(tty.to_bytes()));
        }
        Ok(c)
    }
}

/// Runs a git command that only looks; what it printed, at most `most`
/// bytes, and whether that is cut.
pub(crate) fn run_look(c: Command, args: &[&str], most: Option<u64>) -> Result<(Vec<u8>, bool)> {
    run_look_until(c, args, most, None)
}

fn run_look_until(
    mut c: Command,
    args: &[&str],
    most: Option<u64>,
    until: Option<Instant>,
) -> Result<(Vec<u8>, bool)> {
    c.args(args);
    let said = termos_core::git::run_until(c, most, until).map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut => WorktreeError::Invalid(e.to_string()),
        _ => WorktreeError::NoGit(e),
    })?;
    if said.cut || said.status.success() {
        return Ok((said.out, said.cut));
    }
    Err(git_failed(
        args,
        &std::process::Output {
            status: said.status,
            stdout: said.out,
            stderr: said.err,
        },
    ))
}

/// [`run_look`] for text.
pub(crate) fn look_text<C: Checkout + ?Sized>(at: &C, args: &[&str]) -> Result<String> {
    let (out, _) = run_look(at.look()?.0, args, None)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// A copy of git's index, for commands that write one.
#[derive(Debug)]
pub struct IndexCopy {
    dir: tempfile::TempDir,
    /// The real one, when it was copied.
    of: Option<IndexId>,
}

/// Which index it is: its size, time and (Unix) number.
pub(crate) type IndexId = (u64, Option<SystemTime>, u64);

fn id_of(meta: &std::fs::Metadata) -> IndexId {
    #[cfg(unix)]
    let number = std::os::unix::fs::MetadataExt::ino(meta);
    #[cfg(not(unix))]
    let number = 0;
    (meta.len(), meta.modified().ok(), number)
}

/// Makes `to` a copy of the index in `git_dir`, unless it is one of that
/// (`was`); which index that is. All zeros, and no copy, when nothing was
/// staged yet.
pub(crate) fn take_index(git_dir: &Path, was: Option<IndexId>, to: &Path) -> Result<IndexId> {
    let real = git_dir.join("index");
    let mut from = match std::fs::File::open(&real) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(to);
            return Ok((0, None, 0));
        }
        Err(e) => return Err(io_err(&real)(e)),
    };
    let id = id_of(&from.metadata().map_err(io_err(&real))?);
    if was != Some(id) {
        copy_index(&mut from, id.1, to)?;
    }
    Ok(id)
}

/// A folder for passing files that only the user can look into: the names
/// of a project's files are for nobody else on the computer.
pub(crate) fn private_temp(prefix: &str) -> Result<tempfile::TempDir> {
    let mut new = tempfile::Builder::new();
    new.prefix(prefix);
    #[cfg(unix)]
    new.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    new.tempdir().map_err(|e| io_err(&std::env::temp_dir())(e))
}

impl IndexCopy {
    /// An empty one, in a folder of its own that goes with it.
    pub fn new() -> Result<Self> {
        Ok(Self {
            dir: private_temp("termos-index-")?,
            of: None,
        })
    }

    /// The file, for `GIT_INDEX_FILE`.
    pub fn file(&self) -> PathBuf {
        self.dir.path().join("index")
    }

    /// Copies the index in `git_dir`, unless that is done and it is still
    /// the same (`false`).
    pub fn take(&mut self, git_dir: &Path) -> Result<bool> {
        let id = take_index(git_dir, self.of, &self.file())?;
        // None was staged yet: whatever this knew is of another one.
        let new = self.of != Some(id) || id.1.is_none();
        self.of = Some(id);
        Ok(new)
    }

    /// Which file the copy is by now. Git writes it anew when it has looked
    /// into a file again, also when that is what it was.
    pub(crate) fn id(&self) -> Option<IndexId> {
        std::fs::metadata(self.file()).ok().map(|m| id_of(&m))
    }
}

/// Writes a copy of the index `from`, whole or not at all: git may be
/// reading the last one.
pub(crate) fn copy_index(
    from: &mut std::fs::File,
    time: Option<SystemTime>,
    to: &Path,
) -> Result<()> {
    let new = to.with_extension("new");
    let copied = std::fs::File::create(&new).and_then(|mut f| {
        std::io::copy(from, &mut f)?;
        // Git looks into a file that is as new as its index: a copy with a
        // later time would hide a change.
        if let Some(t) = time {
            f.set_modified(t)?;
        }
        drop(f);
        std::fs::rename(&new, to)
    });
    copied.map_err(io_err(to))
}

/// The repositories inside a checkout that its index records (submodules,
/// or a repository somebody made there), with the commit recorded for
/// each.
pub(crate) fn inner_repositories<C: Checkout + ?Sized>(at: &C) -> Result<Vec<(String, String)>> {
    let list = at.git(&["ls-files", "-s", "-z"])?;
    Ok(list
        .split('\0')
        .filter_map(|l| l.strip_prefix("160000 "))
        .filter_map(|l| {
            let (meta, path) = l.split_once('\t')?;
            Some((path.to_owned(), meta.split(' ').next()?.to_owned()))
        })
        .collect())
}

impl Checkout for Worktree {
    fn path(&self) -> &Path {
        &self.path
    }
    fn main(&self) -> &Path {
        &self.repo
    }
    fn label(&self) -> String {
        self.name.clone()
    }
    fn git_dir(&self) -> Result<PathBuf> {
        Worktree::git_dir(self)
    }
    fn command(&self, hooks: Hooks) -> Result<Command> {
        let mut c = git_cmd(&self.path, hooks);
        c.arg("--git-dir")
            .arg(Worktree::git_dir(self)?)
            .arg("--work-tree")
            .arg(&self.path);
        Ok(c)
    }
    fn plain_git(&self) -> Result<Command> {
        let mut c = git_cmd(&self.path, Hooks::On);
        c.arg("--git-dir").arg(Worktree::git_dir(self)?);
        Ok(c)
    }
    /// Its settings are the user's repository's, by the git folder on
    /// record: their filters run.
    fn look(&self) -> Result<(Command, bool)> {
        let mut c = self.command(Hooks::Off)?;
        c.env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "none")
            .env("GIT_NO_REPLACE_OBJECTS", "1");
        Ok((c, false))
    }
}

/// A checkout of the user's own: any git folder that is not a worktree
/// TermOS made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    top: PathBuf,
    main: PathBuf,
    git_dir: PathBuf,
}

impl Own {
    /// The checkout `dir` is in.
    pub fn find(dir: &Path) -> Result<Self> {
        Self::find_until(dir, None)
    }

    /// [`Self::find`] for somebody who waits no longer than that.
    pub fn find_until(dir: &Path, until: Option<Instant>) -> Result<Self> {
        let not = |why: &str| {
            WorktreeError::NotARepo(format!("{} is not in a git checkout{why}", dir.display()))
        };
        if !dir.is_dir() {
            return Err(WorktreeError::NotARepo(format!(
                "there is no folder {}",
                dir.display()
            )));
        }
        let git = termos_core::git::look_until(dir, until)
            .ok_or_else(|| match termos_core::git::version() {
                _ if until.is_some_and(|u| Instant::now() >= u) => {
                    WorktreeError::Invalid("git did not answer in time".into())
                }
                None => not(": git is missing"),
                Some(v) if v < (2, 26) => not(": this needs git 2.26 or newer"),
                Some(_) => not(&match termos_core::git::complaint(dir) {
                    Some(why) => format!(" ({why})"),
                    None => ": its settings name programs that TermOS cannot leave out".into(),
                }),
            })?
            .git;
        let args = ["rev-parse", "--show-toplevel", "--absolute-git-dir"];
        let (said, _) = run_look_until(git, &args, None, until).map_err(|e| match e {
            WorktreeError::Git { message, .. } => not(&format!(" ({message})")),
            other => other,
        })?;
        let said = String::from_utf8_lossy(&said);
        let mut lines = said.lines().map(PathBuf::from);
        let (Some(top), Some(git_dir)) = (lines.next(), lines.next()) else {
            return Err(not(""));
        };
        let top = worktrees::canonical(&top);
        // `core.worktree` can name a folder elsewhere.
        if !worktrees::canonical(dir).starts_with(&top) {
            return Err(not(&format!(
                ": its settings say that its files are in {}",
                top.display()
            )));
        }
        Ok(Self {
            main: plain(main_checkout(&top)),
            top: plain(top),
            git_dir,
        })
    }

    /// The git folder that all worktrees of its repository share, as git
    /// finds it.
    pub(crate) fn common_dir(&self) -> PathBuf {
        let shared = worktrees::read_small(&self.git_dir.join("commondir"));
        plain(worktrees::canonical(&match shared {
            Some(c) => self.git_dir.join(c.trim()),
            None => self.git_dir.clone(),
        }))
    }
}

impl Checkout for Own {
    fn path(&self) -> &Path {
        &self.top
    }
    fn main(&self) -> &Path {
        &self.main
    }
    fn label(&self) -> String {
        self.top.file_name().map_or_else(
            || self.top.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    }
    fn git_dir(&self) -> Result<PathBuf> {
        Ok(self.git_dir.clone())
    }
    fn command(&self, hooks: Hooks) -> Result<Command> {
        Ok(git_at(&self.main, &self.top, hooks))
    }
    fn plain_git(&self) -> Result<Command> {
        let mut c = git_cmd(&self.top, Hooks::On);
        if let Some(dir) = worktrees::linked_git_dir(&self.main, &self.top) {
            c.arg("--git-dir").arg(dir);
        }
        Ok(c)
    }
    fn look(&self) -> Result<(Command, bool)> {
        let l = termos_core::git::look(&self.top).ok_or_else(|| {
            WorktreeError::Invalid(
                "git cannot be asked here: this repository names programs in a way TermOS cannot leave out".into(),
            )
        })?;
        Ok((l.git, l.filters_aside))
    }
}

/// Where a checkout stands: the commit and the branch it is on, a merge
/// begun there, and what is staged. A commit is of what the user was asked about only while this
/// stays the same.
#[derive(Clone, PartialEq, Eq)]
pub struct Position {
    /// Empty before the first commit.
    head: String,
    /// Empty on no branch.
    branch: String,
    /// See [`unfinished`]. A commit concludes a merge, also with a tree that
    /// does not have what it brought.
    during: Option<&'static str>,
    /// `git ls-files -s -z`.
    staged: Vec<u8>,
}

impl std::fmt::Debug for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Position")
            .field("head", &self.head)
            .field("branch", &self.branch)
            .finish_non_exhaustive()
    }
}

impl Position {
    pub fn of(at: &Own) -> Result<Self> {
        Self::with_index(at, None)
    }

    /// With what the index in `file` holds.
    fn with_index(at: &Own, file: Option<&Path>) -> Result<Self> {
        // Git says no when there is none; without an answer it is not known.
        let say = |args: &[&str]| -> Result<String> {
            let mut c = at.look()?.0;
            apart(&mut c);
            c.args(args);
            let said = termos_core::git::run(c, None).map_err(WorktreeError::NoGit)?;
            match said.status.code() {
                Some(0) => Ok(String::from_utf8_lossy(&said.out).trim().to_owned()),
                Some(_) => Ok(String::new()),
                None => Err(WorktreeError::Invalid("git was ended".into())),
            }
        };
        let mut c = at.command(Hooks::Off)?;
        apart(&mut c);
        if let Some(f) = file {
            c.env("GIT_INDEX_FILE", f);
        }
        Ok(Self {
            head: say(&["rev-parse", "--verify", "--quiet", "HEAD"])?,
            branch: say(&["symbolic-ref", "--quiet", "HEAD"])?,
            during: unfinished(at),
            staged: run_look(c, &["ls-files", "-s", "-z"], None)?.0,
        })
    }

    /// The commit it is on; empty before the first.
    pub fn head(&self) -> &str {
        &self.head
    }

    /// What git is in the middle of there ([`unfinished`]).
    pub fn during(&self) -> Option<&'static str> {
        self.during
    }

    /// Whether the checkout is on another commit or branch than `other`.
    fn elsewhere(&self, other: &Self) -> bool {
        (&self.head, &self.branch, self.during) != (&other.head, &other.branch, other.during)
    }

    /// The first commit made here since.
    pub fn next_commit(&self, at: &Own) -> Option<Made> {
        let since = format!("{}..HEAD", self.head);
        let mut args = vec!["log", "--reverse", "--format=%H %h %s"];
        if self.head.is_empty() {
            args.push("HEAD");
        } else {
            args.extend(["--ancestry-path", &since]);
        }
        let list = look_text(at, &args).ok()?;
        let mut cols = list.lines().next()?.splitn(3, ' ');
        Some(Made {
            id: cols.next()?.to_owned(),
            short: cols.next()?.to_owned(),
            subject: cols.next().unwrap_or_default().to_owned(),
        })
    }
}

/// A commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Made {
    pub id: String,
    pub short: String,
    pub subject: String,
}

/// In a process group of its own: a Ctrl-C on the terminal, or a second one,
/// is not for it.
fn apart(c: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(c, 0);
    #[cfg(not(unix))]
    let _ = c;
}

/// Everything in the user's checkout, staged in a copy of git's index. It
/// becomes the checkout's own when the user has agreed ([`Self::install`]),
/// so that git commits as it always does; when no commit comes of it, the
/// old one goes back ([`Self::put_back`]).
///
/// Whatever interrupts this leaves files staged at worst, as `git add -A`
/// does. (A commit from an index of its own would leave the checkout's
/// behind, and the next commit there would undo it.)
#[derive(Debug)]
pub struct Staging<'a> {
    at: &'a Own,
    index: IndexCopy,
    /// The checkout's own as it was (`None`: it had none).
    old: Option<PathBuf>,
    before: Position,
    /// What was staged when it became the checkout's.
    installed: Vec<u8>,
}

impl<'a> Staging<'a> {
    /// A copy of what is staged; `None` when the checkout is not at
    /// `before` any more.
    pub fn new(at: &'a Own, before: &Position) -> Result<Option<Self>> {
        let mut index = IndexCopy::new()?;
        index.take(&at.git_dir)?;
        let file = index.file();
        let now = Position::with_index(at, Some(&file))?;
        if now != *before {
            return Ok(None);
        }
        let old = file.with_file_name("old");
        let old = match std::fs::File::open(&file) {
            Ok(mut from) => {
                let time = from.metadata().and_then(|m| m.modified()).ok();
                copy_index(&mut from, time, &old)?;
                Some(old)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_err(&file)(e)),
        };
        Ok(Some(Self {
            at,
            index,
            old,
            before: now,
            installed: Vec::new(),
        }))
    }

    /// Makes it the checkout's index, unless somebody committed, staged or
    /// switched branches there since (`false`).
    pub fn install(&mut self) -> Result<bool> {
        let lock = IndexLock::take(&self.at.git_dir)?;
        if Position::of(self.at)? != self.before {
            return Ok(false);
        }
        let file = self.index.file();
        self.installed = Position::with_index(self.at, Some(&file))?.staged;
        lock.replace(Some(&file))?;
        Ok(true)
    }

    /// Puts the old index back when there was no commit; `false` when
    /// something else happened there meanwhile: then it all stays staged.
    pub fn put_back(self) -> Result<bool> {
        let lock = IndexLock::take(&self.at.git_dir)?;
        // A Ctrl-C held down can end the git that is asked, as it starts:
        // before it is in a group of its own ([`apart`]).
        let mut now = Position::of(self.at);
        for _ in 0..20 {
            if now.is_ok() {
                break;
            }
            std::thread::sleep(IndexLock::AGAIN);
            now = Position::of(self.at);
        }
        let now = now?;
        if now.elsewhere(&self.before) || now.staged != self.installed {
            return Ok(false);
        }
        lock.replace(self.old.as_deref())?;
        Ok(true)
    }
}

/// Git's own lock on a checkout's index: a file beside it, which becomes
/// the new index. Nobody else's git changes the index while it is there.
#[derive(Debug)]
struct IndexLock {
    index: PathBuf,
    file: Option<std::fs::File>,
}

impl IndexLock {
    /// The longest to wait for another git that has it.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    const AGAIN: std::time::Duration = std::time::Duration::from_millis(50);

    fn take(git_dir: &Path) -> Result<Self> {
        let index = git_dir.join("index");
        // Git replaces what a link leads to, not the link.
        let index = std::fs::canonicalize(&index).unwrap_or(index);
        let path = Self::path(&index);
        let until = std::time::Instant::now() + Self::WAIT;
        loop {
            match std::fs::File::create_new(&path) {
                Ok(file) => {
                    return Ok(Self {
                        index,
                        file: Some(file),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if std::time::Instant::now() >= until {
                        return Err(WorktreeError::Invalid(format!(
                            "another git is at work here ({} is there): try again when it is done",
                            path.display()
                        )));
                    }
                }
                Err(e) => return Err(io_err(&path)(e)),
            }
            std::thread::sleep(Self::AGAIN);
        }
    }

    fn path(index: &Path) -> PathBuf {
        let mut name = index.as_os_str().to_owned();
        name.push(".lock");
        name.into()
    }

    /// The index becomes a copy of `from` (`None`: there is none), with its
    /// time, by which git knows which files it has to look into.
    fn replace(mut self, from: Option<&Path>) -> Result<()> {
        let path = Self::path(&self.index);
        let Some(from) = from else {
            return match std::fs::remove_file(&self.index) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io_err(&self.index)(e)),
                _ => Ok(()),
            };
        };
        let mut write = || -> std::io::Result<()> {
            let mut from = std::fs::File::open(from)?;
            let time = from.metadata()?.modified()?;
            let Some(mut to) = self.file.take() else {
                return Ok(());
            };
            std::io::copy(&mut from, &mut to)?;
            // For who else may use the repository.
            if let Ok(m) = std::fs::metadata(&self.index) {
                to.set_permissions(m.permissions())?;
            }
            to.set_modified(time)?;
            drop(to);
            let until = std::time::Instant::now() + Self::WAIT;
            loop {
                match std::fs::rename(&path, &self.index) {
                    // Windows: somebody reads it just now.
                    Err(e)
                        if cfg!(windows)
                            && e.kind() == std::io::ErrorKind::PermissionDenied
                            && std::time::Instant::now() < until =>
                    {
                        std::thread::sleep(Self::AGAIN);
                    }
                    other => return other,
                }
            }
        };
        let done = write();
        if done.is_err() {
            let _ = std::fs::remove_file(&path);
        }
        done.map_err(io_err(&self.index))
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        // Windows does not remove an open file.
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(Self::path(&self.index));
        }
    }
}

/// Runs git with `input`.
pub(crate) fn feed(mut c: Command, args: &[&str], input: Vec<u8>) -> Result<()> {
    let mut child = c
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(WorktreeError::NoGit)?;
    if let Some(mut stdin) = child.stdin.take() {
        // When it fails, git's message says why.
        let _ = stdin.write_all(&input);
    }
    let out = child.wait_with_output().map_err(WorktreeError::NoGit)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(git_failed(args, &out))
    }
}

impl Checkout for Staging<'_> {
    fn path(&self) -> &Path {
        self.at.path()
    }
    fn main(&self) -> &Path {
        self.at.main()
    }
    fn label(&self) -> String {
        self.at.label()
    }
    fn git_dir(&self) -> Result<PathBuf> {
        self.at.git_dir()
    }
    fn plain_git(&self) -> Result<Command> {
        let mut c = self.at.plain_git()?;
        c.env("GIT_INDEX_FILE", self.index.file());
        Ok(c)
    }
    fn command(&self, hooks: Hooks) -> Result<Command> {
        let mut c = self.at.command(hooks)?;
        c.env("GIT_INDEX_FILE", self.index.file());
        Ok(c)
    }
    fn look(&self) -> Result<(Command, bool)> {
        let (mut c, aside) = self.at.look()?;
        c.env("GIT_INDEX_FILE", self.index.file());
        Ok((c, aside))
    }
}

/// What git is in the middle of, in words, when it is: a commit then means
/// something else than usual.
pub fn unfinished<C: Checkout + ?Sized>(at: &C) -> Option<&'static str> {
    let dir = at.git_dir().ok()?;
    [
        ("rebase-merge", "a rebase"),
        ("rebase-apply", "a rebase"),
        ("MERGE_HEAD", "a merge"),
        ("CHERRY_PICK_HEAD", "a cherry-pick"),
        ("REVERT_HEAD", "a revert"),
    ]
    .into_iter()
    .find(|(name, _)| dir.join(name).exists())
    .map(|(_, what)| what)
}

/// The branch to compare `branch` (`None`: detached) with when the user
/// names none: the one its pull request goes to, the one it follows, the
/// one its remote calls the default, or this repository's `main`. Of the
/// branch here and the remote's, the one that leaves fewer commits: the
/// other is behind. (One that leaves none has them all: merged, but not
/// pushed.) Nothing is fetched. `None`: there is nothing to compare with.
pub fn base_of<C: Checkout + ?Sized>(at: &C, branch: Option<&str>) -> Option<String> {
    let refs = look_text(
        at,
        &[
            "for-each-ref",
            "--format=%(refname) %(symref)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .ok()?;
    let refs: Vec<(&str, &str)> = refs.lines().filter_map(|l| l.split_once(' ')).collect();
    let setting = |name: &str| {
        look_text(at, &["config", "--get", name])
            .map(|v| v.trim().to_owned())
            .unwrap_or_default()
    };
    let of_branch = |key: &str| {
        branch
            .map(|b| setting(&format!("branch.{b}.{key}")))
            .unwrap_or_default()
    };
    let known = Known {
        branch,
        // As `gh pr create` keeps it.
        merges_into: of_branch("gh-merge-base"),
        remote: of_branch("remote"),
        follows: of_branch("merge"),
        default: setting("init.defaultBranch"),
    };
    candidates(&refs, &known)
        .into_iter()
        .filter_map(|name| {
            let own = look_text(at, &["rev-list", "--count", &format!("{name}..HEAD"), "--"])
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()?;
            Some((own, name))
        })
        // The first of those that leave as few.
        .min_by_key(|(own, _)| (*own == 0, *own))
        .map(|(_, name)| {
            let short = name
                .strip_prefix("refs/heads/")
                .or_else(|| name.strip_prefix("refs/remotes/"));
            short.unwrap_or(&name).to_owned()
        })
}

/// What the settings say about a branch; empty: nothing.
#[derive(Debug, Default)]
struct Known<'a> {
    branch: Option<&'a str>,
    merges_into: String,
    remote: String,
    /// `refs/heads/…` on its remote.
    follows: String,
    default: String,
}

/// The branches [`base_of`] chooses from, by their full names.
fn candidates(refs: &[(&str, &str)], known: &Known<'_>) -> Vec<String> {
    let has = |full: &str| refs.iter().any(|(r, _)| *r == full);
    let remotes: Vec<&str> = [known.remote.as_str(), "origin", "upstream"]
        .into_iter()
        .filter(|r| !r.is_empty())
        .collect();
    // The branch called `name` here, and on the first remote that has it.
    let called = |name: &str| -> Vec<String> {
        let here = format!("refs/heads/{name}");
        let there = remotes
            .iter()
            .map(|r| format!("refs/remotes/{r}/{name}"))
            .find(|r| has(r));
        (known.branch != Some(name) && has(&here))
            .then_some(here)
            .into_iter()
            .chain(there)
            .collect()
    };
    let follows = known
        .follows
        .strip_prefix("refs/heads/")
        .filter(|f| known.branch != Some(f));
    let heads = remotes.iter().filter_map(|r| {
        let head = format!("refs/remotes/{r}/HEAD");
        let (_, to) = refs.iter().find(|(r, _)| *r == head)?;
        to.strip_prefix(&format!("refs/remotes/{r}/"))
    });
    Some(known.merges_into.as_str())
        .into_iter()
        .chain(follows)
        .chain(heads)
        .chain([known.default.as_str(), "main", "master", "trunk", "develop"])
        .filter(|n| !n.is_empty())
        .map(called)
        .find(|c| !c.is_empty())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_base_is_where_the_branch_goes() {
        let c = |refs: &[(&str, &str)], k: Known<'_>| -> Vec<String> {
            candidates(refs, &k)
                .into_iter()
                .map(|r| r.replacen("refs/", "", 1))
                .collect()
        };
        let on = |branch| Known {
            branch,
            default: "main".into(),
            ..Known::default()
        };
        let cloned = [
            ("refs/heads/main", ""),
            ("refs/heads/fix", ""),
            ("refs/heads/next", ""),
            ("refs/remotes/origin/HEAD", "refs/remotes/origin/main"),
            ("refs/remotes/origin/main", ""),
            ("refs/remotes/origin/fix", ""),
        ];
        let both = ["heads/main", "remotes/origin/main"];
        assert_eq!(c(&cloned, on(Some("fix"))), both);
        assert_eq!(c(&cloned, on(None)), both);
        // On that branch itself: what is not pushed.
        assert_eq!(c(&cloned, on(Some("main"))), ["remotes/origin/main"]);
        // Its pull request goes elsewhere; it follows another branch. The
        // one of its own name on the remote says nothing.
        let k = Known {
            merges_into: "next".into(),
            ..on(Some("fix"))
        };
        assert_eq!(c(&cloned, k), ["heads/next"]);
        let follows = |to: &str| Known {
            follows: format!("refs/heads/{to}"),
            remote: "origin".into(),
            ..on(Some("fix"))
        };
        assert_eq!(c(&cloned, follows("next")), ["heads/next"]);
        assert_eq!(c(&cloned, follows("fix")), both);
        assert_eq!(c(&cloned, follows("gone")), both);
        // A remote that says nothing, or names a branch that is gone.
        let made = [
            ("refs/heads/master", ""),
            ("refs/heads/x", ""),
            ("refs/remotes/origin/HEAD", "refs/remotes/origin/old"),
        ];
        assert_eq!(c(&made, on(Some("x"))), ["heads/master"]);
        assert!(c(&made, on(Some("master"))).is_empty());
        let fork = [
            ("refs/remotes/me/HEAD", "refs/remotes/me/dev"),
            ("refs/remotes/me/dev", ""),
            ("refs/remotes/origin/HEAD", "refs/remotes/origin/main"),
            ("refs/remotes/origin/main", ""),
        ];
        let k = |remote: &str| Known {
            remote: remote.into(),
            ..on(Some("x"))
        };
        assert_eq!(c(&fork, k("me")), ["remotes/me/dev"]);
        assert_eq!(c(&fork, k(".")), ["remotes/origin/main"]);
    }

    /// The checkout's git, committing as the user's.
    fn commit(own: &Own, message: &str) -> bool {
        let done = own
            .user_git()
            .expect("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["commit", "-q", "-m", message])
            .status();
        done.expect("git").success()
    }

    fn all_staged<'a>(own: &'a Own, before: &Position) -> Staging<'a> {
        let staging = Staging::new(own, before).expect("a copy").expect("no move");
        worktrees::stage_all(&staging).expect("staged");
        staging
    }

    /// Everything is staged apart; the checkout's index follows when the
    /// user agreed, and goes back when there was no commit.
    #[test]
    fn a_commit_of_everything_leaves_no_trace_until_it_is_made() {
        use crate::changes::tests::{repo, run, write};
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        let listed = || run(&top, &["status", "--porcelain"]);
        write(&top, "a.txt", "staged\n");
        run(&top, &["add", "a.txt"]);
        write(&top, "a.txt", "staged\nand not\n");
        write(&top, "new", "x\n");
        // Only meant to be added, an empty file too.
        write(&top, "empty", "");
        run(&top, &["add", "-N", "empty"]);
        std::fs::remove_file(top.join("src/old.rs")).expect("remove");
        let before = listed();
        let here = Position::of(&own).expect("a position");
        let mut staging = all_staged(&own, &here);
        assert!(worktrees::has_staged(&staging));
        assert_eq!(listed(), before);
        assert!(staging.install().expect("installed"));
        assert_ne!(listed(), before);
        // The hook refused, or the editor was closed.
        assert!(staging.put_back().expect("put back"));
        assert_eq!(listed(), before);
        assert_eq!(Position::of(&own).expect("a position"), here);
        // Committed; what was written later stays out.
        let mut staging = all_staged(&own, &here);
        write(&top, "later", "y\n");
        assert!(staging.install().expect("installed"));
        assert!(commit(&own, "all"));
        assert_eq!(listed(), "?? later\n");
        assert_eq!(run(&top, &["show", "HEAD:a.txt"]), "staged\nand not\n");
        assert_eq!(run(&top, &["ls-files"]), "a.txt\nempty\nnew\n");
        assert_eq!(here.next_commit(&own).expect("a commit").subject, "all");
        // Nothing to go back to: there is a commit.
        assert!(!staging.put_back().expect("asked"));
        assert_eq!(listed(), "?? later\n");
    }

    /// An agent works in the same folder: what it does while the user
    /// thinks is never undone.
    #[test]
    fn what_an_agent_did_meanwhile_stops_it() {
        use crate::changes::tests::{repo, run, write};
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        let staged_file = |name: &str| {
            write(&top, name, "theirs\n");
            run(&top, &["add", name]);
        };
        let committed = |name: &str| {
            staged_file(name);
            run(&top, &["commit", "-q", "-m", "theirs"]);
        };
        let switched = |name: &str| {
            run(&top, &["switch", "-q", "-c", name]);
        };
        // It changes no file and no staged one: only git's note says so.
        let merging = |_: &str| {
            let other = run(&top, &["rev-parse", "HEAD~1"]);
            std::fs::write(top.join(".git/MERGE_HEAD"), other).expect("write");
        };
        for (i, does) in [
            &staged_file as &dyn Fn(&str),
            &committed as &dyn Fn(&str),
            &switched as &dyn Fn(&str),
            &merging as &dyn Fn(&str),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("n{i}");
            write(&top, "a.txt", &format!("mine {i}\n"));
            // Before it is staged apart, and before it is installed.
            let here = Position::of(&own).expect("a position");
            let mut staging = all_staged(&own, &here);
            does(&name);
            assert!(!staging.install().expect("asked"));
            assert!(Staging::new(&own, &here).expect("asked").is_none());
            drop(staging);
            // After: it all stays as it is then.
            let _ = std::fs::remove_file(top.join(".git/MERGE_HEAD"));
            let here = Position::of(&own).expect("a position");
            let mut staging = all_staged(&own, &here);
            assert!(staging.install().expect("installed"));
            does(&format!("{name}-after"));
            let now = Position::of(&own).expect("a position");
            assert!(!staging.put_back().expect("asked"));
            assert_eq!(Position::of(&own).expect("a position"), now);
        }
        assert!(!top.join(".git/index.lock").exists());
    }

    #[test]
    fn a_first_commit_of_everything() {
        use crate::changes::tests::{run, write};
        let dir = tempfile::tempdir().expect("tempdir");
        run(dir.path(), &["init", "-q"]);
        write(dir.path(), "new", "x\n");
        let own = Own::find(dir.path()).expect("a checkout");
        let here = Position::of(&own).expect("a position");
        let mut staging = all_staged(&own, &here);
        assert_eq!(run(dir.path(), &["status", "--porcelain"]), "?? new\n");
        assert!(staging.install().expect("installed"));
        assert_eq!(run(dir.path(), &["status", "--porcelain"]), "A  new\n");
        assert!(staging.put_back().expect("put back"));
        assert_eq!(run(dir.path(), &["status", "--porcelain"]), "?? new\n");
        let mut staging = all_staged(&own, &here);
        assert!(staging.install().expect("installed"));
        assert!(commit(&own, "first"));
        assert_eq!(run(dir.path(), &["status", "--porcelain"]), "");
        assert_eq!(here.next_commit(&own).expect("a commit").subject, "first");
    }

    /// What is outside the folders of a sparse checkout, and there all the
    /// same, is listed and committed; what is not there is not deleted.
    #[test]
    fn a_sparse_checkout_is_committed_as_listed() {
        use crate::changes::tests::{repo, run, write};
        let (_dir, own) = repo();
        let top = own.path().to_owned();
        std::fs::create_dir_all(top.join("y")).expect("mkdir");
        std::fs::create_dir_all(top.join("x")).expect("mkdir");
        for f in ["x/one", "x/two", "y/three"] {
            write(&top, f, "1\n");
        }
        run(&top, &["add", "-A"]);
        run(&top, &["commit", "-qm", "more"]);
        run(&top, &["sparse-checkout", "set", "src"]);
        assert!(!top.join("x").exists());
        std::fs::create_dir_all(top.join("x")).expect("mkdir");
        write(&top, "x/one", "changed\n");
        write(&top, "x/new", "new\n");
        let c = crate::changes::look(
            &own,
            &crate::changes::Since::LastCommit,
            &mut crate::changes::Cache::default(),
        )
        .expect("a look");
        let listed: Vec<&str> = c.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(listed, ["x/new", "x/one"]);
        let here = Position::of(&own).expect("a position");
        let staging = all_staged(&own, &here);
        let staged = crate::changes::staged(&staging).expect("listed");
        assert!(!crate::changes::beyond(&c, &staged), "{staged:?}");
        assert!(
            crate::changes::missing(&c, &staged).is_empty(),
            "{staged:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_of_the_index_is_for_the_user_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let copy = IndexCopy::new().expect("a folder");
        let dir = copy.file().parent().map(Path::to_owned).expect("a folder");
        let mode = std::fs::metadata(dir).expect("there").permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// Another git has the index: waited for, not taken from it.
    #[test]
    fn the_index_is_not_taken_from_another_git() {
        use crate::changes::tests::{repo, write};
        let (_dir, own) = repo();
        write(own.path(), "a.txt", "mine\n");
        let lock = own.path().join(".git/index.lock");
        let here = Position::of(&own).expect("a position");
        let mut staging = all_staged(&own, &here);
        std::fs::write(&lock, "").expect("write");
        let gone = {
            let lock = lock.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                assert!(lock.exists());
                std::fs::remove_file(lock).expect("remove");
            })
        };
        assert!(staging.install().expect("installed"));
        gone.join().expect("the other git");
        assert!(!lock.exists());
    }

    /// A pipe where git keeps a small file never ends.
    #[cfg(unix)]
    #[test]
    fn a_pipe_among_gits_files_is_not_waited_for() {
        use crate::changes::tests::{repo, run, write};
        let (dir, own) = repo();
        let main = own.path().to_owned();
        let linked = dir.path().join("linked");
        let to = linked.display().to_string();
        run(&main, &["worktree", "add", "-q", &to]);
        std::fs::create_dir(main.join(".git/worktrees/x")).expect("mkdir");
        let pipe = main.join(".git/worktrees/x/gitdir");
        let made = Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("mkfifo").success());
        write(&linked, "a.txt", "mine\n");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let own = Own::find(&linked).expect("a checkout");
            let here = Position::of(&own).expect("a position");
            tx.send((own.main().to_owned(), here.branch))
        });
        let (from, branch) = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("it does not wait");
        assert!(worktrees::same_path(&from, &main));
        assert_eq!(branch, "refs/heads/linked");
    }

    /// What an archive can bring along runs when its folder is reviewed
    /// neither by looking nor by finding it.
    #[cfg(unix)]
    #[test]
    fn a_review_runs_nothing_of_the_folders_own() {
        use crate::changes::tests::{repo, run, write};
        use crate::changes::{Cache, Since, file_diff, generated, look};
        let (dir, own) = repo();
        let top = own.path().to_owned();
        let ran = dir.path().join("ran");
        let program = format!("sh -c 'echo x >> {}; cat'", ran.display());
        run(&top, &["switch", "-q", "-c", "x"]);
        write(&top, ".git/info/attributes", "*.txt filter=x diff=x\n");
        for (name, value) in [
            ("filter.x.clean", program.as_str()),
            ("filter.x.process", &program),
            ("filter.x.required", "true"),
            ("diff.x.textconv", &program),
            ("diff.x.command", &program),
            ("diff.external", &program),
            ("core.fsmonitor", &program),
            ("core.pager", &program),
            ("log.showSignature", "true"),
            ("gpg.program", &program),
        ] {
            run(&top, &["config", name, value]);
        }
        write(&top, "a.txt", "one\nTWO\nthree\n");
        for since in [Since::LastCommit, Since::Branch("main".into())] {
            let own = Own::find(&top.join("src")).expect("a checkout");
            let c = look(&own, &since, &mut Cache::default()).expect("a look");
            assert!(c.filters_aside);
            let f = c.files.iter().find(|f| f.path == "a.txt").expect("listed");
            let lines = file_diff(&own, f, &c.merge_base, None).expect("a diff");
            assert!(lines.iter().any(|l| l.text == "TWO"), "{lines:?}");
            generated(&own, &["a.txt"]);
            assert_eq!(base_of(&own, Some("x")).as_deref(), Some("main"));
            crate::changes::staged(&own).expect("listed");
        }
        assert!(!ran.exists());
        // They do otherwise.
        let _ = Command::new("git")
            .arg("-C")
            .arg(&top)
            .arg("status")
            .output();
        assert!(ran.exists());
    }

    #[test]
    fn why_a_folder_cannot_be_reviewed_is_said() {
        use crate::changes::tests::{repo, write};
        let (dir, own) = repo();
        let why = |p: &Path| Own::find(p).expect_err("no checkout").to_string();
        assert!(why(&own.path().join("nope")).contains("there is no folder"));
        assert!(why(&own.path().join("a.txt")).contains("there is no folder"));
        assert!(why(dir.path()).contains("is not in a git checkout"));
        write(own.path(), ".git/config", "[core\nx\n");
        let said = why(own.path());
        assert!(said.contains("bad config line 1"), "{said}");
    }

    #[test]
    fn a_folder_that_names_another_place_is_refused() {
        use crate::changes::tests::{repo, run};
        let (dir, own) = repo();
        let other = dir.path().join("private");
        std::fs::create_dir(&other).expect("mkdir");
        let to = other.display().to_string();
        run(own.path(), &["config", "core.worktree", &to]);
        let e = Own::find(own.path()).expect_err("elsewhere");
        assert!(e.to_string().contains("its files are in"), "{e}");
    }
}
