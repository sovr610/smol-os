// SPDX-License-Identifier: GPL-3.0-or-later
//! A git worktree per task (M12a, D-113, D-114).
//!
//! A worktree is a branch checked out in a folder of its own
//! (`<root>/<repository>-<id>/<name>`), made with `git worktree add` from
//! the branch the user is on. TermOS records each one (its repository,
//! branch, base, block of ports, where it came from) in
//! `<data>/worktrees/registry.toml`, under a lock, so the server, the
//! harness and `termos worktree` can all make and remove them.
//!
//! - **Setting up:** the project's `termos.toml` says what a new worktree
//!   needs (`[worktree]`: `setup` commands, ignored files to `copy` from
//!   the main checkout, `servers` to start in their own panes).
//! - **Ports:** each worktree gets a block of free ports from
//!   `[worktrees] port-range`, recorded so two never share one, passed to
//!   its programs as `PORT` and `TERMOS_PORT_<n>` ([`Worktree::env`]).
//! - **Review:** [`crate::changes`] lists what changed against the base
//!   (commits and edits not yet committed, untracked files too), and gives
//!   a file's diff as numbered lines.
//! - **Finishing:** [`commit_all`], [`merge`] (in the checkout of the base
//!   branch, or in memory with `git merge-tree` when it is not checked
//!   out), [`Store::archive`] (the folder removed, the branch kept),
//!   [`Store::discard`] (the branch deleted too), [`Store::restore`]. An
//!   archived or discarded worktree keeps its last commit reachable as
//!   `refs/termos/archive/<name>`.
//!
//! Everything goes through the `git` program the user has, so their
//! configuration, hooks and credentials apply.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use termos_core::config::WorktreesConfig;

use crate::changes::Since;
use crate::checkout::{Checkout, inner_repositories};

/// The registry, in `<data>/worktrees/`.
pub const REGISTRY: &str = "registry.toml";
/// Hidden refs that keep archived and discarded worktrees' commits.
pub const ARCHIVE_REFS: &str = "refs/termos/archive/";

#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    #[error("{0}")]
    NotARepo(String),
    #[error("git {args}: {message}")]
    Git { args: String, message: String },
    #[error("cannot run git ({0}); is it installed?")]
    NoGit(std::io::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("no worktree named {0:?}")]
    Unknown(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0}")]
    Ports(String),
    #[error("merging {branch} into {base} conflicts in: {}", files.join(", "))]
    Conflict {
        branch: String,
        base: String,
        files: Vec<String>,
    },
    /// Credentials in what would be committed or merged (D-131).
    #[error("there are credentials in the changes: {}", crate::leaks::list(.0))]
    Secrets(Vec<crate::leaks::Leak>),
    /// A repository inside the worktree, whose files or commits would be
    /// lost with it (D-131).
    #[error("{0}")]
    Inside(String),
}

pub(crate) type Result<T> = std::result::Result<T, WorktreeError>;

pub(crate) fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> WorktreeError + '_ {
    move |source| WorktreeError::Io {
        path: path.to_owned(),
        source,
    }
}

// ---------------------------------------------------------------- git

// TermOS runs git in folders an agent writes, outside the agent's sandbox.
// Git can be told to run programs by what is in such a folder, so (D-131):
// - `core.fsmonitor` is off: a repository's settings can name a program
//   that `status`, `diff` and `add` run;
// - the hooks are off for TermOS's own housekeeping (a hooks folder may be
//   in the working tree, and a hook of the user's can run what is there); a
//   worktree the user makes and a merge into their checkout keep them;
// - a repository inside the worktree is never looked into
//   (`--ignore-submodules=dirty`, [`stage_all`]): git would run its
//   filters. The setting is not enough, `.gitmodules` overrides it;
// - a worktree's git folder is named, not read from the `.git` file in it
//   ([`Worktree::git_dir`], [`git_at`]).
// An agent may be at work there, so a question never takes the lock on
// git's index (`GIT_OPTIONAL_LOCKS`, D-139): its own `git add` would fail.

/// Whether the repository's hooks run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Hooks {
    #[default]
    Off,
    On,
}

/// `git -C dir`, never asking on the terminal.
pub(crate) fn git_cmd(dir: &Path, hooks: Hooks) -> Command {
    let mut c = Command::new(termos_core::programs::git());
    c.arg("-C")
        .arg(dir)
        .args(["-c", "core.fsmonitor=false"])
        // Signatures are checked with a program that the settings can name.
        .args(["-c", "log.showSignature=false"])
        // A push or merge does not go into repositories inside; a push
        // stops when they have commits their remote lacks.
        .args(["-c", "submodule.recurse=false"])
        .args(["-c", "push.recurseSubmodules=check"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null());
    // The folder says which repository it is.
    for var in termos_core::git::ENVIRONMENT {
        c.env_remove(var);
    }
    if hooks == Hooks::Off {
        c.args(["-c", NO_HOOKS]);
    }
    c
}

/// A hooks folder that has none.
pub(crate) const NO_HOOKS: &str = if cfg!(windows) {
    "core.hooksPath=NUL"
} else {
    "core.hooksPath=/dev/null"
};

/// Runs git in a checkout that is the user's; its standard output, or its
/// error. In a worktree TermOS made, use [`Worktree::git`].
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    output(git_cmd(dir, Hooks::Off), args, &[])
}

pub(crate) fn output(mut cmd: Command, args: &[&str], env: &[(String, String)]) -> Result<String> {
    let out = cmd
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .output()
        .map_err(WorktreeError::NoGit)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(git_failed(args, &out))
    }
}

pub(crate) fn git_failed(args: &[&str], out: &std::process::Output) -> WorktreeError {
    let err = String::from_utf8_lossy(&out.stderr);
    let message = err
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("hint:"))
        .collect::<Vec<_>>()
        .join("; ");
    WorktreeError::Git {
        args: args.join(" "),
        message: if message.is_empty() {
            format!("exit status {}", out.status)
        } else {
            message
        },
    }
}

/// Whether git exits successfully (a question, not an action).
fn git_ok(dir: &Path, args: &[&str]) -> bool {
    succeeds(git_cmd(dir, Hooks::Off), args)
}

pub(crate) fn succeeds(mut cmd: Command, args: &[&str]) -> bool {
    cmd.args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// An entry of `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub path: PathBuf,
    pub head: String,
    /// `refs/heads/…` stripped; `None` when detached.
    pub branch: Option<String>,
    pub bare: bool,
}

/// Parses `git worktree list --porcelain`.
pub fn parse_worktree_list(text: &str) -> Vec<Listed> {
    let mut out = Vec::new();
    let mut cur: Option<Listed> = None;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            cur = Some(Listed {
                path: PathBuf::from(p),
                head: String::new(),
                branch: None,
                bare: false,
            });
        } else if let Some(c) = cur.as_mut() {
            if let Some(h) = line.strip_prefix("HEAD ") {
                c.head = h.to_owned();
            } else if let Some(b) = line.strip_prefix("branch ") {
                c.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_owned());
            } else if line == "bare" {
                c.bare = true;
            }
        }
    }
    out.extend(cur);
    out
}

/// The branch checked out in `dir` (a repository's main checkout or one
/// of its worktrees); `None` when detached.
pub fn current_branch_at(dir: &Path) -> Option<String> {
    git(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Does not look into repositories inside the checkout (see [`git_cmd`]).
pub const NO_INNER: &str = "--ignore-submodules=dirty";

/// `git status` for programs; new files too, whatever the settings say.
const STATUS: &[&str] = &[
    "status",
    "--porcelain",
    "--untracked-files=normal",
    NO_INNER,
];

/// Whether `dir`'s checkout has changes not committed (untracked files
/// too).
pub fn has_changes(dir: &Path) -> bool {
    git(dir, STATUS).is_ok_and(|s| !s.trim().is_empty())
}

/// The same folder, however it is spelled (macOS's `/var` is
/// `/private/var`; Windows' drive letters and separators).
pub fn same_path(a: &Path, b: &Path) -> bool {
    a == b || canonical(a) == canonical(b)
}

/// `p` with links resolved, also when its end does not exist yet: the
/// nearest folder up that exists is resolved and the rest appended (so a
/// new file in a worktree is still found in it on macOS, whose `/var` is
/// `/private/var`, and on Windows).
pub fn canonical(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = p;
    loop {
        if let Ok(c) = std::fs::canonicalize(at) {
            return rest.iter().rev().fold(c, |acc, part| acc.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                at = parent;
            }
            _ => return p.to_owned(),
        }
    }
}

/// A small file git keeps. What only has its name, such as a pipe from an
/// archive, would never end.
pub(crate) fn read_small(file: &Path) -> Option<String> {
    use std::io::Read as _;
    if !std::fs::metadata(file).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    let f = std::fs::File::open(file).ok()?;
    f.take(64 * 1024).read_to_string(&mut text).ok()?;
    Some(text)
}

/// The folder a `gitdir: …` file names.
pub(crate) fn read_git_file(file: &Path) -> Option<PathBuf> {
    let text = read_small(file)?;
    let to = text.strip_prefix("gitdir:")?.trim();
    Some(file.parent()?.join(to))
}

/// The git folder the main checkout `repo` and its worktrees share.
fn common_dir(repo: &Path) -> Option<PathBuf> {
    let git = repo.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    // Git names the git folder itself as the main worktree of a submodule
    // and of a repository with a separate git folder.
    if !git.exists() && repo.join("HEAD").is_file() && repo.join("objects").is_dir() {
        return Some(repo.to_owned());
    }
    // A submodule, or a repository with a separate git folder.
    let dir = read_git_file(&git)?;
    match read_small(&dir.join("commondir")) {
        Some(c) => Some(dir.join(c.trim())),
        None => Some(dir),
    }
}

/// The git folder of the worktree of `repo` at `path`, from the main
/// repository's list of its worktrees.
pub(crate) fn linked_git_dir(repo: &Path, path: &Path) -> Option<PathBuf> {
    let list = std::fs::read_dir(common_dir(repo)?.join("worktrees")).ok()?;
    list.flatten().map(|e| e.path()).find(|dir| {
        read_small(&dir.join("gitdir")).is_some_and(|g| {
            dir.join(g.trim())
                .parent()
                .is_some_and(|at| same_path(at, path))
        })
    })
}

/// Git in the checkout of `repo` at `path`: the main one, or a worktree,
/// whose git folder is named as the repository records it.
pub(crate) fn git_at(repo: &Path, path: &Path, hooks: Hooks) -> Command {
    let mut c = git_cmd(path, hooks);
    if let Some(dir) = linked_git_dir(repo, path) {
        c.arg("--git-dir").arg(dir).arg("--work-tree").arg(path);
    }
    c
}

/// The main checkout of the repository whose top folder is `top`: itself,
/// or for a worktree the checkout it belongs to, when that repository
/// knows it. (A folder can say in its `.git` file that it belongs
/// anywhere.)
pub fn main_checkout(top: &Path) -> PathBuf {
    let main = || {
        let own = read_git_file(&top.join(".git"))?;
        let shared = own.join(read_small(&own.join("commondir"))?.trim());
        let main = canonical(&shared);
        let main = main
            .file_name()
            .is_some_and(|n| n == ".git")
            .then(|| main.parent())??;
        linked_git_dir(main, top)?;
        Some(main.to_owned())
    };
    main().unwrap_or_else(|| canonical(top))
}

// ---------------------------------------------------------------- repo

/// A repository, by its main checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// The main worktree's folder.
    pub root: PathBuf,
}

impl Repo {
    /// The repository `dir` is in (from any of its worktrees).
    pub fn find(dir: &Path) -> Result<Self> {
        let list = git(dir, &["worktree", "list", "--porcelain"]).map_err(|e| match e {
            WorktreeError::Git { message, .. } => WorktreeError::NotARepo(format!(
                "{} is not in a git repository ({message})",
                dir.display()
            )),
            other => other,
        })?;
        let main = parse_worktree_list(&list)
            .into_iter()
            .next()
            .ok_or_else(|| WorktreeError::NotARepo(format!("{}: no worktrees", dir.display())))?;
        if main.bare {
            return Err(WorktreeError::NotARepo(format!(
                "{} is a bare repository; worktrees need a main checkout",
                main.path.display()
            )));
        }
        Ok(Self { root: main.path })
    }

    /// The folder name for its worktrees: its own name and a short hash of
    /// where it is, so two clones of one project stay apart.
    pub fn slug(&self) -> String {
        use sha2::Digest as _;
        let name: String = self
            .root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "repo".to_owned())
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .take(32)
            .collect();
        let hash = sha2::Sha256::digest(self.root.to_string_lossy().as_bytes());
        let short: String = hash.iter().take(4).map(|b| format!("{b:02x}")).collect();
        format!("{name}-{short}")
    }

    /// The branch the main checkout is on (`None`: detached).
    pub fn current_branch(&self) -> Option<String> {
        current_branch_at(&self.root)
    }

    pub fn worktrees(&self) -> Result<Vec<Listed>> {
        Ok(parse_worktree_list(&git(
            &self.root,
            &["worktree", "list", "--porcelain"],
        )?))
    }

    pub fn branch_exists(&self, branch: &str) -> bool {
        git_ok(
            &self.root,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
    }
}

// ---------------------------------------------------------------- records

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    #[default]
    Active,
    /// Its folder removed, its branch kept.
    Archived,
    /// Its folder and branch removed.
    Discarded,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Archived => "archived",
            Self::Discarded => "discarded",
        }
    }
}

/// A worktree TermOS made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Worktree {
    pub name: String,
    /// The repository's main checkout.
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    /// The branch it started from, which it merges back into (or a commit,
    /// when it started from one).
    pub base: String,
    pub base_commit: String,
    /// What it is for (the task, the prompt).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Its ports: the first and how many.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<(u16, u16)>,
    pub created: u64,
    /// Who made it: empty for the user, `harness:<plan>`, `best:<run>`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin: String,
    #[serde(default)]
    pub state: State,
    /// Its last commit, once archived or discarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The pull request opened for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    /// Its `setup` commands finished.
    #[serde(default)]
    pub set_up: bool,
}

impl Worktree {
    /// What its programs get: where it is, its branch, its ports.
    pub fn env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("TERMOS_WORKTREE".to_owned(), self.name.clone()),
            ("TERMOS_WORKTREE_BRANCH".to_owned(), self.branch.clone()),
            ("TERMOS_WORKTREE_BASE".to_owned(), self.base.clone()),
            (
                "TERMOS_REPO".to_owned(),
                self.repo.to_string_lossy().into_owned(),
            ),
        ];
        if let Some((first, count)) = self.ports {
            env.push(("PORT".to_owned(), first.to_string()));
            for i in 0..count {
                env.push((format!("TERMOS_PORT_{i}"), (first + i).to_string()));
            }
            env.push((
                "TERMOS_PORTS".to_owned(),
                format!("{first}-{}", first + count.saturating_sub(1)),
            ));
        }
        env
    }

    /// Its git folder, as the main repository records it. The `.git` file
    /// in the worktree says so too, but an agent can write that file, and
    /// a git folder it prepared can name programs to run (D-131).
    pub fn git_dir(&self) -> Result<PathBuf> {
        linked_git_dir(&self.repo, &self.path).ok_or_else(|| {
            WorktreeError::Invalid(format!(
                "{} does not know the worktree {} ({})",
                self.repo.display(),
                self.name,
                self.path.display()
            ))
        })
    }

    /// What its review compares it with.
    pub fn since(&self) -> Since {
        Since::Base {
            branch: self.base.clone(),
            commit: self.base_commit.clone(),
        }
    }

    /// Its ports as text: `20010-20019`.
    pub fn ports_text(&self) -> String {
        match self.ports {
            Some((first, count)) => format!("{first}-{}", first + count.saturating_sub(1)),
            None => String::new(),
        }
    }

    pub fn active(&self) -> bool {
        self.state == State::Active
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RegistryFile {
    #[serde(default, rename = "worktree")]
    worktrees: Vec<Worktree>,
}

/// A name for a worktree and its branch.
pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 48
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && !name.ends_with(".lock")
        && !name.contains("..");
    if ok {
        Ok(())
    } else {
        Err(WorktreeError::Invalid(format!(
            "{name:?} is not a worktree name: letters, digits, '.', '_' and '-', starting with a letter or digit, at most 48"
        )))
    }
}

/// A name from a title: `Fix the login form` → `fix-the-login-form`.
pub fn name_from(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// The first block of `count` ports in `range` that overlaps none of
/// `taken` (first, count) and whose ports are all `free`.
pub fn pick_ports(
    range: (u16, u16),
    count: u16,
    taken: &[(u16, u16)],
    free: impl Fn(u16) -> bool,
) -> Option<u16> {
    if count == 0 {
        return None;
    }
    let (lo, hi) = (u32::from(range.0), u32::from(range.1));
    let n = u32::from(count);
    let mut start = lo;
    while start + n - 1 <= hi {
        let end = start + n - 1;
        let clash = taken.iter().find(|(f, c)| {
            let (f, c) = (u32::from(*f), u32::from(*c));
            f <= end && start < f + c
        });
        if let Some((f, c)) = clash {
            // Past the block in the way.
            start = u32::from(*f) + u32::from(*c);
            continue;
        }
        // u16 holds every port in range (hi <= u16::MAX).
        let busy = (start..=end).find(|&p| !free(u16::try_from(p).unwrap_or(u16::MAX)));
        match busy {
            Some(p) => start = p + 1,
            None => return u16::try_from(start).ok(),
        }
    }
    None
}

/// Whether a local port can be listened on now.
pub fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// What to make.
#[derive(Debug, Clone, Default)]
pub struct NewWorktree {
    /// `None`: from the title, else `task-<n>`.
    pub name: Option<String>,
    /// What it starts from: a branch or commit (default: the main
    /// checkout's branch, else its commit).
    pub from: Option<String>,
    /// An existing branch to check out instead of a new one.
    pub branch: Option<String>,
    pub title: String,
    pub origin: String,
    /// Reserve a block of ports.
    pub ports: bool,
    /// Making a checkout runs the repository's `post-checkout`, as it does
    /// for the user. It is off where an agent's work may be in what is
    /// checked out: such a hook runs what the project has (husky, lefthook).
    pub hooks: Hooks,
}

/// The worktrees TermOS made, and making and removing them.
#[derive(Debug, Clone)]
pub struct Store {
    /// `<data>/worktrees`: the registry, and the worktrees unless
    /// `[worktrees] root` says otherwise.
    dir: PathBuf,
    config: WorktreesConfig,
}

/// Holds the registry's lock while it lives.
struct Locked {
    _file: std::fs::File,
}

impl Store {
    pub fn new(data_dir: &Path, config: &WorktreesConfig) -> Self {
        Self {
            dir: data_dir.join("worktrees"),
            config: config.clone(),
        }
    }

    pub fn config(&self) -> &WorktreesConfig {
        &self.config
    }

    /// Where worktrees are made.
    pub fn root(&self) -> PathBuf {
        self.config.root.clone().unwrap_or_else(|| self.dir.clone())
    }

    fn registry(&self) -> PathBuf {
        self.dir.join(REGISTRY)
    }

    fn lock(&self) -> Result<Locked> {
        std::fs::create_dir_all(&self.dir).map_err(io_err(&self.dir))?;
        let path = self.dir.join("registry.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(io_err(&path))?;
        file.lock().map_err(io_err(&path))?;
        Ok(Locked { _file: file })
    }

    fn read(&self) -> Result<Vec<Worktree>> {
        let path = self.registry();
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<RegistryFile>(&text)
                .map(|f| f.worktrees)
                .map_err(|e| WorktreeError::Invalid(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(io_err(&path)(e)),
        }
    }

    fn write(&self, list: &[Worktree]) -> Result<()> {
        let path = self.registry();
        let text = toml::to_string(&RegistryFile {
            worktrees: list.to_vec(),
        })
        .map_err(|e| WorktreeError::Invalid(e.to_string()))?;
        let tmp = self
            .dir
            .join(format!("{REGISTRY}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, text).map_err(io_err(&tmp))?;
        std::fs::rename(&tmp, &path).map_err(io_err(&path))
    }

    /// Changes the registry under its lock.
    fn edit<R>(&self, f: impl FnOnce(&mut Vec<Worktree>) -> Result<R>) -> Result<R> {
        let _lock = self.lock()?;
        let mut list = self.read()?;
        let r = f(&mut list)?;
        self.write(&list)?;
        Ok(r)
    }

    /// Every worktree TermOS made (all repositories, archived ones too).
    pub fn list(&self) -> Result<Vec<Worktree>> {
        self.read()
    }

    /// `name`: in `repo` when given, else the only one so named.
    pub fn get(&self, repo: Option<&Repo>, name: &str) -> Result<Worktree> {
        let list = self.read()?;
        let mut found: Vec<&Worktree> = list.iter().filter(|w| w.name == name).collect();
        if let Some(r) = repo {
            let here: Vec<&Worktree> = found
                .iter()
                .copied()
                .filter(|w| same_path(&w.repo, &r.root))
                .collect();
            if !here.is_empty() {
                found = here;
            }
        }
        match found.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(WorktreeError::Unknown(name.to_owned())),
            many => Err(WorktreeError::Invalid(format!(
                "{} repositories have a worktree named {name:?} ({}); run this inside the one you mean",
                many.len(),
                many.iter()
                    .map(|w| w.repo.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// The active worktree `path` is in.
    pub fn containing(&self, path: &Path) -> Option<Worktree> {
        let path = canonical(path);
        self.read()
            .ok()?
            .into_iter()
            .filter(Worktree::active)
            .find(|w| path.starts_with(canonical(&w.path)))
    }

    /// Makes a worktree: its branch, its folder (`git worktree add`), its
    /// ports, its record. Copying files and the setup come after
    /// ([`copy_ignored`], [`ProjectSettings::setup`]).
    pub fn create(&self, repo: &Repo, req: &NewWorktree) -> Result<Worktree> {
        self.edit(|list| {
            let in_repo: Vec<&Worktree> = list
                .iter()
                .filter(|w| same_path(&w.repo, &repo.root))
                .collect();
            let folder = self.root().join(repo.slug());
            let taken_name =
                |n: &str| in_repo.iter().any(|w| w.name == n) || folder.join(n).exists();
            let name = match &req.name {
                Some(n) => n.clone(),
                None => {
                    let from_title = name_from(&req.title);
                    if !from_title.is_empty()
                        && check_name(&from_title).is_ok()
                        && !taken_name(&from_title)
                    {
                        from_title
                    } else {
                        (1..)
                            .map(|i| format!("task-{i}"))
                            .find(|n| !taken_name(n))
                            .unwrap_or_else(|| "task".to_owned())
                    }
                }
            };
            check_name(&name)?;
            if in_repo.iter().any(|w| w.name == name) {
                return Err(WorktreeError::Invalid(format!(
                    "{} already has a worktree named {name:?} (`termos worktree list --all`)",
                    repo.root.display()
                )));
            }
            let path = folder.join(&name);
            if path.exists() {
                return Err(WorktreeError::Invalid(format!(
                    "{} already exists",
                    path.display()
                )));
            }
            let from = match &req.from {
                Some(f) => f.clone(),
                None => repo.current_branch().unwrap_or_else(|| "HEAD".to_owned()),
            };
            let base_commit = git(
                &repo.root,
                &["rev-parse", "--verify", &format!("{from}^{{commit}}")],
            )
            .map_err(|_| {
                WorktreeError::Invalid(format!("{from:?} is not a branch or commit here"))
            })?
            .trim()
            .to_owned();
            let base = if repo.branch_exists(&from) {
                from.clone()
            } else {
                base_commit.clone()
            };
            let ports = if req.ports && self.config.ports > 0 {
                let taken: Vec<(u16, u16)> = list
                    .iter()
                    .filter(|w| w.active())
                    .filter_map(|w| w.ports)
                    .collect();
                let first =
                    pick_ports(self.config.port_range, self.config.ports, &taken, port_free)
                        .ok_or_else(|| {
                            WorktreeError::Ports(format!(
                                "no {} free ports left in {}-{} ([worktrees] port-range)",
                                self.config.ports,
                                self.config.port_range.0,
                                self.config.port_range.1
                            ))
                        })?;
                Some((first, self.config.ports))
            } else {
                None
            };
            std::fs::create_dir_all(&folder).map_err(io_err(&folder))?;
            let path_s = path.to_string_lossy().into_owned();
            let add = |args: &[&str]| output(git_cmd(&repo.root, req.hooks), args, &[]);
            let branch = match &req.branch {
                Some(b) => {
                    if !repo.branch_exists(b) {
                        return Err(WorktreeError::Invalid(format!("there is no branch {b:?}")));
                    }
                    add(&["worktree", "add", &path_s, b])?;
                    b.clone()
                }
                None => {
                    let b = format!("{}{name}", self.config.branch_prefix);
                    if repo.branch_exists(&b) {
                        return Err(WorktreeError::Invalid(format!(
                            "branch {b:?} already exists (`--branch {b}` checks it out)"
                        )));
                    }
                    add(&["worktree", "add", "-b", &b, &path_s, &base_commit])?;
                    b
                }
            };
            let wt = Worktree {
                name,
                repo: repo.root.clone(),
                path,
                branch,
                base,
                base_commit,
                title: req.title.clone(),
                ports,
                created: crate::devroot::now(),
                origin: req.origin.clone(),
                state: State::Active,
                head: None,
                pr: None,
                set_up: false,
            };
            list.push(wt.clone());
            Ok(wt)
        })
    }

    fn update(&self, wt: &Worktree, f: impl FnOnce(&mut Worktree)) -> Result<Worktree> {
        self.edit(|list| {
            let w = list
                .iter_mut()
                .find(|w| w.name == wt.name && same_path(&w.repo, &wt.repo))
                .ok_or_else(|| WorktreeError::Unknown(wt.name.clone()))?;
            f(w);
            Ok(w.clone())
        })
    }

    pub fn mark_set_up(&self, wt: &Worktree) -> Result<Worktree> {
        self.update(wt, |w| w.set_up = true)
    }

    pub fn set_pr(&self, wt: &Worktree, url: &str) -> Result<Worktree> {
        self.update(wt, |w| w.pr = Some(url.to_owned()))
    }

    /// Removes its folder and keeps its branch; its ports go back.
    /// Refused while it has changes or untracked files, unless `force`.
    pub fn archive(&self, wt: &Worktree, force: bool) -> Result<Worktree> {
        self.put_away(wt, force, State::Archived, false)
    }

    /// Removes its folder and its branch (changes and untracked files
    /// included). Its last commit stays reachable for
    /// [`Store::restore`].
    pub fn discard(&self, wt: &Worktree) -> Result<Worktree> {
        self.put_away(wt, true, State::Discarded, true)
    }

    fn put_away(
        &self,
        wt: &Worktree,
        force: bool,
        state: State,
        delete_branch: bool,
    ) -> Result<Worktree> {
        if !wt.active() {
            return Err(WorktreeError::Invalid(format!(
                "{} is already {}",
                wt.name,
                wt.state.name()
            )));
        }
        let head = if wt.path.exists() {
            if !force {
                let status = wt.git(STATUS)?;
                if !status.trim().is_empty() {
                    return Err(WorktreeError::Invalid(format!(
                        "{} has changes not committed, or untracked files; commit them, or discard it",
                        wt.name
                    )));
                }
                let inside = checked_out_inside(wt)?;
                if !inside.is_empty() {
                    return Err(WorktreeError::Inside(format!(
                        "{} has a repository of its own inside ({}), and TermOS does not look into it: changes there, and commits not pushed, would be lost. Push them, then `termos worktree archive {} --force`",
                        wt.name,
                        inside.join(", "),
                        wt.name
                    )));
                }
            }
            wt.git(&["rev-parse", "HEAD"])?.trim().to_owned()
        } else {
            git(
                &wt.repo,
                &["rev-parse", &format!("refs/heads/{}", wt.branch)],
            )
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|_| wt.base_commit.clone())
        };
        git(
            &wt.repo,
            &["update-ref", &format!("{ARCHIVE_REFS}{}", wt.name), &head],
        )?;
        if wt.path.exists() {
            let p = wt.path.to_string_lossy().into_owned();
            // Checked above, or forced. Without `--force` git runs a
            // `status` of its own there, which looks into repositories
            // inside (D-131).
            git(&wt.repo, &["worktree", "remove", "--force", &p])?;
        } else {
            git(&wt.repo, &["worktree", "prune"])?;
        }
        if delete_branch && wt.repo.exists() {
            // Gone already is fine.
            let _ = git(&wt.repo, &["branch", "-D", &wt.branch]);
        }
        self.update(wt, |w| {
            w.state = state;
            w.head = Some(head);
            w.ports = None;
            w.set_up = false;
        })
    }

    /// Deletes the branch of a merged worktree (`git branch -d`, which
    /// refuses an unmerged one).
    pub fn delete_merged_branch(&self, wt: &Worktree) -> Result<()> {
        git(&wt.repo, &["branch", "-d", &wt.branch]).map(|_| ())
    }

    /// Checks an archived or discarded worktree out again, in its folder,
    /// with new ports.
    pub fn restore(&self, wt: &Worktree) -> Result<Worktree> {
        if wt.active() {
            return Err(WorktreeError::Invalid(format!(
                "{} is not archived",
                wt.name
            )));
        }
        let repo = Repo {
            root: wt.repo.clone(),
        };
        let path_s = wt.path.to_string_lossy().into_owned();
        // As when it was made ([`NewWorktree::hooks`]).
        let hooks = if wt.origin.is_empty() {
            Hooks::On
        } else {
            Hooks::Off
        };
        let add = |args: &[&str]| output(git_cmd(&repo.root, hooks), args, &[]);
        if repo.branch_exists(&wt.branch) {
            add(&["worktree", "add", &path_s, &wt.branch])?;
        } else {
            let from = format!("{ARCHIVE_REFS}{}", wt.name);
            add(&["worktree", "add", "-b", &wt.branch, &path_s, &from])?;
        }
        let config = self.config.clone();
        self.edit(|list| {
            let taken: Vec<(u16, u16)> = list
                .iter()
                .filter(|w| w.active())
                .filter_map(|w| w.ports)
                .collect();
            let ports = pick_ports(config.port_range, config.ports, &taken, port_free)
                .map(|f| (f, config.ports));
            let w = list
                .iter_mut()
                .find(|w| w.name == wt.name && same_path(&w.repo, &wt.repo))
                .ok_or_else(|| WorktreeError::Unknown(wt.name.clone()))?;
            w.state = State::Active;
            w.ports = ports;
            w.head = None;
            Ok(w.clone())
        })
    }

    /// Forgets an archived or discarded worktree for good: its record and
    /// the ref that kept its commit.
    pub fn forget(&self, wt: &Worktree) -> Result<()> {
        if wt.active() {
            return Err(WorktreeError::Invalid(format!(
                "{} is still checked out; archive or discard it first",
                wt.name
            )));
        }
        if wt.repo.exists() {
            let _ = git(
                &wt.repo,
                &["update-ref", "-d", &format!("{ARCHIVE_REFS}{}", wt.name)],
            );
        }
        self.edit(|list| {
            list.retain(|w| !(w.name == wt.name && same_path(&w.repo, &wt.repo)));
            Ok(())
        })
    }
}

// ---------------------------------------------------------------- changes

/// What [`bring_changes`] took along.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Brought {
    /// Files with changes to what is committed.
    pub changed: usize,
    /// New files.
    pub new: usize,
    /// Repositories inside (submodules too): nothing of theirs is copied.
    pub left: Vec<String>,
    /// New files that could not be copied, and why.
    pub failed: Vec<String>,
    /// The new worktree is merged back into the checkout they came from,
    /// where they would be in the way.
    pub returns: bool,
}

/// Copies the changes not committed in the checkout around `from` into the
/// new worktree `wt`, where they are not committed either. The checkout
/// they come from stays as it is. When they do not fit what `wt` started
/// from, `wt` stays as it was.
pub fn bring_changes(store: &Store, from: &Path, wt: &Worktree) -> Result<Brought> {
    // It may be a worktree of TermOS's itself (see `git_at`).
    let source = store.containing(from).filter(Worktree::active);
    let top = match &source {
        Some(w) => w.path.clone(),
        None => PathBuf::from(git(from, &["rev-parse", "--show-toplevel"])?.trim_end()),
    };
    let there = |args: &[&str]| -> Result<Vec<u8>> {
        let mut c = match &source {
            Some(w) => w.command(Hooks::Off)?,
            None => git_cmd(&top, Hooks::Off),
        };
        let out = c.args(args).output().map_err(WorktreeError::NoGit)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(git_failed(args, &out))
        }
    };
    let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
    let mut out = Brought::default();
    // Repositories inside, by what the index says of them.
    for l in text(there(&["ls-files", "-s", "-z"])?).split('\0') {
        if let Some((_, path)) = l.strip_prefix("160000 ").and_then(|l| l.split_once('\t'))
            && std::fs::symlink_metadata(top.join(path).join(".git")).is_ok()
        {
            out.left.push(path.to_owned());
        }
    }
    // The new files, by their names as they are.
    let others = there(&["ls-files", "-z", "--others", "--exclude-standard"])?;
    let mut new = Vec::new();
    for name in others.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        if let Some(folder) = name.strip_suffix(b"/") {
            out.left.push(String::from_utf8_lossy(folder).into_owned());
            continue;
        }
        new.push(file_name(name));
    }
    let raw = text(there(&[
        "diff",
        NO_INNER,
        "--raw",
        "-z",
        "--no-renames",
        "HEAD",
    ])?);
    let mut raw = raw.split('\0');
    while let (Some(what), Some(path)) = (raw.next(), raw.next()) {
        // `:100644 100644 <old> <new> M`, then the path.
        let mut modes = what.trim_start_matches(':').split(' ');
        if modes.next() != Some("160000") && modes.next() != Some("160000") {
            out.changed += 1;
        } else if !out.left.iter().any(|l| l == path) {
            // A submodule at another commit, new or removed.
            out.left.push(path.to_owned());
        }
    }
    if out.changed > 0 {
        // Through a file: a diff need not be UTF-8. The user's settings
        // can change how one is written; `git apply` reads this form.
        let patch = wt.git_dir()?.join("termos-changes.patch");
        let to = format!("--output={}", patch.display());
        let applied = there(&[
            "diff",
            "--ignore-submodules=all",
            "--submodule=short",
            "--unified=3",
            "--binary",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &to,
            "HEAD",
        ])
        .and_then(|_| {
            let file = patch.to_string_lossy();
            wt.git(&["apply", "--3way", "--whitespace=nowarn", &file])
        });
        let _ = std::fs::remove_file(&patch);
        if let Err(e) = applied {
            wt.git(&["reset", "-q", "--hard"])?;
            return Err(does_not_fit(wt, &e.to_string()));
        }
    }
    // Only now: a change can have made room (a file that is a folder now).
    // One whose place is taken all the same does not fit.
    let taken: Vec<String> = new
        .iter()
        .filter(|n| place_taken(&wt.path, n))
        .map(|n| n.display().to_string())
        .collect();
    if !taken.is_empty() {
        wt.git(&["reset", "-q", "--hard"])?;
        return Err(does_not_fit(
            wt,
            &format!("it has {} already", taken.join(", ")),
        ));
    }
    // As they were: not staged.
    wt.git(&["reset", "-q"])?;
    out.returns = source.is_none()
        && there(&["symbolic-ref", "-q", "--short", "HEAD"])
            .is_ok_and(|b| text(b).trim_end() == wt.base);
    for name in new {
        match copy_new(&top.join(&name), &wt.path.join(&name)) {
            Ok(()) => out.new += 1,
            Err(e) => out.failed.push(format!("{} ({e})", name.display())),
        }
    }
    Ok(out)
}

fn does_not_fit(wt: &Worktree, why: &str) -> WorktreeError {
    WorktreeError::Invalid(format!(
        "the changes do not fit {}, which started from {}, so it is without them: {why}",
        wt.name, wt.base
    ))
}

/// A path git printed.
#[cfg(unix)]
pub(crate) fn file_name(name: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    PathBuf::from(std::ffi::OsStr::from_bytes(name))
}

/// A path git printed.
#[cfg(not(unix))]
pub(crate) fn file_name(name: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(name).into_owned())
}

/// Whether something is where `name` would go in `top`, or a folder on the
/// way there is a file or a link, which would lead elsewhere.
fn place_taken(top: &Path, name: &Path) -> bool {
    let mut at = top.to_owned();
    let mut parts = name.components().peekable();
    while let Some(p) = parts.next() {
        at.push(p);
        let Ok(meta) = std::fs::symlink_metadata(&at) else {
            return false;
        };
        if parts.peek().is_none() || !meta.is_dir() {
            return true;
        }
    }
    false
}

/// Copies a file, or a link as a link, to where nothing is.
fn copy_new(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d)?;
    }
    let meta = std::fs::symlink_metadata(from)?;
    #[cfg(unix)]
    if meta.is_symlink() {
        return std::os::unix::fs::symlink(std::fs::read_link(from)?, to);
    }
    let mut source = std::fs::File::open(from)?;
    let mut target = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(to)?;
    std::io::copy(&mut source, &mut target)?;
    if !meta.is_symlink() {
        std::fs::set_permissions(to, meta.permissions())?;
    }
    Ok(())
}

// ---------------------------------------------------------------- project

/// `[worktree]` in a project's `termos.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ProjectSettings {
    /// Commands run in a new worktree, in order (`npm install`).
    #[serde(deserialize_with = "one_or_many")]
    pub setup: Vec<String>,
    /// Ignored files (and folders) copied from the main checkout, as
    /// globs relative to it.
    pub copy: Vec<String>,
    /// Commands that each run in a pane of their own when the worktree
    /// opens (`npm run dev`).
    #[serde(deserialize_with = "one_or_many")]
    pub servers: Vec<String>,
}

impl Default for ProjectSettings {
    fn default() -> Self {
        Self {
            setup: Vec::new(),
            copy: vec!["**/.env".to_owned(), "**/.env.*".to_owned()],
            servers: Vec::new(),
        }
    }
}

fn one_or_many<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        One(String),
        Many(Vec<String>),
    }
    Ok(match V::deserialize(d)? {
        V::One(s) => vec![s],
        V::Many(v) => v,
    })
}

impl ProjectSettings {
    /// From the worktree's `termos.toml`, else the main checkout's.
    pub fn load(wt: &Worktree) -> Result<Self> {
        match Self::read(&wt.path)? {
            Some(s) => Ok(s),
            None => Ok(Self::read(&wt.repo)?.unwrap_or_default()),
        }
    }

    /// `[worktree]` in `dir/termos.toml`; `None` when the file is not
    /// there.
    pub fn read(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join("termos.toml");
        let text = match termos_core::project::read(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) if termos_core::project::is_refused(&e) => {
                tracing::warn!("{} is not used: {e}", path.display());
                return Ok(None);
            }
            Err(e) => return Err(io_err(&path)(e)),
        };
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            worktree: Option<ProjectSettings>,
        }
        // Other tables ([tasks]) belong to others.
        let table: toml::Table = toml::from_str(&text)
            .map_err(|e| WorktreeError::Invalid(format!("{}: {e}", path.display())))?;
        let only = toml::Table::from_iter(
            table
                .get("worktree")
                .map(|v| ("worktree".to_owned(), v.clone())),
        );
        let f: File = toml::Value::Table(only)
            .try_into()
            .map_err(|e| WorktreeError::Invalid(format!("{}: [worktree]: {e}", path.display())))?;
        Ok(Some(f.worktree.unwrap_or_default()))
    }
}

/// Copies the ignored files and folders of the main checkout that match
/// `patterns` into the worktree; what it copied. A pattern matches an
/// ignored file, or an ignored folder as a whole, as git lists them.
pub fn copy_ignored(wt: &Worktree, patterns: &[String]) -> Result<Vec<String>> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    let mut set = globset::GlobSetBuilder::new();
    for p in patterns {
        let g = globset::GlobBuilder::new(p)
            .literal_separator(true)
            .build()
            .map_err(|e| WorktreeError::Invalid(format!("[worktree] copy: {p:?}: {e}")))?;
        set.add(g);
    }
    let set = set
        .build()
        .map_err(|e| WorktreeError::Invalid(e.to_string()))?;
    let listed = git(
        &wt.repo,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    let mut copied = Vec::new();
    for entry in listed.split('\0').filter(|e| !e.is_empty()) {
        let rel = entry.trim_end_matches('/');
        if !set.is_match(rel) {
            continue;
        }
        let from = wt.repo.join(rel);
        let to = wt.path.join(rel);
        if to.exists() {
            continue;
        }
        copy_tree(&from, &to)?;
        copied.push(rel.to_owned());
    }
    Ok(copied)
}

/// The files in `wt` that git ignores, from its top; a folder as one when
/// all of it is ignored.
pub fn ignored(wt: &Worktree) -> Result<Vec<String>> {
    let listed = wt.git(&[
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
    ])?;
    Ok(listed
        .split('\0')
        .filter(|e| !e.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Copies what a setup made in `from` to `to`, a worktree made after it; how
/// many files and folders. `made` is what was [`ignored`] once the setup had
/// run: what somebody has put there since is not part of it. Their times
/// stay: they are older than the sources in `to`, so a build looks at those
/// again instead of taking what was built from others.
///
/// What says which folder it is in says `to` afterwards ([`Moved`]): a
/// virtual environment with the project installed in it would go on using
/// the code in `from`, and tests in `to` would pass on that. A build folder
/// of CMake stays behind, as CMake refuses it anywhere else.
pub fn copy_setup(from: &Worktree, to: &Worktree, made: &[String]) -> Result<usize> {
    let moved = Moved::new(&from.path, &to.path);
    let mut copied = 0;
    // One that cannot be copied keeps none of the others back.
    let mut failed = None;
    for entry in ignored(from)? {
        let rel = Path::new(entry.trim_end_matches('/'));
        let of_setup = made.iter().any(|m| rel.starts_with(m));
        if !of_setup || place_taken(&to.path, rel) || in_cmake_build(&from.path, rel) {
            continue;
        }
        // One by itself is often what `./configure` writes, for this folder.
        let alone = !entry.ends_with('/');
        match copy_made(&from.path.join(rel), &to.path.join(rel), &moved, alone) {
            Ok(()) => copied += 1,
            Err(e) => failed = failed.or(Some(e)),
        }
    }
    failed.map_or(Ok(copied), Err)
}

/// What CMake keeps in a build folder: with it, the folder's own path.
const CMAKE_CACHE: &str = "CMakeCache.txt";

/// Whether `rel` is part of a build folder of CMake in `top`. The top itself
/// can be one, with much else in it.
fn in_cmake_build(top: &Path, rel: &Path) -> bool {
    let mut folders = rel.ancestors().filter(|d| !d.as_os_str().is_empty());
    [CMAKE_CACHE, "CMakeFiles"]
        .iter()
        .any(|n| rel == Path::new(n))
        || folders.any(|d| top.join(d).join(CMAKE_CACHE).exists())
}

/// A folder's name in the text of what was made there, and what it is in a
/// copy elsewhere.
struct Moved {
    from: PathBuf,
    to: PathBuf,
    names: Vec<(String, String)>,
}

impl Moved {
    fn new(from: &Path, to: &Path) -> Self {
        // As it is, in a string of JSON or Python, and in a URL.
        let spellings: [fn(&str) -> String; 4] = [
            str::to_owned,
            |p| p.replace('\\', "\\\\"),
            |p| p.replace('\\', "/"),
            |p| p.replace('\\', "/").replace(' ', "%20"),
        ];
        let mut names: Vec<(String, String)> = Vec::new();
        // A program may have asked for its folder with links resolved.
        for (from, to) in [
            (from.to_owned(), to.to_owned()),
            (canonical(from), canonical(to)),
        ] {
            let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
            for spelled in spellings {
                let (from, to) = (spelled(&from), spelled(&to));
                if !names.iter().any(|(f, _)| *f == from) {
                    names.push((from, to));
                }
            }
        }
        Self {
            from: from.to_owned(),
            to: to.to_owned(),
            names,
        }
    }

    /// `text` with the other folder; `None` when it does not name this one.
    fn text(&self, text: &str) -> Option<String> {
        let mut out: Option<String> = None;
        for (from, to) in &self.names {
            let now = out.as_deref().unwrap_or(text);
            let mut new = String::with_capacity(now.len());
            let mut rest = now;
            let mut found = false;
            while let Some(at) = rest.find(from.as_str()) {
                let (before, after) = (&rest[..at], &rest[at + from.len()..]);
                new.push_str(before);
                // Not of `plan-1-t1`, when this is `plan-1`.
                let whole = !after.starts_with(|c: char| c.is_alphanumeric() || "-_".contains(c));
                new.push_str(if whole { to } else { from });
                found |= whole;
                rest = after;
            }
            if found {
                new.push_str(rest);
                out = Some(new);
            }
        }
        out
    }

    /// Where a link leads in the copy.
    fn target(&self, target: PathBuf) -> PathBuf {
        for from in [&self.from, &canonical(&self.from)] {
            if let Ok(below) = target.strip_prefix(from) {
                return self.to.join(below);
            }
        }
        target
    }
}

/// The largest file looked into for the folder it is in.
const MAX_MOVED: u64 = 1024 * 1024;

/// Whether this kind of file can say which folder it is in: a virtual
/// environment, the programs in it, and a project installed in it to be
/// worked on. (An interpreter's path that is too long for a script's first
/// line is in its second, and `activate` sets it as a variable.)
fn names_its_folder(file: &Path) -> bool {
    let name = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    };
    let (of, folder) = (name(file), file.parent().map(name).unwrap_or_default());
    ["bin", "scripts"].contains(&folder.as_str())
        || ["pyvenv.cfg", "direct_url.json"].contains(&of.as_str())
        || [".pth", ".egg-link"].iter().any(|e| of.ends_with(e))
        // `__editable___app_finder.py`, `_editable_impl_app.py`
        || (of.contains("editable") && of.ends_with(".py"))
}

/// [`copy_tree`] for what a setup made; `look`: whether `from` is looked into
/// for the folder it is in, whatever it is called.
fn copy_made(from: &Path, to: &Path, moved: &Moved, look: bool) -> Result<()> {
    let meta = std::fs::symlink_metadata(from).map_err(io_err(from))?;
    if meta.is_symlink() {
        make_parent(to)?;
        let target = moved.target(std::fs::read_link(from).map_err(io_err(from))?);
        return copy_link(from, &target, to).map_err(io_err(to));
    }
    if meta.is_dir() {
        if from.join(CMAKE_CACHE).exists() {
            return Ok(());
        }
        std::fs::create_dir_all(to).map_err(io_err(to))?;
        for e in std::fs::read_dir(from).map_err(io_err(from))? {
            let e = e.map_err(io_err(from))?;
            copy_made(&e.path(), &to.join(e.file_name()), moved, false)?;
        }
        return Ok(());
    }
    if (look || names_its_folder(from)) && copy_moved(from, to, moved)? {
        return Ok(());
    }
    copy_tree(from, to)
}

/// Copies the file `from` with the other folder in its text; `false` when it
/// names none, or is no text.
fn copy_moved(from: &Path, to: &Path, moved: &Moved) -> Result<bool> {
    let meta = std::fs::symlink_metadata(from).map_err(io_err(from))?;
    if !meta.is_file() || meta.len() > MAX_MOVED {
        return Ok(false);
    }
    let bytes = std::fs::read(from).map_err(io_err(from))?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        // TODO(M9b): on Windows, write the small programs that start a
        // virtual environment's tools anew for the copy. They name its
        // Python, which would run the other folder's code, so the copy has
        // none of them until then.
        let program = from
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        let left_out = program && moved.text(&String::from_utf8_lossy(&bytes)).is_some();
        if left_out {
            tracing::warn!("{} is left out: it is for that folder", from.display());
        }
        return Ok(left_out);
    };
    let Some(text) = moved.text(text) else {
        return Ok(false);
    };
    make_parent(to)?;
    std::fs::write(to, text).map_err(io_err(to))?;
    keep_time(&meta, to);
    std::fs::set_permissions(to, meta.permissions()).map_err(io_err(to))?;
    Ok(true)
}

fn make_parent(of: &Path) -> Result<()> {
    match of.parent() {
        Some(p) => std::fs::create_dir_all(p).map_err(io_err(p)),
        None => Ok(()),
    }
}

/// Makes the link `from` again in `to`, leading to `target`.
#[cfg(unix)]
fn copy_link(_from: &Path, target: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, to)
}

/// Makes the link `from` again in `to`, leading to `target`. Windows does
/// not let everyone make one. A file is copied then; a folder is left out,
/// as a copy of it would be old code beside the new.
#[cfg(windows)]
fn copy_link(from: &Path, target: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let made = if from.is_dir() {
        symlink_dir(target, to)
    } else {
        symlink_file(target, to).or_else(|_| std::fs::copy(from, to).map(drop))
    };
    if let Err(e) = made {
        tracing::warn!("the link {} is left out: {e}", from.display());
    }
    Ok(())
}

/// What was written in `wt` since its last commit: changed files, and new
/// ones that git does not ignore (a whole new folder as one).
pub fn written(wt: &Worktree) -> Result<Vec<String>> {
    let changed = wt.git(&["diff", NO_INNER, "--name-only", "-z", "HEAD"])?;
    let new = wt.git(&[
        "ls-files",
        "-z",
        "--others",
        "--exclude-standard",
        "--directory",
        "--no-empty-directory",
    ])?;
    Ok([changed, new]
        .iter()
        .flat_map(|l| l.split('\0'))
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Takes away what was written in `wt` since its last commit: changed files
/// are as committed, new ones go, ignored ones stay. Only for a worktree
/// that nobody works in, and whose work has just been committed.
pub fn back_to_commit(wt: &Worktree) -> Result<()> {
    wt.git(&["reset", "--hard", "--quiet"])?;
    wt.git(&["clean", "-d", "--force", "--quiet"])?;
    Ok(())
}

/// Copies a file, a link or a folder (its contents), with the files' times.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(from).map_err(io_err(from))?;
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(io_err(parent))?;
    }
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = std::fs::read_link(from).map_err(io_err(from))?;
            std::os::unix::fs::symlink(target, to).map_err(io_err(to))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::copy(from, to).map_err(io_err(to))?;
        }
    } else if meta.is_dir() {
        std::fs::create_dir_all(to).map_err(io_err(to))?;
        for e in std::fs::read_dir(from).map_err(io_err(from))? {
            let e = e.map_err(io_err(from))?;
            copy_tree(&e.path(), &to.join(e.file_name()))?;
        }
    } else if meta.is_file() {
        std::fs::copy(from, to).map_err(io_err(to))?;
        keep_time(&meta, to);
    }
    Ok(())
}

/// Gives `to` the time of the file it is a copy of.
fn keep_time(of: &std::fs::Metadata, to: &Path) {
    if let Ok(time) = of.modified() {
        // Unix lets the owner set it on any file they can open; Windows
        // only on one opened for writing.
        let _ = std::fs::File::options()
            .read(true)
            .write(cfg!(windows))
            .open(to)
            .and_then(|f| f.set_modified(time));
    }
}

/// Where `wt`'s changes start: the merge base of its base and `HEAD`.
pub(crate) fn merge_base(wt: &Worktree) -> Result<String> {
    let base = if wt.git_ok(&["rev-parse", "--verify", "--quiet", &wt.base]) {
        wt.base.as_str()
    } else {
        wt.base_commit.as_str()
    };
    Ok(wt
        .git(&["merge-base", base, "HEAD"])
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| wt.base_commit.clone()))
}

// ---------------------------------------------------------------- finishing

/// Who commits when the user's git has no name: harness and best-of-N
/// commits in their own worktrees, merged later.
fn identity(wt: &Worktree) -> Vec<(String, String)> {
    let has = wt
        .git(&["config", "user.email"])
        .is_ok_and(|s| !s.trim().is_empty());
    if has {
        Vec::new()
    } else {
        ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"]
            .into_iter()
            .map(|k| (k.to_owned(), "TermOS".to_owned()))
            .chain(
                ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"]
                    .into_iter()
                    .map(|k| (k.to_owned(), "termos@localhost".to_owned())),
            )
            .collect()
    }
}

/// Stages every change in a checkout ([`stage_known`]). A repository
/// somebody made there is refused: the commit would name one of its
/// commits, without the files.
pub fn stage_all<C: Checkout + ?Sized>(wt: &C) -> Result<()> {
    let made = stage_known(wt)?;
    if made.is_empty() {
        return Ok(());
    }
    Err(WorktreeError::Inside(format!(
        "{0} is a repository of its own in {1}, so a commit would not have its files. Delete {0}/.git to commit them here, or make it a submodule (`git submodule add`)",
        made.join(", "),
        wt.label()
    )))
}

/// Stages every change in a checkout, like `git add -A`, without looking
/// into repositories inside it: git runs `status` in each, with that
/// repository's own filters and programs. Of those, only which commit
/// they are at is recorded. The ones somebody made there, which are no
/// submodules, stay out: which ones. (Git stops at one without a commit.)
pub fn stage_known<C: Checkout + ?Sized>(wt: &C) -> Result<Vec<String>> {
    let recorded =
        |path: &str| wt.git_ok(&["rev-parse", "-q", "--verify", &format!("HEAD:{path}")]);
    let mut inner = inner_repositories(wt)?;
    let mut taken_back = Vec::new();
    for (path, _) in &inner {
        let dir = wt.path().join(path);
        let has_git = std::fs::symlink_metadata(dir.join(".git")).is_ok();
        let is_dir = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
        let has_files = is_dir && std::fs::read_dir(&dir).is_ok_and(|mut l| l.next().is_some());
        if has_files && !has_git && recorded(path) {
            return Err(WorktreeError::Inside(format!(
                "{path} is a submodule that is not checked out in {}, but there are files in it now, which a commit would leave out. Move them elsewhere, or run `git submodule update --init {path}` there first",
                wt.label()
            )));
        }
        // A file in its place, or an ordinary folder that was staged as a
        // repository before: added like everything else.
        if dir.exists() && (!is_dir || (has_files && !has_git)) {
            taken_back.push(path.clone());
        }
    }
    for path in &taken_back {
        wt.git(&["update-index", "--force-remove", "--", path])?;
    }
    inner.retain(|(p, _)| !taken_back.contains(p));
    // Git lists what is in a new folder, but a repository as a folder.
    let new = wt.git(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    let submodules = submodule_paths(wt);
    let apart: Vec<String> = new
        .split('\0')
        .filter_map(|p| p.strip_suffix('/'))
        .filter(|p| !submodules.contains(*p))
        .map(str::to_owned)
        .collect();
    let exclude: Vec<String> = inner
        .iter()
        .map(|(path, _)| path)
        .chain(&apart)
        .map(|path| format!(":(exclude,literal){path}"))
        .collect();
    let mut args = vec!["add", "-A"];
    // Files outside the folders of a sparse checkout, which are there all the
    // same, and which a look lists. (Git 2.34; it refuses them otherwise.)
    let sparse = wt.git_ok(&["config", "--type=bool", "--get", "core.sparseCheckout"])
        && termos_core::git::version().is_some_and(|v| v >= (2, 34));
    if sparse {
        args.push("--sparse");
    }
    args.extend(["--", "."]);
    args.extend(exclude.iter().map(String::as_str));
    wt.git(&args)?;
    for (path, recorded) in &inner {
        let dir = wt.path().join(path);
        if !dir.exists() {
            wt.git(&["update-index", "--force-remove", "--", path])?;
            continue;
        }
        // Not checked out: git would answer for the folder around it.
        if std::fs::symlink_metadata(dir.join(".git")).is_err() {
            continue;
        }
        let Ok(head) = git(&dir, &["rev-parse", "--verify", "HEAD"]) else {
            continue;
        };
        let head = head.trim();
        if head != recorded {
            wt.git(&[
                "update-index",
                "--cacheinfo",
                &format!("160000,{head},{path}"),
            ])?;
        }
    }
    let mut made: Vec<String> = inner_repositories(wt)?
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| !recorded(p) && !submodules.contains(p))
        .collect();
    for p in &made {
        wt.git(&["update-index", "--force-remove", "--", p])?;
    }
    made.extend(apart);
    made.sort_unstable();
    made.dedup();
    Ok(made)
}

/// The submodules that the checkout's `.gitmodules` names.
fn submodule_paths<C: Checkout + ?Sized>(wt: &C) -> BTreeSet<String> {
    read_small(&wt.path().join(".gitmodules"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (key, value) = l.split_once('=')?;
            (key.trim() == "path").then(|| value.trim().trim_matches('"').to_owned())
        })
        .collect()
}

/// The repositories inside the worktree that have their own git folder:
/// work in them is not in the worktree's commits.
pub fn checked_out_inside(wt: &Worktree) -> Result<Vec<String>> {
    Ok(inner_repositories(wt)?
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| std::fs::symlink_metadata(wt.path().join(p).join(".git")).is_ok())
        .collect())
}

/// Whether something is staged.
pub fn has_staged<C: Checkout + ?Sized>(wt: &C) -> bool {
    !wt.git_ok(&["diff", NO_INNER, "--cached", "--quiet"])
}

fn refuse(leaks: Vec<crate::leaks::Leak>) -> Result<()> {
    if leaks.is_empty() {
        Ok(())
    } else {
        Err(WorktreeError::Secrets(leaks))
    }
}

/// Commits every change in the worktree ([`stage_all`]); the new commit,
/// or `None` when there was nothing to commit. Without a configured name
/// the commit is TermOS's. Refused with credentials in the changes: it
/// skips the user's hooks, and so a scanner among them (D-131).
///
/// The agent may have committed its work itself: [`moved`] says so.
pub fn commit_all(wt: &Worktree, message: &str) -> Result<Option<String>> {
    stage_all(wt)?;
    if !has_staged(wt) {
        return Ok(None);
    }
    refuse(crate::leaks::staged(wt)?)?;
    output(
        wt.command(Hooks::Off)?,
        &["commit", "--no-verify", "-q", "-m", message],
        &identity(wt),
    )?;
    Ok(Some(wt.git(&["rev-parse", "HEAD"])?.trim().to_owned()))
}

/// Whether the worktree's branch has commits its start had not.
pub fn moved(wt: &Worktree) -> Result<bool> {
    Ok(wt.git(&["rev-parse", "HEAD"])?.trim() != wt.base_commit)
}

/// How a merge went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merged {
    /// The base already had it all.
    UpToDate,
    /// The base moved forward to the branch.
    FastForward(String),
    /// A merge commit.
    Commit(String),
}

/// Merges the worktree's branch into its base: in the folder where the
/// base is checked out (which must be clean), else without a checkout
/// (`git merge-tree`). Refused while the worktree has changes not
/// committed. A conflict leaves everything as it was.
pub fn merge(wt: &Worktree) -> Result<Merged> {
    merge_with(wt, Hooks::On)
}

/// [`merge`] for the harness, which merges what an agent just wrote into
/// the plan's branch with nobody looking: without hooks, which may be in
/// that work, and not with credentials in it (the agent may have committed
/// some itself).
pub fn merge_unattended(wt: &Worktree) -> Result<Merged> {
    refuse(crate::leaks::in_branch(wt)?)?;
    merge_with(wt, Hooks::Off)
}

fn merge_with(wt: &Worktree, hooks: Hooks) -> Result<Merged> {
    let repo = Repo {
        root: wt.repo.clone(),
    };
    if !repo.branch_exists(&wt.base) {
        return Err(WorktreeError::Invalid(format!(
            "{} started from {}, which is not a branch; push it or open a pull request instead",
            wt.name, wt.base
        )));
    }
    if wt.path.exists() && !wt.git(STATUS)?.trim().is_empty() {
        return Err(WorktreeError::Invalid(format!(
            "{} has changes not committed; commit them first",
            wt.name
        )));
    }
    let head = git(
        &repo.root,
        &["rev-parse", &format!("refs/heads/{}", wt.branch)],
    )?
    .trim()
    .to_owned();
    let base_ref = format!("refs/heads/{}", wt.base);
    let old = git(&repo.root, &["rev-parse", &base_ref])?
        .trim()
        .to_owned();
    if git_ok(&repo.root, &["merge-base", "--is-ancestor", &head, &old]) {
        return Ok(Merged::UpToDate);
    }
    let checkout = repo
        .worktrees()?
        .into_iter()
        .find(|l| l.branch.as_deref() == Some(wt.base.as_str()));
    if let Some(w) = checkout {
        // It can be another agent's worktree.
        let at = |hooks| git_at(&repo.root, &w.path, hooks);
        let there = |args: &[&str]| output(at(Hooks::Off), args, &[]);
        let tracked = there(&["status", "--porcelain", NO_INNER, "--untracked-files=no"])?;
        if !tracked.trim().is_empty() {
            return Err(WorktreeError::Invalid(format!(
                "{} is checked out in {}, which has changes not committed; commit or stash them first",
                wt.base,
                w.path.display()
            )));
        }
        let msg = merge_message(wt);
        let out = at(hooks)
            .args(["merge", "--no-edit", "-m", &msg, &wt.branch])
            .output()
            .map_err(WorktreeError::NoGit)?;
        if !out.status.success() {
            let files: Vec<String> = there(&["diff", NO_INNER, "--name-only", "--diff-filter=U"])
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect();
            if there(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok() {
                let _ = there(&["merge", "--abort"]);
            }
            if files.is_empty() {
                return Err(git_failed(&["merge", &wt.branch], &out));
            }
            return Err(WorktreeError::Conflict {
                branch: wt.branch.clone(),
                base: wt.base.clone(),
                files,
            });
        }
        let new = there(&["rev-parse", "HEAD"])?.trim().to_owned();
        let parents = there(&["rev-list", "--parents", "-n", "1", "HEAD"])?;
        return Ok(if parents.split_whitespace().count() > 2 {
            Merged::Commit(new)
        } else {
            Merged::FastForward(new)
        });
    }
    // Not checked out anywhere: move the branch, or merge in memory.
    if git_ok(&repo.root, &["merge-base", "--is-ancestor", &old, &head]) {
        git(&repo.root, &["update-ref", &base_ref, &head, &old])?;
        return Ok(Merged::FastForward(head));
    }
    let out = git_cmd(&repo.root, Hooks::Off)
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            &old,
            &head,
        ])
        .output()
        .map_err(WorktreeError::NoGit)?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    match out.status.code() {
        Some(0) => {}
        Some(1) => {
            return Err(WorktreeError::Conflict {
                branch: wt.branch.clone(),
                base: wt.base.clone(),
                files: text
                    .lines()
                    .skip(1)
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned)
                    .collect(),
            });
        }
        _ => {
            let e = git_failed(&["merge-tree", "--write-tree"], &out);
            return Err(WorktreeError::Invalid(format!(
                "{e} (merging into a branch that is not checked out needs git 2.38 or newer; check {} out and merge there)",
                wt.base
            )));
        }
    }
    let tree = text.lines().next().unwrap_or_default().trim().to_owned();
    let msg = merge_message(wt);
    let commit = git(
        &repo.root,
        &["commit-tree", &tree, "-p", &old, "-p", &head, "-m", &msg],
    )?
    .trim()
    .to_owned();
    git(&repo.root, &["update-ref", &base_ref, &commit, &old])?;
    Ok(Merged::Commit(commit))
}

fn merge_message(wt: &Worktree) -> String {
    if wt.title.is_empty() {
        format!("Merge branch '{}'", wt.branch)
    } else {
        format!("Merge branch '{}': {}", wt.branch, wt.title)
    }
}

// ---------------------------------------------------------------- forges

/// Where a repository's pull requests are opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forge {
    /// `web`: `https://github.com/owner/repo`.
    GitHub {
        web: String,
    },
    GitLab {
        web: String,
    },
    Other,
}

/// The forge of a remote URL (`git@github.com:o/r.git`,
/// `https://gitlab.example.com/group/r`, `ssh://git@host:22/o/r`).
pub fn forge_of(url: &str) -> Forge {
    let url = url.trim();
    let (host, path) = if let Some(rest) = url.split_once("://").map(|(_, r)| r) {
        let rest = rest.split_once('@').map_or(rest, |(_, r)| r);
        match rest.split_once('/') {
            Some((h, p)) => (h.split(':').next().unwrap_or(h), p),
            None => return Forge::Other,
        }
    } else if let Some((user_host, p)) = url.split_once(':') {
        (user_host.rsplit('@').next().unwrap_or(user_host), p)
    } else {
        return Forge::Other;
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    if path.is_empty() || host.is_empty() {
        return Forge::Other;
    }
    let web = format!("https://{host}/{path}");
    let host = host.to_ascii_lowercase();
    if host == "github.com" || host.starts_with("github.") {
        Forge::GitHub { web }
    } else if host == "gitlab.com" || host.contains("gitlab") {
        Forge::GitLab { web }
    } else {
        Forge::Other
    }
}

/// The page that opens a pull request of `branch` into `base`.
pub fn compare_link(forge: &Forge, base: &str, branch: &str) -> Option<String> {
    match forge {
        Forge::GitHub { web } => Some(format!("{web}/compare/{base}...{branch}?expand=1")),
        Forge::GitLab { web } => Some(format!(
            "{web}/-/merge_requests/new?merge_request%5Bsource_branch%5D={branch}&merge_request%5Btarget_branch%5D={base}"
        )),
        Forge::Other => None,
    }
}

/// The remote a worktree's branch goes to: its upstream's, else `origin`,
/// else the only one. `(name, url)`.
pub fn remote_of(wt: &Worktree) -> Result<(String, String)> {
    let names: Vec<String> = git(&wt.repo, &["remote"])?
        .lines()
        .map(str::to_owned)
        .collect();
    let upstream = git(
        &wt.repo,
        &["config", &format!("branch.{}.remote", wt.branch)],
    )
    .ok()
    .map(|s| s.trim().to_owned());
    let name = upstream
        .filter(|u| names.contains(u))
        .or_else(|| names.iter().find(|n| *n == "origin").cloned())
        .or_else(|| (names.len() == 1).then(|| names[0].clone()))
        .ok_or_else(|| {
            WorktreeError::Invalid(if names.is_empty() {
                "the repository has no remote to push to".to_owned()
            } else {
                format!(
                    "which remote? ({}); set branch.{}.remote",
                    names.join(", "),
                    wt.branch
                )
            })
        })?;
    let url = git(&wt.repo, &["remote", "get-url", &name])?
        .trim()
        .to_owned();
    Ok((name, url))
}

/// A pull request's body: the commits it brings.
pub fn pr_body(wt: &Worktree) -> String {
    let log = git(
        &wt.repo,
        &[
            "log",
            "--reverse",
            "--format=- %s",
            &format!("{}..{}", wt.base, wt.branch),
        ],
    )
    .unwrap_or_default();
    let mut body = String::new();
    if !wt.title.is_empty() {
        body.push_str(&wt.title);
        body.push_str("\n\n");
    }
    body.push_str(log.trim_end());
    body
}

/// Writes the setup's output to `out` as it runs, each command in a shell
/// in the worktree with its environment; stops at the first that fails.
pub fn run_setup(wt: &Worktree, commands: &[String], out: &mut dyn std::io::Write) -> Result<()> {
    for c in commands {
        let _ = writeln!(out, "$ {c}");
        let (program, args) = crate::tasks::shell(c);
        let status = Command::new(&program)
            .args(&args)
            .current_dir(&wt.path)
            .envs(wt.env())
            .status()
            .map_err(io_err(Path::new(&program)))?;
        if !status.success() {
            return Err(WorktreeError::Invalid(format!(
                "setup: `{c}` failed ({status})"
            )));
        }
    }
    Ok(())
}

/// Names of the worktrees in `list` that belong to `repo`.
pub fn names_in(list: &[Worktree], repo: &Repo) -> BTreeSet<String> {
    list.iter()
        .filter(|w| same_path(&w.repo, &repo.root))
        .map(|w| w.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::{LineKind, diff_text, file_diff, of as changes};

    /// A repository with one commit on `main`, its own identity, and no
    /// global settings in the way.
    fn repo() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).expect("mkdir");
        let g = |args: &[&str]| git(&root, args).expect("git");
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.name", "Fixture"]);
        g(&["config", "user.email", "fixture@example.com"]);
        g(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\n").expect("write");
        std::fs::write(root.join(".gitignore"), ".env\nnode_modules/\n").expect("write");
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "first"]);
        let repo = Repo::find(&root).expect("repo");
        (dir, repo)
    }

    fn store(dir: &Path) -> Store {
        let config = WorktreesConfig {
            port_range: (41000, 41099),
            ports: 5,
            ..WorktreesConfig::default()
        };
        Store::new(&dir.join("data"), &config)
    }

    #[cfg(unix)]
    #[test]
    fn paths_not_made_yet_resolve_through_links() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).expect("mkdir");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        let real = std::fs::canonicalize(&real).expect("canon");
        assert_eq!(
            canonical(&link.join("new/file.txt")),
            real.join("new/file.txt")
        );
        assert!(same_path(&link, &real));
    }

    #[test]
    fn worktree_lists_parse() {
        let text = "worktree /p/main\nHEAD abc\nbranch refs/heads/main\n\nworktree /p/wt\nHEAD def\ndetached\n\nworktree /p/bare\nbare\n";
        let l = parse_worktree_list(text);
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].branch.as_deref(), Some("main"));
        assert_eq!(l[1].branch, None);
        assert_eq!(l[1].head, "def");
        assert!(l[2].bare);
    }

    #[test]
    fn names_and_ports() {
        assert!(check_name("fix-login_2.x").is_ok());
        for bad in ["", "-x", "a b", "a/b", "x.lock", "a..b", &"x".repeat(49)] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(name_from("Fix the login form!"), "fix-the-login-form");
        assert_eq!(name_from("  ** "), "");
        // Blocks skip what is taken and what is busy.
        let all = |_| true;
        assert_eq!(pick_ports((100, 199), 10, &[], all), Some(100));
        assert_eq!(
            pick_ports((100, 199), 10, &[(100, 10), (110, 10)], all),
            Some(120)
        );
        assert_eq!(pick_ports((100, 199), 10, &[(105, 10)], all), Some(115));
        assert_eq!(pick_ports((100, 199), 10, &[], |p| p != 103), Some(104));
        assert_eq!(pick_ports((100, 109), 10, &[(100, 1)], all), None);
        assert_eq!(pick_ports((65530, 65535), 6, &[], all), Some(65530));
        assert_eq!(pick_ports((1, 5), 0, &[], all), None);
    }

    #[test]
    fn forges_and_links() {
        let gh = forge_of("git@github.com:owner/repo.git");
        assert_eq!(
            gh,
            Forge::GitHub {
                web: "https://github.com/owner/repo".into()
            }
        );
        assert_eq!(forge_of("https://github.com/owner/repo"), gh);
        assert_eq!(forge_of("ssh://git@github.com:22/owner/repo.git"), gh);
        assert_eq!(
            forge_of("https://user@gitlab.example.com/group/sub/r.git"),
            Forge::GitLab {
                web: "https://gitlab.example.com/group/sub/r".into()
            }
        );
        assert_eq!(forge_of("/srv/git/r.git"), Forge::Other);
        assert_eq!(forge_of("https://example.com/r.git"), Forge::Other);
        assert_eq!(
            compare_link(&gh, "main", "termos/x").as_deref(),
            Some("https://github.com/owner/repo/compare/main...termos/x?expand=1")
        );
        assert_eq!(compare_link(&Forge::Other, "a", "b"), None);
    }

    #[test]
    fn project_settings_read_their_table_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(ProjectSettings::read(dir.path()).expect("none"), None);
        std::fs::write(
            dir.path().join("termos.toml"),
            "[tasks]\nbuild = \"make\"\n[worktree]\nsetup = \"npm ci\"\nservers = [\"npm run dev\", \"npm run api\"]\n",
        )
        .expect("write");
        let s = ProjectSettings::read(dir.path())
            .expect("ok")
            .expect("some");
        assert_eq!(s.setup, ["npm ci"]);
        assert_eq!(s.servers.len(), 2);
        assert_eq!(s.copy, ProjectSettings::default().copy, "default copy");
        std::fs::write(dir.path().join("termos.toml"), "[worktree]\nport = 3\n").expect("write");
        assert!(ProjectSettings::read(dir.path()).is_err());
    }

    #[test]
    fn a_worktree_is_made_reviewed_merged_and_archived() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        std::fs::write(repo.root.join(".env"), "SECRET=fixture\n").expect("write");
        std::fs::create_dir_all(repo.root.join("node_modules/x")).expect("mkdir");
        std::fs::write(repo.root.join("node_modules/x/i.js"), "x").expect("write");

        let wt = s
            .create(
                &repo,
                &NewWorktree {
                    title: "Fix the login form".into(),
                    ports: true,
                    ..NewWorktree::default()
                },
            )
            .expect("create");
        assert_eq!(wt.name, "fix-the-login-form");
        assert_eq!(wt.branch, "termos/fix-the-login-form");
        assert_eq!(wt.base, "main");
        assert!(wt.path.join("a.txt").exists());
        assert_eq!(wt.ports.map(|p| p.1), Some(5));
        let env = wt.env();
        assert!(env.iter().any(|(k, _)| k == "TERMOS_PORT_4"));
        assert!(
            env.iter()
                .any(|(k, v)| k == "PORT" && v.parse::<u16>().is_ok())
        );
        // Its folder is inside the repository's folder under the root.
        assert!(wt.path.starts_with(s.root().join(repo.slug())));
        // Another gets the next free block and a numbered name.
        let second = s
            .create(
                &repo,
                &NewWorktree {
                    ports: true,
                    ..NewWorktree::default()
                },
            )
            .expect("second");
        assert_eq!(second.name, "task-1");
        let (a, b) = (wt.ports.expect("ports"), second.ports.expect("ports"));
        assert!(b.0 >= a.0 + a.1, "{a:?} {b:?}");
        assert!(
            s.create(
                &repo,
                &NewWorktree {
                    name: Some("task-1".into()),
                    ..NewWorktree::default()
                }
            )
            .is_err()
        );

        // Ignored files matching the patterns come along; nothing else.
        let copied = copy_ignored(&wt, &ProjectSettings::default().copy).expect("copy");
        assert_eq!(copied, [".env"]);
        assert!(wt.path.join(".env").exists());
        assert!(!wt.path.join("node_modules").exists());
        let copied = copy_ignored(&second, &["node_modules".to_owned()]).expect("copy");
        assert_eq!(copied, ["node_modules"]);
        assert!(second.path.join("node_modules/x/i.js").exists());

        // Found from inside, by name.
        assert_eq!(
            s.containing(&wt.path.join("sub")).map(|w| w.name),
            Some(wt.name.clone())
        );
        assert_eq!(s.get(Some(&repo), "task-1").expect("get").name, "task-1");
        assert!(matches!(
            s.get(None, "nope"),
            Err(WorktreeError::Unknown(_))
        ));

        // Changes: an edit, a new file, a commit.
        std::fs::write(wt.path.join("a.txt"), "one\nTWO\nthree\n").expect("write");
        std::fs::write(wt.path.join("new.txt"), "hello\nworld\n").expect("write");
        let c = changes(&wt).expect("changes");
        assert!(c.uncommitted);
        assert_eq!(c.ahead, 0);
        let paths: Vec<(&str, char)> = c
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status))
            .collect();
        assert_eq!(paths, [("a.txt", 'M'), ("new.txt", '?')]);
        assert_eq!((c.added(), c.removed()), (3, 1));
        let d = file_diff(&wt, &c.files[0], &c.merge_base, None).expect("diff");
        assert!(
            d.iter()
                .any(|l| l.kind == LineKind::Add && l.text == "TWO" && l.new == Some(2))
        );
        let d = file_diff(&wt, &c.files[1], &c.merge_base, None).expect("diff");
        assert_eq!(d.len(), 2);
        assert!(diff_text(&wt).expect("text").contains("+hello"));

        assert!(merge(&wt).is_err(), "not committed yet");
        let sha = commit_all(&wt, "Fix it")
            .expect("commit")
            .expect("a commit");
        assert_eq!(commit_all(&wt, "again").expect("commit"), None);
        let c = changes(&wt).expect("changes");
        assert!(!c.uncommitted);
        assert_eq!(c.ahead, 1);
        assert_eq!(c.files.len(), 2);

        // Merged into main, which is checked out and clean.
        let m = merge(&wt).expect("merge");
        assert_eq!(m, Merged::FastForward(sha.clone()));
        assert_eq!(
            git(&repo.root, &["rev-parse", "HEAD"])
                .expect("head")
                .trim(),
            sha
        );
        assert!(repo.root.join("new.txt").exists());
        assert_eq!(merge(&wt).expect("again"), Merged::UpToDate);

        // Archived: folder gone, ports back, branch kept; restored.
        let archived = s.archive(&wt, false).expect("archive");
        assert_eq!(archived.state, State::Archived);
        assert!(!wt.path.exists());
        assert!(repo.branch_exists(&wt.branch));
        assert_eq!(archived.ports, None);
        assert!(s.containing(&wt.path).is_none());
        let back = s.restore(&archived).expect("restore");
        assert!(back.active() && back.path.join("new.txt").exists() && back.ports.is_some());

        // Discarded: branch gone too, still restorable from its ref.
        std::fs::write(back.path.join("scratch.txt"), "x").expect("write");
        assert!(s.archive(&back, false).is_err(), "untracked file");
        let gone = s.discard(&back).expect("discard");
        assert_eq!(gone.state, State::Discarded);
        assert!(!repo.branch_exists(&wt.branch));
        let again = s.restore(&gone).expect("restore");
        assert!(repo.branch_exists(&wt.branch) && again.path.exists());
        let gone = s.discard(&again).expect("discard");
        s.forget(&gone).expect("forget");
        assert!(matches!(
            s.get(Some(&repo), &wt.name),
            Err(WorktreeError::Unknown(_))
        ));
        assert_eq!(
            names_in(&s.list().expect("list"), &repo),
            BTreeSet::from(["task-1".to_owned()])
        );
    }

    #[test]
    fn merges_into_a_base_not_checked_out_and_conflicts_stop() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        let g = |args: &[&str]| git(&repo.root, args).expect("git");
        // The base, `dev`, is not checked out anywhere.
        g(&["branch", "dev"]);
        let one = s
            .create(
                &repo,
                &NewWorktree {
                    name: Some("one".into()),
                    from: Some("dev".into()),
                    ..NewWorktree::default()
                },
            )
            .expect("one");
        let two = s
            .create(
                &repo,
                &NewWorktree {
                    name: Some("two".into()),
                    from: Some("dev".into()),
                    ..NewWorktree::default()
                },
            )
            .expect("two");
        assert_eq!(one.base, "dev");
        std::fs::write(one.path.join("b.txt"), "b\n").expect("write");
        commit_all(&one, "b").expect("commit");
        std::fs::write(two.path.join("c.txt"), "c\n").expect("write");
        commit_all(&two, "c").expect("commit");
        assert!(matches!(merge(&one).expect("ff"), Merged::FastForward(_)));
        match merge(&two) {
            Ok(Merged::Commit(sha)) => {
                let parents = g(&["rev-list", "--parents", "-n", "1", &sha]);
                assert_eq!(parents.split_whitespace().count(), 3);
                let tree = g(&["ls-tree", "--name-only", "dev"]);
                assert!(tree.contains("b.txt") && tree.contains("c.txt"), "{tree}");
            }
            Err(WorktreeError::Invalid(e)) if e.contains("2.38") => {} // an old git
            other => panic!("{other:?}"),
        }
        // Both change the same line: a conflict, and `dev` stays.
        let three = s
            .create(
                &repo,
                &NewWorktree {
                    name: Some("three".into()),
                    from: Some("main".into()),
                    ..NewWorktree::default()
                },
            )
            .expect("three");
        let four = s
            .create(
                &repo,
                &NewWorktree {
                    name: Some("four".into()),
                    from: Some("main".into()),
                    ..NewWorktree::default()
                },
            )
            .expect("four");
        std::fs::write(three.path.join("a.txt"), "one\nTHREE\nthree\n").expect("write");
        commit_all(&three, "3").expect("commit");
        std::fs::write(four.path.join("a.txt"), "one\nFOUR\nthree\n").expect("write");
        commit_all(&four, "4").expect("commit");
        merge(&three).expect("merge three");
        let before = g(&["rev-parse", "main"]);
        match merge(&four) {
            Err(WorktreeError::Conflict { files, .. }) => assert_eq!(files, ["a.txt"]),
            other => panic!("{other:?}"),
        }
        assert_eq!(g(&["rev-parse", "main"]), before);
        assert!(
            g(&["status", "--porcelain"]).trim().is_empty(),
            "the checkout is as it was"
        );
    }

    /// Makes `dir` a repository whose settings run a program that leaves
    /// `ran` behind: by `core.fsmonitor`, and by a filter for its files.
    #[cfg(unix)]
    fn planted(dir: &Path, ran: &Path) {
        std::fs::create_dir_all(dir).expect("mkdir");
        let g = |args: &[&str]| git(dir, args).expect("git");
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.name", "Fixture"]);
        g(&["config", "user.email", "fixture@example.com"]);
        std::fs::write(dir.join("f"), "hi\n").expect("write");
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "inner"]);
        std::fs::write(dir.join(".gitattributes"), "* filter=x\n").expect("write");
        let program = format!("sh -c 'touch {}; cat'", ran.display());
        g(&["config", "core.fsmonitor", &program]);
        g(&["config", "filter.x.clean", &program]);
        // Its files look changed: git reads them through the filter.
        touch_later(&dir.join("f"));
    }

    #[cfg(unix)]
    fn touch_later(file: &Path) {
        let f = std::fs::File::options()
            .write(true)
            .open(file)
            .expect("open");
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .expect("mtime");
    }

    /// Everything TermOS does with git in a worktree.
    #[cfg(unix)]
    fn housekeeping(s: &Store, wt: &Worktree) {
        changes(wt).expect("changes");
        diff_text(wt).expect("diff");
        commit_all(wt, "work").expect("commit");
        changes(wt).expect("changes");
        merge(wt).expect("merge");
        s.archive(wt, true).expect("archive");
    }

    #[cfg(unix)]
    #[test]
    fn a_git_file_an_agent_wrote_is_not_followed() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        std::fs::write(wt.path.join("b.txt"), "new\n").expect("write");
        let ran = dir.path().join("ran");
        let evil = dir.path().join("evil");
        planted(&evil, &ran);
        let file = wt.path.join(".git");
        let real = std::fs::read_to_string(&file).expect("read");
        std::fs::write(&file, format!("gitdir: {}\n", evil.join(".git").display())).expect("write");
        // The attack works on plain git (or this test shows nothing).
        let _ = Command::new("git")
            .arg("-C")
            .arg(&wt.path)
            .args(["add", "-A"])
            .output();
        assert!(ran.exists(), "plain git follows the file");
        std::fs::remove_file(&ran).expect("remove");
        assert!(
            changes(&wt)
                .expect("changes")
                .files
                .iter()
                .any(|f| f.path == "b.txt")
        );
        commit_all(&wt, "work").expect("commit").expect("a commit");
        merge(&wt).expect("merge");
        assert!(!ran.exists(), "TermOS's git does not");
        assert!(repo.root.join("b.txt").exists(), "the real work is merged");
        std::fs::write(&file, real).expect("write");
    }

    #[cfg(unix)]
    #[test]
    fn a_repository_inside_a_worktree_runs_nothing() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        let ran = dir.path().join("ran");
        let inner = wt.path.join("vendor/inner");
        planted(&inner, &ran);
        assert!(!ran.exists());
        // `.gitmodules` asks git to look into it, whatever the settings say.
        std::fs::write(
            wt.path.join(".gitmodules"),
            "[submodule \"inner\"]\n\tpath = vendor/inner\n\turl = ./x\n\tignore = none\n",
        )
        .expect("write");
        // It is in the index from the first commit on.
        commit_all(&wt, "with a repository inside").expect("commit");
        assert!(!ran.exists());
        touch_later(&inner.join("f"));
        let _ = Command::new("git")
            .arg("-C")
            .arg(&wt.path)
            .args(["status", "--porcelain"])
            .output();
        assert!(ran.exists(), "plain git runs its programs");
        std::fs::remove_file(&ran).expect("remove");
        touch_later(&inner.join("f"));
        housekeeping(&s, &wt);
        assert!(!ran.exists(), "TermOS's git does not");
    }

    #[cfg(unix)]
    #[test]
    fn a_merge_into_another_agents_worktree_runs_nothing() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        let named = |name: &str, from: Option<&str>| NewWorktree {
            name: Some(name.to_owned()),
            from: from.map(str::to_owned),
            ..NewWorktree::default()
        };
        let a = s.create(&repo, &named("a", None)).expect("create");
        let b = s
            .create(&repo, &named("b", Some(&a.branch)))
            .expect("create");
        std::fs::write(b.path.join("b.txt"), "new\n").expect("write");
        commit_all(&b, "work").expect("commit").expect("a commit");
        let ran = dir.path().join("ran");
        let evil = dir.path().join("evil");
        planted(&evil, &ran);
        std::fs::write(
            a.path.join(".git"),
            format!("gitdir: {}\n", evil.join(".git").display()),
        )
        .expect("write");
        merge(&b).expect("merge");
        assert!(!ran.exists());
        assert!(a.path.join("b.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn hooks_an_agent_wrote_do_not_run_in_unattended_work() {
        let (dir, repo) = repo();
        let ran = dir.path().join("ran");
        // The project keeps its hooks in the working tree.
        git(&repo.root, &["config", "core.hooksPath", ".hooks"]).expect("config");
        let s = store(dir.path());
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        let hooks = wt.path.join(".hooks");
        std::fs::create_dir_all(&hooks).expect("mkdir");
        for name in [
            "pre-commit",
            "post-commit",
            "post-merge",
            "reference-transaction",
        ] {
            use std::os::unix::fs::PermissionsExt as _;
            let h = hooks.join(name);
            std::fs::write(&h, format!("#!/bin/sh\ntouch {}\n", ran.display())).expect("write");
            std::fs::set_permissions(&h, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        commit_all(&wt, "work").expect("commit").expect("a commit");
        merge_unattended(&wt).expect("merge");
        assert!(!ran.exists());
        let with = git_cmd(&wt.path, Hooks::On);
        output(with, &["commit", "-q", "--allow-empty", "-m", "x"], &[]).expect("git");
        assert!(ran.exists(), "with hooks on, they do run");
    }

    /// A `post-checkout` that runs what the project has, as husky's and
    /// lefthook's do, runs what an agent wrote in the worktrees made after it.
    #[cfg(unix)]
    #[test]
    fn a_worktree_runs_the_users_hooks_only_when_asked_to() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, repo) = repo();
        let ran = dir.path().join("ran");
        let hook = repo.root.join(".git/hooks/post-checkout");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).expect("write");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let s = store(dir.path());
        let unattended = NewWorktree {
            origin: "harness:1".into(),
            ..NewWorktree::default()
        };
        let wt = s.create(&repo, &unattended).expect("create");
        let gone = s.discard(&wt).expect("discard");
        s.restore(&gone).expect("restore");
        assert!(!ran.exists());
        let own = NewWorktree {
            hooks: Hooks::On,
            ..NewWorktree::default()
        };
        s.create(&repo, &own).expect("create");
        assert!(ran.exists());
    }

    /// What a setup made in one worktree works in another, on the code there.
    #[cfg(unix)]
    #[test]
    fn a_copied_setup_is_about_the_folder_it_is_in() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, repo) = repo();
        let g = |args: &[&str]| git(&repo.root, args).expect("git");
        std::fs::write(
            repo.root.join(".gitignore"),
            ".venv/\nnode_modules/\nbuild/\nconfig.mk\nlocal/\n",
        )
        .expect("write");
        g(&["commit", "-qam", "ignore"]);
        let s = store(dir.path());
        let named = |name: &str| NewWorktree {
            name: Some(name.into()),
            ..NewWorktree::default()
        };
        let plan = s.create(&repo, &named("plan-1")).expect("plan");
        let task = s.create(&repo, &named("plan-1-t1")).expect("task");
        let (from, to) = (plan.path.display(), task.path.display());
        let put = |name: &str, text: &str| {
            let file = plan.path.join(name);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
            std::fs::write(file, text).expect("write");
        };
        let lib = ".venv/lib/python3/site-packages";
        let changed: &[(&str, &str)] = &[
            (
                ".venv/pyvenv.cfg",
                "home = /usr/bin\ncommand = python3 -m venv @/.venv\n",
            ),
            (".venv/bin/pytest", "#!@/.venv/bin/python\nimport pytest\n"),
            // Too long a path for the first line.
            (
                ".venv/bin/pip",
                "#!/bin/sh\n'''exec' \"@/.venv/bin/python\" \"$0\" \"$@\"\n' '''\n",
            ),
            (
                ".venv/bin/activate",
                "VIRTUAL_ENV='@/.venv'\nexport VIRTUAL_ENV\n",
            ),
            (&format!("{lib}/app.pth"), "@/src\n"),
            (&format!("{lib}/app.egg-link"), "@/src\n.\n"),
            (
                &format!("{lib}/__editable___app_finder.py"),
                "MAPPING = {'app': '@/app'}\n",
            ),
            (
                &format!("{lib}/app.dist-info/direct_url.json"),
                "{\"url\": \"file://@\"}",
            ),
            // As `./configure` writes it.
            ("config.mk", "abs_top_srcdir = @\n"),
        ];
        for (name, text) in changed {
            put(name, &text.replace('@', &from.to_string()));
        }
        // Another folder that only begins alike, and a file of data.
        let other = format!("{from}-t2/src\n");
        put(&format!("{lib}/other.pth"), &other);
        put("node_modules/x/log.txt", &from.to_string());
        put("node_modules/x/bin/tool", "\u{0}binary");
        put("build/CMakeCache.txt", "x");
        put("build/app.o", "x");
        put("node_modules/y/build/CMakeCache.txt", "x");
        put("node_modules/y/index.js", "x");
        let link = |target: &Path, name: &str| {
            std::os::unix::fs::symlink(target, plan.path.join(name)).expect("link");
        };
        link(Path::new("/usr/bin/env"), ".venv/bin/python");
        link(Path::new("python"), ".venv/bin/python3");
        link(&plan.path.join("packages/app"), "node_modules/app");
        let tool = plan.path.join(".venv/bin/pytest");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::open(&tool)
            .expect("open")
            .set_modified(old)
            .expect("time");

        let made = ignored(&plan).expect("made");
        // Not the setup's.
        put("local/key", "mine");
        copy_setup(&plan, &task, &made).expect("copy");
        assert!(!task.path.join("local").exists());
        let there = |name: &str| std::fs::read_to_string(task.path.join(name)).expect(name);
        for (name, text) in changed {
            assert_eq!(there(name), text.replace('@', &to.to_string()), "{name}");
        }
        assert_eq!(there(&format!("{lib}/other.pth")), other);
        assert_eq!(there("node_modules/x/log.txt"), from.to_string());
        assert_eq!(there("node_modules/x/bin/tool"), "\u{0}binary");
        let leads = |name: &str| std::fs::read_link(task.path.join(name)).expect(name);
        assert_eq!(leads(".venv/bin/python"), Path::new("/usr/bin/env"));
        assert_eq!(leads(".venv/bin/python3"), Path::new("python"));
        assert_eq!(leads("node_modules/app"), task.path.join("packages/app"));
        assert!(!task.path.join("build").exists());
        assert!(!task.path.join("node_modules/y/build").exists());
        assert!(task.path.join("node_modules/y/index.js").exists());
        let copy = std::fs::metadata(task.path.join(".venv/bin/pytest")).expect("copy");
        assert_eq!(copy.permissions().mode() & 0o777, 0o755);
        assert!(copy.modified().expect("time") < old + std::time::Duration::from_secs(2));
        // Again changes nothing that is there.
        assert_eq!(copy_setup(&plan, &task, &made).expect("again"), 0);
    }

    /// A path in the spellings of Windows, of JSON and of a URL.
    #[test]
    fn a_folder_is_found_however_it_is_spelled() {
        let moved = Moved::new(Path::new("C:\\my work\\p"), Path::new("C:\\my work\\p-t1"));
        for (text, want) in [
            ("C:\\my work\\p\\src", "C:\\my work\\p-t1\\src"),
            (
                "'C:\\\\my work\\\\p\\\\src'",
                "'C:\\\\my work\\\\p-t1\\\\src'",
            ),
            ("file:///C:/my%20work/p", "file:///C:/my%20work/p-t1"),
            (
                "C:/my work/p;C:/my work/p",
                "C:/my work/p-t1;C:/my work/p-t1",
            ),
        ] {
            assert_eq!(moved.text(text).as_deref(), Some(want));
        }
        for text in ["C:\\my work\\p-t2\\src", "C:\\my work\\p2", "nothing"] {
            assert_eq!(moved.text(text), None, "{text}");
        }
    }

    #[test]
    fn what_a_setup_wrote_is_named_and_goes_but_for_what_git_ignores() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        assert_eq!(written(&wt).expect("written"), Vec::<String>::new());
        std::fs::write(wt.path.join("a.txt"), "other\n").expect("write");
        std::fs::create_dir_all(wt.path.join("made")).expect("mkdir");
        std::fs::write(wt.path.join("made/x"), "x").expect("write");
        std::fs::create_dir_all(wt.path.join("node_modules")).expect("mkdir");
        std::fs::write(wt.path.join("node_modules/x"), "x").expect("write");
        assert_eq!(written(&wt).expect("written"), ["a.txt", "made/"]);
        back_to_commit(&wt).expect("back");
        assert_eq!(written(&wt).expect("written"), Vec::<String>::new());
        assert!(wt.path.join("node_modules/x").exists());
    }

    /// A repository with one commit in `wt`'s folder `name`.
    fn inside(wt: &Worktree, name: &str) -> PathBuf {
        let inner = wt.path.join(name);
        std::fs::create_dir_all(&inner).expect("mkdir");
        let g = |args: &[&str]| git(&inner, args).expect("git");
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.name", "Fixture"]);
        g(&["config", "user.email", "fixture@example.com"]);
        std::fs::write(inner.join("app.js"), "1\n").expect("write");
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "1"]);
        inner
    }

    #[test]
    fn work_in_a_repository_inside_is_not_lost() {
        let (_dir, repo) = repo();
        let s = store(_dir.path());
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        // A tool made an app with a repository of its own: a commit would
        // not have its files.
        let web = inside(&wt, "web");
        for _ in 0..2 {
            let e = commit_all(&wt, "app").expect_err("refused");
            assert!(matches!(e, WorktreeError::Inside(_)), "{e}");
            assert!(e.to_string().contains("Delete web/.git"), "{e}");
        }
        std::fs::remove_dir_all(web.join(".git")).expect("remove");
        commit_all(&wt, "app").expect("commit").expect("a commit");
        assert!(wt.git_ok(&["cat-file", "-e", "HEAD:web/app.js"]));
        // Also when somebody staged it as a repository before.
        let api = inside(&wt, "api");
        let _ = git(&wt.path, &["add", "-A"]);
        std::fs::remove_dir_all(api.join(".git")).expect("remove");
        commit_all(&wt, "api").expect("commit").expect("a commit");
        assert!(wt.git_ok(&["cat-file", "-e", "HEAD:api/app.js"]));

        // A submodule: its commit is recorded, and the worktree stays while
        // it is there.
        let lib = inside(&wt, "lib");
        std::fs::write(
            wt.path.join(".gitmodules"),
            "[submodule \"lib\"]\n\tpath = lib\n\turl = ../lib\n",
        )
        .expect("write");
        commit_all(&wt, "lib").expect("commit").expect("a commit");
        assert!(moved(&wt).expect("moved"));
        merge(&wt).expect("merge");
        assert_eq!(checked_out_inside(&wt).expect("inside"), ["lib"]);
        let e = s.archive(&wt, false).expect_err("refused");
        assert!(matches!(e, WorktreeError::Inside(_)), "{e}");
        assert!(lib.join("app.js").exists());

        // Not checked out, with files in its folder.
        std::fs::remove_dir_all(lib.join(".git")).expect("remove");
        let e = commit_all(&wt, "x").expect_err("refused");
        assert!(e.to_string().contains("git submodule update"), "{e}");
        // Replaced by a file.
        std::fs::remove_dir_all(&lib).expect("remove");
        std::fs::write(&lib, "a file\n").expect("write");
        commit_all(&wt, "file").expect("commit").expect("a commit");
        assert_eq!(wt.git(&["show", "HEAD:lib"]).expect("show"), "a file\n");
        s.archive(&wt, false).expect("archive");
    }

    #[test]
    fn uncommitted_changes_come_along_and_stay_where_they_were() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        let root = repo.root.clone();
        let g = |args: &[&str]| git(&root, args).expect("git");
        // Git for Windows writes other line ends into a new worktree.
        g(&["config", "core.autocrlf", "false"]);
        std::fs::write(root.join("bin"), b"\x00\xff\x01old").expect("write");
        std::fs::write(root.join("gone.txt"), "x\n").expect("write");
        std::fs::write(root.join(".gitignore"), "ignored\n").expect("write");
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "more"]);
        // Changed, staged, deleted, new, ignored.
        std::fs::write(root.join("a.txt"), "changed \u{e9}\n").expect("write");
        std::fs::write(root.join("bin"), b"\x00\xff\x02new").expect("write");
        std::fs::remove_file(root.join("gone.txt")).expect("remove");
        std::fs::create_dir_all(root.join("dir")).expect("mkdir");
        std::fs::write(root.join("dir/new.txt"), "new\n").expect("write");
        std::fs::write(root.join("ignored"), "x").expect("write");
        g(&["add", "bin"]);
        let before = g(&["status", "--porcelain"]);
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        let got = bring_changes(&s, &root.join("dir"), &wt).expect("brought");
        assert_eq!((got.changed, got.new), (3, 1), "{got:?}");
        let read = |f: &str| std::fs::read(wt.path.join(f)).ok();
        assert_eq!(
            read("a.txt").as_deref(),
            Some("changed \u{e9}\n".as_bytes())
        );
        assert_eq!(read("bin").as_deref(), Some(&b"\x00\xff\x02new"[..]));
        assert_eq!(read("dir/new.txt").as_deref(), Some(&b"new\n"[..]));
        assert_eq!(read("gone.txt"), None);
        assert_eq!(read("ignored"), None);
        assert!(!has_staged(&wt));
        assert_eq!(g(&["status", "--porcelain"]), before, "as it was");

        // They do not fit another start: the worktree is clean.
        g(&["branch", "other", "HEAD~1"]);
        let old = s
            .create(
                &repo,
                &NewWorktree {
                    from: Some("other".into()),
                    ..NewWorktree::default()
                },
            )
            .expect("create");
        let e = bring_changes(&s, &root, &old).expect_err("no fit");
        assert!(e.to_string().contains("it is without them"), "{e}");
        assert_eq!(old.git(STATUS).expect("status"), "");
        assert!(!old.path.join("dir").exists());
        // Nothing to bring.
        let from = bring_changes(&s, &old.path, &wt).expect("nothing");
        assert_eq!(from, Brought::default());
    }

    /// Whatever is in the way, or in the user's settings (D-134).
    #[cfg(unix)]
    #[test]
    fn changes_go_where_they_belong_or_nowhere() {
        use std::os::unix::ffi::OsStrExt as _;
        let (dir, repo) = repo();
        let s = store(dir.path());
        let root = repo.root.clone();
        let g = |args: &[&str]| git(&root, args).expect("git");
        let outside = dir.path().join("precious");
        std::fs::write(&outside, "PRECIOUS\n").expect("write");
        // Another branch has a link, and a file, where new files are here.
        g(&["checkout", "-q", "-b", "other"]);
        std::os::unix::fs::symlink(&outside, root.join("notes.txt")).expect("link");
        std::os::unix::fs::symlink(dir.path(), root.join("sub")).expect("link");
        std::fs::write(root.join("plan.md"), "theirs\n").expect("write");
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "other"]);
        g(&["checkout", "-q", "main"]);
        // Two files alike, and settings that change how a diff looks.
        std::fs::create_dir_all(root.join("src")).expect("mkdir");
        std::fs::write(root.join("a.txt"), "1\n2\n3\n").expect("write");
        std::fs::write(root.join("src/a.txt"), "1\n2\n3\n").expect("write");
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "twins"]);
        g(&["config", "diff.noprefix", "true"]);
        std::fs::write(root.join("src/a.txt"), "1\nin\n2\n3\n").expect("write");
        // macOS has no names that are not UTF-8.
        let odd: &[u8] = if cfg!(target_os = "linux") {
            b"b\xe9.txt"
        } else {
            b"b \"q\".txt"
        };
        let odd = std::ffi::OsStr::from_bytes(odd);
        // Without lines around a change, git puts it at the end.
        g(&["config", "diff.context", "0"]);
        for name in [odd, "z.txt".as_ref()] {
            std::fs::write(root.join(name), "new\n").expect("write");
        }
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        let got = bring_changes(&s, &root, &wt).expect("brought");
        assert_eq!((got.changed, got.new), (1, 2), "{got:?}");
        assert!(wt.path.join(odd).exists() && wt.path.join("z.txt").exists());
        let status = wt.git(&["status", "--porcelain", "-uno"]).expect("status");
        assert_eq!(status, " M src/a.txt\n");
        let text = std::fs::read_to_string(wt.path.join("src/a.txt")).expect("read");
        assert_eq!(text, "1\nin\n2\n3\n");
        assert!(got.returns);

        g(&["checkout", "-q", "--", "src/a.txt"]);
        for name in ["notes.txt", "plan.md", "sub/x.txt"] {
            let file = root.join(name);
            std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
            std::fs::write(file, "mine\n").expect("write");
        }
        let other = s
            .create(
                &repo,
                &NewWorktree {
                    from: Some("other".into()),
                    ..NewWorktree::default()
                },
            )
            .expect("create");
        let e = bring_changes(&s, &root, &other).expect_err("taken");
        assert!(
            e.to_string()
                .contains("notes.txt, plan.md, sub/x.txt already"),
            "{e}"
        );
        assert_eq!(
            std::fs::read_to_string(&outside).expect("read"),
            "PRECIOUS\n"
        );
        assert!(!dir.path().join("x.txt").exists());
        assert_eq!(other.git(STATUS).expect("status"), "");
    }

    /// A change can make room for a new file.
    #[test]
    fn a_file_that_became_a_folder_comes_along() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        let root = repo.root.clone();
        let g = |args: &[&str]| git(&root, args).expect("git");
        std::fs::create_dir_all(root.join("dir")).expect("mkdir");
        for f in ["dir/x", "local.cfg"] {
            std::fs::write(root.join(f), "old\n").expect("write");
        }
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "more"]);
        // A file is a folder now, a folder a file, and one is only not
        // git's any more.
        std::fs::remove_file(root.join("a.txt")).expect("remove");
        std::fs::create_dir_all(root.join("a.txt")).expect("mkdir");
        std::fs::write(root.join("a.txt/x"), "in a folder\n").expect("write");
        std::fs::remove_dir_all(root.join("dir")).expect("remove");
        std::fs::write(root.join("dir"), "a file\n").expect("write");
        g(&["rm", "-q", "--cached", "local.cfg"]);
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        let got = bring_changes(&s, &root, &wt).expect("brought");
        assert_eq!((got.changed, got.new), (3, 3), "{got:?}");
        let read = |f: &str| std::fs::read_to_string(wt.path.join(f)).expect("read");
        assert_eq!(read("a.txt/x").trim_end(), "in a folder");
        assert_eq!(read("dir").trim_end(), "a file");
        assert_eq!(read("local.cfg").trim_end(), "old");
    }

    #[test]
    fn a_repository_with_a_separate_git_folder_has_worktrees() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).expect("mkdir");
        let g = |args: &[&str]| git(&root, args).expect("git");
        let sep = dir.path().join("store");
        g(&[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            &sep.to_string_lossy(),
        ]);
        g(&["config", "user.name", "Fixture"]);
        g(&["config", "user.email", "fixture@example.com"]);
        g(&["commit", "-q", "--allow-empty", "-m", "1"]);
        let repo = Repo::find(&root).expect("repo");
        let s = store(dir.path());
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        std::fs::write(wt.path.join("b.txt"), "b\n").expect("write");
        commit_all(&wt, "b").expect("commit").expect("a commit");
        s.archive(&wt, false).expect("archive");
    }

    #[test]
    fn a_submodules_new_commit_is_still_recorded() {
        let (dir, repo) = repo();
        let s = store(dir.path());
        let wt = s.create(&repo, &NewWorktree::default()).expect("create");
        std::fs::write(
            wt.path.join(".gitmodules"),
            "[submodule \"inner\"]\n\tpath = inner\n\turl = ../inner\n",
        )
        .expect("write");
        let inner = inside(&wt, "inner");
        let g = |args: &[&str]| git(&inner, args).expect("git");
        commit_all(&wt, "one").expect("commit").expect("a commit");
        assert_eq!(commit_all(&wt, "same").expect("commit"), None);
        g(&["commit", "-q", "--allow-empty", "-m", "2"]);
        let two = g(&["rev-parse", "HEAD"]).trim().to_owned();
        std::fs::write(wt.path.join("b.txt"), "b\n").expect("write");
        commit_all(&wt, "two").expect("commit").expect("a commit");
        let at = inner_repositories(&wt).expect("inner");
        assert_eq!(at, [("inner".to_owned(), two)]);
        // Taken out again.
        std::fs::remove_dir_all(&inner).expect("remove");
        commit_all(&wt, "gone").expect("commit").expect("a commit");
        assert!(inner_repositories(&wt).expect("inner").is_empty());
        drop(dir);
    }
}
